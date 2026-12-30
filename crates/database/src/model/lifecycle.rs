//! The hooks and events that run around a model's writes.

use std::fmt;

use futures_util::future::BoxFuture;

use super::{Column, Entries, Model};
use crate::Result;
use crate::db::{IntoExpr, Value, Values};

/// Code that runs before a model's writes.
///
/// Every method has a default that does nothing. `#[model]` implements the trait with those
/// defaults, unless you declare the model with `#[model(hooks)]` and implement `Hooks` yourself:
///
/// ```no_run
/// use laravel::model::{Changes, Draft, Hooks, model};
/// use laravel::str::Str;
///
/// #[model(hooks)]
/// pub struct Post {
///     pub id: i64,
///     pub title: String,
///     pub slug: String,
///     pub locked: bool,
/// }
///
/// impl Hooks for Post {
///     async fn creating(post: &mut Draft<Self>) -> laravel::Result<()> {
///         if let Some(slug) = post.get(Post::title).map(|title| title.slug()) {
///             post.set(Post::slug, slug);
///         }
///
///         Ok(())
///     }
///
///     async fn updating(&mut self, changes: &Changes<Self>) -> laravel::Result<()> {
///         if changes.has(Post::title) {
///             self.slug = self.title.slug();
///         }
///
///         Ok(())
///     }
///
///     async fn deleting(&self) -> laravel::Result<()> {
///         laravel::abort_if(self.locked, 409)
///     }
/// }
/// ```
///
/// An `Err` from `creating`, `updating`, or `deleting` stops the write, and the caller gets the
/// error. Hooks run for writes of one model: creates, updates, `delete`, and `destroy`. Writes
/// through a query, such as `User::query().filter(..).delete()`, `insert`, and `upsert`, run no
/// hooks.
#[diagnostic::on_unimplemented(
    message = "`{Self}` is declared `#[model(hooks)]` but doesn't implement `Hooks`",
    label = "expected `impl Hooks for {Self}`",
    note = "implement `laravel::model::Hooks` for `{Self}`, or remove `hooks` from `#[model(..)]`"
)]
pub trait Hooks: Sized + Send + Sync + 'static {
    /// Runs before a create inserts a row, with the columns the create is about to insert.
    ///
    /// Change the columns with [`Draft::set`].
    ///
    /// The draft leaves out the timestamps, and the key when the database assigns it or
    /// [`ModelKey`](super::ModelKey) generates it.
    ///
    /// # Errors
    ///
    /// An error stops the insert, and the create returns it.
    fn creating(_draft: &mut Draft<Self>) -> impl Future<Output = Result<()>> + Send {
        async { Ok(()) }
    }

    /// Runs before an update writes, with the changed model and the columns that changed.
    ///
    /// The update also writes the changes that the hook makes to `self`. When the hook undoes
    /// every change, the update writes nothing.
    ///
    /// # Errors
    ///
    /// An error stops the write and returns to the caller. The model keeps the values it had
    /// before the update.
    fn updating(&mut self, _changes: &Changes<Self>) -> impl Future<Output = Result<()>> + Send {
        async { Ok(()) }
    }

    /// Runs before `delete` or `destroy` deletes the model's row.
    ///
    /// # Errors
    ///
    /// An error stops the delete, and `delete` or `destroy` returns it. `destroy` keeps the rows
    /// it deleted before the error.
    fn deleting(&self) -> impl Future<Output = Result<()>> + Send {
        async { Ok(()) }
    }
}

/// The columns that a create is about to insert into a row of model `M`, which
/// [`Hooks::creating`] reads and changes.
///
/// The draft holds the columns that the create's setters and `fill` set. When the create goes
/// through a relation, such as `user.posts().create()`, it also holds the foreign key.
pub struct Draft<M>(Entries<M>);

impl<M> Draft<M> {
    /// Returns the value the insert gives `column`, or `None` when the insert doesn't set the
    /// column.
    ///
    /// The draft includes a value from a find-or-create's condition when a typed column compared
    /// it, as in `User::email.eq(email)`. It doesn't include values that `col(..)` or `db::raw!`
    /// compared.
    #[must_use]
    pub fn get<T: 'static>(&self, column: Column<M, T>) -> Option<&T> {
        self.0.value(column.name())
    }

    /// Inserts `value` into `column`, replacing any value the draft already has for the column.
    pub fn set<T>(&mut self, column: Column<M, T>, value: T)
    where
        T: IntoExpr + Clone + Send + Sync + 'static,
    {
        self.0.put(column.name(), value);
    }

    pub(crate) fn values(&self) -> Values {
        self.0.values()
    }

    /// Sets each column of `entries`, replacing any value the draft already has for the column.
    pub(crate) fn merge(&mut self, entries: Entries<M>) {
        self.0.extend(entries);
    }
}

impl<M> Default for Draft<M> {
    fn default() -> Self {
        Self(Entries::default())
    }
}

impl<M> fmt::Debug for Draft<M> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}

/// The columns that an update of model `M` changes, with the model before and after the update.
///
/// ```no_run
/// # use laravel::model::model;
/// # #[model] pub struct User { pub id: i64, pub email: String }
/// use laravel::event::{Event, listener};
/// use laravel::model::Updated;
///
/// #[listener]
/// async fn reverify(event: Event<Updated<User>>) -> laravel::Result<()> {
///     if event.changes.has(User::email) {
///         let previous: &str = event.changes.old(User::email);
///         // Send a verification email to the new address...
///     }
///
///     Ok(())
/// }
/// ```
///
/// In a queued listener, `Changes` holds only the names of the changed columns. The `has`,
/// `columns`, and `is_empty` methods work there, but the methods that read a value panic.
#[derive(Clone)]
pub struct Changes<M>(Recorded<M>);

#[derive(Clone)]
enum Recorded<M> {
    /// An update in this process, with the model before and after the update.
    Values { before: M, after: M, changes: Vec<Change> },
    /// The changes of a queued `Updated` event, which the queue stored as column names.
    Columns(Vec<&'static str>),
}

/// One column of [`Changes`], with its values as the database stores them.
#[derive(Clone, Debug, PartialEq)]
pub struct Change {
    /// The column's name.
    pub column: &'static str,
    /// The value before the update.
    pub old: Value<'static>,
    /// The value the update writes.
    pub new: Value<'static>,
}

impl<M: Model> Changes<M> {
    /// Returns the changes from `before` to `after`, which are the columns whose values differ.
    #[doc(hidden)]
    pub fn between(before: M, after: M) -> Self {
        let changes = M::META
            .columns
            .iter()
            .filter_map(|field| {
                let (old, new) = ((field.value)(&before), (field.value)(&after));
                (old != new).then(|| Change {
                    column: field.name,
                    old: old.into_owned(),
                    new: new.into_owned(),
                })
            })
            .collect();

        Self(Recorded::Values { before, after, changes })
    }

    /// Returns the changes from the column names that a queued `Updated` event stored.
    #[doc(hidden)]
    pub const fn columns_only(columns: Vec<&'static str>) -> Self {
        Self(Recorded::Columns(columns))
    }

    /// Returns the changes from the same `before` model to a new `after` model.
    pub(crate) fn to(self, after: M) -> Self {
        let Recorded::Values { before, .. } = self.0 else {
            names_only()
        };
        Self::between(before, after)
    }

    /// Returns whether every column of `model` has its value from before the update.
    pub(crate) fn undone_by(&self, model: &M) -> bool {
        M::META.columns.iter().all(|field| !self.differs(field, model))
    }

    /// Returns whether `model`'s value of `column` differs from its value before the update.
    pub(crate) fn changed_by(&self, model: &M, column: &str) -> bool {
        M::META
            .columns
            .iter()
            .find(|field| field.name == column)
            .is_some_and(|field| self.differs(field, model))
    }

    fn differs(&self, field: &super::Field<M>, model: &M) -> bool {
        (field.value)(self.before()) != (field.value)(model)
    }
}

impl<M> Changes<M> {
    /// Returns whether `column` changed.
    #[must_use]
    pub fn has<T>(&self, column: Column<M, T>) -> bool {
        self.columns().any(|name| name == column.name())
    }

    /// Returns the names of the changed columns, in field order.
    pub fn columns(&self) -> impl Iterator<Item = &'static str> + '_ {
        let (changes, columns): (&[Change], &[&'static str]) = match &self.0 {
            Recorded::Values { changes, .. } => (changes, &[]),
            Recorded::Columns(columns) => (&[], columns),
        };

        changes
            .iter()
            .map(|change| change.column)
            .chain(columns.iter().copied())
    }

    /// Returns the value `column` had before the update.
    ///
    /// # Panics
    ///
    /// Panics in a queued listener, because its `Updated` event holds only the names of the
    /// changed columns.
    #[must_use]
    #[track_caller]
    pub fn old<T>(&self, column: Column<M, T>) -> &T {
        column.get(self.before())
    }

    /// Returns the value `column` has after the update.
    ///
    /// # Panics
    ///
    /// Panics in a queued listener, because its `Updated` event holds only the names of the
    /// changed columns.
    #[must_use]
    #[track_caller]
    #[expect(
        clippy::new_ret_no_self,
        reason = "`new` reads the new value, as `old` reads the old one"
    )]
    pub fn new<T>(&self, column: Column<M, T>) -> &T {
        match &self.0 {
            Recorded::Values { after, .. } => column.get(after),
            Recorded::Columns(_) => names_only(),
        }
    }

    /// Returns whether no column changed.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.columns().next().is_none()
    }

    /// Returns the changed columns with their values, in field order, such as to record them in
    /// an audit log.
    ///
    /// # Panics
    ///
    /// Panics in a queued listener, because its `Updated` event holds only the names of the
    /// changed columns.
    #[track_caller]
    pub fn iter(&self) -> std::slice::Iter<'_, Change> {
        match &self.0 {
            Recorded::Values { changes, .. } => changes.iter(),
            Recorded::Columns(_) => names_only(),
        }
    }

    #[doc(hidden)]
    pub fn values(&self) -> Values {
        self.iter().fold(Values::new(), |values, change| {
            values.set(change.column, change.new.clone())
        })
    }

    #[track_caller]
    fn before(&self) -> &M {
        match &self.0 {
            Recorded::Values { before, .. } => before,
            Recorded::Columns(_) => names_only(),
        }
    }
}

#[track_caller]
fn names_only() -> ! {
    panic!(
        "a queued listener's `Updated` holds only the names of the changed columns; read old and new values in a \
         listener that isn't queued"
    )
}

impl<'a, M> IntoIterator for &'a Changes<M> {
    type Item = &'a Change;
    type IntoIter = std::slice::Iter<'a, Change>;

    #[track_caller]
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl<M> fmt::Debug for Changes<M> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0 {
            Recorded::Values { changes, .. } => formatter.debug_list().entries(changes).finish(),
            Recorded::Columns(columns) => formatter.debug_list().entries(columns).finish(),
        }
    }
}

/// The event that a create dispatches after inserting a model.
///
/// ```no_run
/// # use laravel::model::model;
/// # #[model] pub struct User { pub id: i64, pub email: String }
/// use laravel::event::{Event, listener};
/// use laravel::model::Created;
///
/// #[listener]
/// async fn send_welcome(event: Event<Created<User>>) -> laravel::Result<()> {
///     let address = &event.model.email;
///
///     // Send the welcome email...
///
///     Ok(())
/// }
/// ```
#[derive(Clone, Debug)]
pub struct Created<M> {
    /// The model, as the database stored it.
    pub model: M,
}

/// The event that an update dispatches after writing changes.
///
/// An update that changes nothing doesn't dispatch the event. In a queued listener, `model` is the
/// row as the worker reads it, and `changes` holds only the names of the changed columns.
#[derive(Clone, Debug)]
pub struct Updated<M> {
    /// The model with its changes.
    pub model: M,
    /// The columns whose values changed, including `updated_at` when the update set it. A queued
    /// listener gets only the columns' names.
    pub changes: Changes<M>,
}

/// The event that `delete` and `destroy` dispatch after deleting a model's row.
#[derive(Clone, Debug)]
pub struct Deleted<M> {
    /// The model whose row was deleted.
    pub model: M,
}

tokio::task_local! {
    static MUTED: ();
}

/// Runs `future` without dispatching model events, such as to seed rows without sending email.
///
/// Hooks still run.
///
/// ```no_run
/// # use laravel::model::model;
/// # #[model] pub struct User { pub id: i64, pub name: String }
/// # async fn example() -> laravel::Result<()> {
/// use laravel::model::{self, create};
///
/// model::without_events(async {
///     create!(User { name: "Taylor" }).await?;
///     create!(User { name: "Abigail" }).await?;
///     Ok::<_, laravel::Error>(())
/// })
/// .await?;
/// # Ok(()) }
/// ```
///
/// Work that `future` spawns with `tokio::spawn` still dispatches events.
pub fn without_events<F: Future>(future: F) -> impl Future<Output = F::Output> {
    MUTED.scope((), future)
}

/// Dispatches a model event, unless the caller is inside `without_events`.
pub(super) fn fire<E: Send + Sync + 'static>(event: E) -> BoxFuture<'static, Result<()>> {
    let dispatch = crate::event::dispatch(event);

    Box::pin(async move {
        if MUTED.try_with(|()| ()).is_ok() {
            return Ok(());
        }

        dispatch.await
    })
}
