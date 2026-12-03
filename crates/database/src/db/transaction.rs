use std::fmt;
use std::marker::PhantomData;
use std::ops::{Deref, DerefMut};
use std::panic::Location;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, PoisonError, Weak};

use futures_util::future::BoxFuture;

use sqlx_core::transaction::TransactionManager;
use tokio::sync::{Mutex, OwnedMutexGuard};

use crate::context::Internals;
use crate::error::ErrorInternals as _;
use crate::{Error, Result};

use super::callbacks::{self, Frame};
use super::pools::Lease;
use super::query::Source;
use super::routing::ActiveTransaction;
use super::{Backend, Connection, Entry, Query, QueryInfo};

/// Where a transaction's physical connection stands. Only code holding the connection's lock reads
/// or changes it.
pub(super) enum State {
    /// Statements can run.
    Usable,
    /// A statement built at this location is running. A statement dropped before the database answers
    /// leaves this behind, because it may or may not have run.
    Running(&'static Location<'static>),
    /// The server's transaction state is unknown, so the connection must be discarded.
    Uncertain(Uncertainty),
}

pub(super) enum Uncertainty {
    /// A command that begins, commits or rolls back a level was interrupted.
    Lifecycle,
    /// A statement failed in a way that leaves the transaction uncertain, such as a lost connection.
    Failed(Error),
    /// A level ended while its connection was busy or a savepoint inside it was open, so it couldn't roll back.
    Abandoned,
}

impl State {
    const fn is_usable(&self) -> bool {
        matches!(self, Self::Usable)
    }

    /// The database answered the running statement.
    pub(super) fn answered(&mut self) {
        if matches!(self, Self::Running(_)) {
            *self = Self::Usable;
        }
    }

    fn ensure_usable(&self) -> Result<()> {
        let message = match self {
            Self::Usable => return Ok(()),
            Self::Running(at) => format!(
                "the query at {at} was canceled before the database answered, such as by a timeout, so it may or \
                 may not have run; roll this transaction back and start again"
            ),
            Self::Uncertain(Uncertainty::Failed(cause)) => format!(
                "an earlier query left this transaction's state uncertain; roll it back and start again. The query {}",
                describe(cause)
            ),
            Self::Uncertain(Uncertainty::Lifecycle) => "a command that begins, commits or rolls back a transaction \
                 was interrupted, such as by a timeout, so this transaction's state is uncertain; roll it back and \
                 start again"
                .to_owned(),
            Self::Uncertain(Uncertainty::Abandoned) => "a transaction level on this connection ended while the \
                 connection was still in use, so it couldn't roll back; roll this transaction back and start again"
                .to_owned(),
        };
        Err(crate::error::fail(message).without_location())
    }
}

/// An earlier statement error with where it ran, for an error about its consequences.
fn describe(error: &Error) -> String {
    let message = format!("{error:#}");
    match error.location() {
        Some(location) => format!("at {} failed: {message}", crate::error::display_location(location)),
        None => format!("failed: {message}"),
    }
}

pub(super) trait ManagedTransaction: Sized {
    fn frame(&self) -> Arc<Frame>;
    fn commit(self) -> impl Future<Output = Result<()>>;
    fn rollback_after_error(self, error: &Error) -> impl Future<Output = Result<()>>;
}

pub(super) async fn run_once<T, Tx, F>(begin: impl Future<Output = Result<Tx>>, callback: F) -> Result<T>
where
    Tx: ManagedTransaction,
    F: AsyncFnOnce(&mut Tx) -> Result<T>,
{
    let mut transaction = begin.await?;
    match callbacks::scope(transaction.frame(), callback(&mut transaction)).await {
        Ok(value) => transaction.commit().await.map(|()| value),
        Err(error) => {
            transaction.rollback_after_error(&error).await?;
            Err(error)
        }
    }
}

pub(super) async fn run<T, Tx, F, BeginFuture>(
    attempts: u32,
    mut begin: impl FnMut() -> BeginFuture,
    callback: F,
    retryable: impl Fn(&Error) -> bool,
) -> Result<T>
where
    Tx: ManagedTransaction,
    BeginFuture: Future<Output = Result<Tx>>,
    F: AsyncFnOnce(&mut Tx) -> Result<T> + Clone,
{
    if attempts == 0 {
        return Err(crate::error::fail("transaction attempts must be positive"));
    }
    for attempt in 1..=attempts {
        match run_once(begin(), callback.clone()).await {
            Err(error) if attempt < attempts && retryable(&error) => {}
            result => return result,
        }
    }
    unreachable!("positive attempt count returns on its final attempt")
}

/// A transaction on one writer connection of a `SQLx` backend, or a savepoint inside one.
///
/// Dropping a transaction you haven't committed or rolled back rolls it back. Queries on the same
/// connection that don't go through the transaction join it while this task runs its closure or
/// [`scope`](Self::scope), and they take turns with queries through it. Begin, commit, and roll back
/// with these methods, not with SQL such as `COMMIT`.
///
/// ```no_run
/// # #[cfg(feature = "database-sqlite")]
/// # async fn example(connection: laravel::db::Connection<laravel::db::sqlx::Sqlite>) -> laravel::Result<()> {
/// let mut transaction = connection.begin().await?;
///
/// transaction
///     .query("INSERT INTO notes (body) VALUES (?)")
///     .bind("Keep this note")
///     .insert()
///     .await?;
///
/// let mut savepoint = transaction.begin().await?;
///
/// savepoint
///     .query("INSERT INTO notes (body) VALUES (?)")
///     .bind("Discard this note")
///     .insert()
///     .await?;
///
/// savepoint.rollback().await?;
/// transaction.commit().await?;
/// # Ok(()) }
/// ```
pub struct Transaction<'c, DB: Backend> {
    connection: Connection<DB>,
    level: Level<DB>,
    active: ActiveTransaction,
    parent: PhantomData<&'c mut ()>,
}

impl<DB: Backend> fmt::Debug for Transaction<'_, DB> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Transaction")
            .field("connection", &self.connection)
            .field("level", &self.level.pinned.depth)
            .finish_non_exhaustive()
    }
}

impl<'c, DB: Backend> Transaction<'c, DB> {
    /// Begin a level inside `outer`: a root transaction inside a newly shared connection's depth zero,
    /// or a savepoint inside an open level, whose frame is `parent`.
    pub(super) async fn new(connection: Connection<DB>, outer: Pinned<DB>, parent: Option<Arc<Frame>>) -> Result<Self> {
        let shared = Arc::clone(&outer.shared);
        let pinned = Pinned {
            shared: Arc::clone(&shared),
            failed: Arc::default(),
            depth: outer.depth + 1,
        };
        let handle = Handle {
            shared: Arc::downgrade(&shared),
            failed: Arc::clone(&pinned.failed),
            depth: pinned.depth,
        };
        let frame = Frame::new(connection.entry.id, Box::new(handle), parent.as_ref());

        // Locking the outer level fails while another branch of a `join!` holds a savepoint open.
        let begun = outer
            .lock()
            .await?
            .lifecycle(Lifecycle::Begin, &connection.entry)
            .await?;
        connection.entry.record_query(&begun);
        if let Some(parent) = parent {
            parent.nest(Arc::clone(&frame));
        }

        let active = ActiveTransaction::new(connection.entry.routing());
        Ok(Self {
            connection,
            level: Level {
                pinned,
                frame,
                open: true,
            },
            active,
            parent: PhantomData,
        })
    }

    /// Start a raw SQL query on this transaction's connection, with the backend's own placeholders.
    /// The query borrows the transaction until it runs or drops.
    #[track_caller]
    pub fn query(&mut self, sql: impl sqlx::SqlSafeStr) -> Query<'_, DB> {
        Query::new(
            Source::Transaction {
                pinned: self.level.pinned.clone(),
                entry: self.connection.entry.clone(),
                joined: false,
                parent: PhantomData,
            },
            sql,
        )
    }

    /// Return the transaction's SQL dialect, which tells MySQL and MariaDB apart.
    #[must_use]
    pub fn driver(&self) -> super::Driver {
        self.connection.driver()
    }

    /// The fractional digits of seconds that the transaction's connection keeps of times.
    pub(crate) fn time_precision(&self) -> u8 {
        self.connection.entry.config.time_precision
    }

    /// Return the nesting level: 1 for a root transaction, and 2 or more for a savepoint.
    pub fn level(&self) -> usize {
        self.level.pinned.depth
    }

    /// Begin a savepoint inside this transaction. Committing the savepoint releases it, and its writes
    /// commit with the outer transaction. Rolling it back undoes only its own writes.
    ///
    /// Dropping the returned future before it resolves leaves this transaction unusable, so roll it
    /// back instead of continuing.
    ///
    /// # Errors
    ///
    /// Returns an error when the transaction is no longer usable, the database can't create the
    /// savepoint, or a [`before_starting_transaction`](super::DatabaseManager::before_starting_transaction)
    /// guard rejects it.
    pub async fn begin(&mut self) -> Result<Transaction<'_, DB>> {
        DB::begin_savepoint(self).await
    }

    /// Begin a savepoint. [`Backend`]'s sealed `begin_savepoint` calls it, so this crate compiles it, and the
    /// connection code it reaches, once per backend instead of in every crate that begins a transaction. Its box
    /// also keeps `SQLx`'s deep connection types out of every caller's future type, which rustc's layout and
    /// `Send` checks walk.
    pub(super) async fn begin_level(&mut self) -> Result<Transaction<'_, DB>> {
        self.connection.entry.before_transaction(self.level())?;
        Transaction::new(
            self.connection.clone(),
            self.level.pinned.clone(),
            Some(Arc::clone(&self.level.frame)),
        )
        .await
    }

    /// Lock the transaction's native `SQLx` connection, for features this module doesn't wrap.
    ///
    /// Queries on the native connection skip query listeners and sticky-read tracking. While the
    /// returned guard lives, a query that joins the transaction fails instead of waiting for the
    /// guard, so drop the guard before running other queries in the transaction.
    ///
    /// ```no_run
    /// # #[cfg(feature = "database-sqlite")]
    /// # async fn example(connection: laravel::db::Connection<laravel::db::sqlx::Sqlite>) -> laravel::Result<()> {
    /// let mut tx = connection.begin().await?;
    ///
    /// laravel::db::sqlx::query("INSERT INTO notes (body) VALUES ('Written natively')")
    ///     .execute(&mut *tx.native().await?)
    ///     .await?;
    ///
    /// tx.commit().await?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Returns an error when the transaction is no longer usable, a savepoint begun inside it is still
    /// open, or a cursor is reading from its connection.
    pub async fn native(&mut self) -> Result<NativeConnection<'_, DB>> {
        let locked = erased(self.level.pinned.lock()).await?;
        Ok(NativeConnection {
            guard: locked.physical,
            _hold: self.level.pinned.hold(Holder::Native),
            transaction: PhantomData,
        })
    }

    /// Run `callback` inside this transaction without committing it, returning the callback's value.
    ///
    /// While the callback runs, [`db::after_commit`](super::after_commit) and queries on this
    /// connection that don't go through `tx` belong to this transaction. You still commit or roll
    /// back afterward.
    ///
    /// ```no_run
    /// # #[cfg(feature = "database-sqlite")]
    /// # async fn example(connection: laravel::db::Connection<laravel::db::sqlx::Sqlite>) -> laravel::Result<()> {
    /// let mut tx = connection.begin().await?;
    ///
    /// tx.scope(async |tx| {
    ///     tx.query("INSERT INTO notes (body) VALUES (?)").bind("A note").insert().await?;
    ///
    ///     laravel::db::after_commit(|| async {
    ///         // Notify the note's followers...
    ///         Ok(())
    ///     })
    ///     .await?;
    ///
    ///     Ok(())
    /// })
    /// .await?;
    ///
    /// tx.commit().await?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Returns the callback's error, without rolling back.
    pub async fn scope<T, F>(&mut self, callback: F) -> Result<T>
    where
        F: AsyncFnOnce(&mut Transaction<'_, DB>) -> Result<T>,
    {
        callbacks::scope(Arc::clone(&self.level.frame), async move { callback(self).await }).await
    }

    /// Run `callback` once the outermost transaction commits. A rollback discards it. Unlike
    /// [`db::after_commit`](super::after_commit), this works outside [`scope`](Self::scope).
    ///
    /// ```no_run
    /// # #[cfg(feature = "database-sqlite")]
    /// # async fn example(connection: laravel::db::Connection<laravel::db::sqlx::Sqlite>) -> laravel::Result<()> {
    /// let tx = connection.begin().await?;
    ///
    /// tx.after_commit(|| async {
    ///     // Send the order confirmation email...
    ///     Ok(())
    /// })
    /// .await?;
    ///
    /// tx.commit().await?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Returns an error when the transaction, or one enclosing it, has rolled back. When the
    /// transaction has already committed, `callback` runs right away and this method returns its
    /// error.
    pub async fn after_commit<F, Fut>(&self, callback: F) -> Result<()>
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = Result<()>> + Send + 'static,
    {
        callbacks::register(Some(Arc::clone(&self.level.frame)), callback).await
    }

    /// Commit the transaction, or release the savepoint. A root commit then runs its after-commit work.
    /// Writes still count as writes for sticky reads afterward.
    ///
    /// # Errors
    ///
    /// Returns an error when the database can't commit or release the savepoint, or when a savepoint
    /// begun inside this one is still open, which leaves the transaction unusable. An
    /// [`AfterCommitError`](super::AfterCommitError) means the commit succeeded and after-commit work
    /// failed, so don't run the transaction again.
    pub async fn commit(self) -> Result<()> {
        DB::commit_level(self).await
    }

    /// Commit, compiled in this crate once per backend like [`Self::begin_level`].
    pub(super) async fn commit_level(self) -> Result<()> {
        if self.level.pinned.depth > 1 {
            return self.finish_commit().await.map(drop);
        }

        // A root commit and the hand-off of its after-commit work run in a task of their own, so a caller
        // that stops waiting, such as a handler whose client disconnected, can't commit the data and drop
        // the work that depends on it...
        let Self {
            connection,
            level,
            active,
            parent: _,
        } = self;
        let root = Transaction::<'static, DB> {
            connection,
            level,
            active,
            parent: PhantomData,
        };
        let context = crate::context::Context::current();
        let work = context.as_ref().and_then(crate::context::Context::committed_work);
        let cut_off = context.as_ref().map(crate::context::Context::cutting_off);
        let running = callbacks::commit_started();
        let commit = async move {
            let _work = work;
            let _running = running;
            let callbacks = match context {
                Some(context) => context.scope(root.finish_commit()).await?,
                None => root.finish_commit().await?,
            };
            if callbacks.is_empty() {
                return Ok(());
            }
            callbacks::run_committed(callbacks, cut_off).await
        };
        let task = tokio::spawn(tracing::Instrument::instrument(commit, tracing::Span::current()));
        task.await.unwrap_or_else(|error| Err(error.into()))
    }

    async fn finish_commit(mut self) -> Result<Vec<callbacks::Callback>> {
        let committed = match self.level.pinned.lock().await {
            Ok(mut locked) => locked
                .lifecycle(Lifecycle::Commit, &self.connection.entry)
                .await
                .map(Ok),
            Err(unusable) => Ok(Err(unusable)),
        };
        match committed {
            Ok(Ok(committed)) => self.connection.entry.record_query(&committed),
            Ok(Err(unusable)) => {
                self.rollback().await?;
                return Err(unusable);
            }
            Err(error) => {
                if rejected_by_database(&error) {
                    self.rollback_after_error(&error).await?;
                }
                return Err(error);
            }
        }

        // Return the connection to its pool before after-commit work, which may need it...
        self.level.open = false;
        let frame = Arc::clone(&self.level.frame);
        drop(self.level);
        drop(self.active);
        Ok(frame.commit())
    }

    /// Roll back the transaction or savepoint and discard its after-commit work. Its writes still
    /// count as writes for sticky reads.
    ///
    /// When an interrupted statement or a lost connection left the transaction unusable, this method
    /// discards the connection without sending a rollback, so nothing confirms what the server did
    /// with the transaction.
    ///
    /// # Errors
    ///
    /// Returns an error when the database can't roll back, or when a savepoint begun inside this one is
    /// still open, which leaves the transaction unusable.
    pub async fn rollback(self) -> Result<()> {
        DB::roll_back_level(self, None).await
    }

    pub(super) async fn rollback_after_error(self, error: &Error) -> Result<()> {
        DB::roll_back_level(self, Some(error)).await
    }

    /// Roll back, first recording `error`, which ended the transaction's closure, in case it leaves the
    /// transaction uncertain.
    ///
    /// Compiled in this crate once per backend like [`Self::begin_level`].
    pub(super) async fn roll_back(mut self, error: Option<&Error>) -> Result<()> {
        let rolled_back = async {
            let Some(mut locked) = self.level.pinned.lock_for_rollback().await else {
                return Ok(None);
            };
            if let Some(error) = error {
                locked.record(error);
            }
            if !locked.state().is_usable() {
                return Ok(None);
            }
            // Rolling back past an open savepoint would leave that savepoint's owner with a dead level...
            if let Err(error) = locked.ensure_innermost() {
                locked.physical.state = State::Uncertain(Uncertainty::Abandoned);
                return Err(error);
            }
            locked
                .lifecycle(Lifecycle::Rollback, &self.connection.entry)
                .await
                .map(Some)
        }
        .await;
        self.level.open = false;
        self.level.frame.abort();
        if let Ok(Some(rolled_back)) = &rolled_back {
            self.connection.entry.record_query(rolled_back);
        }
        rolled_back.map(drop)
    }
}

impl<DB: Backend> ManagedTransaction for Transaction<'_, DB> {
    fn frame(&self) -> Arc<Frame> {
        Arc::clone(&self.level.frame)
    }

    async fn commit(self) -> Result<()> {
        self.commit().await
    }

    async fn rollback_after_error(self, error: &Error) -> Result<()> {
        self.rollback_after_error(error).await
    }
}

/// Whether the server answered a commit with an error, so the transaction is still open there and
/// can roll back, unlike a lost connection, whose state is uncertain.
fn rejected_by_database(error: &Error) -> bool {
    !super::is_lost_connection(error)
        && error
            .downcast_ref::<sqlx::Error>()
            .is_some_and(|error| error.as_database_error().is_some())
}

/// A transaction's native `SQLx` connection, locked until this guard drops. It dereferences to the
/// backend's connection. See [`Transaction::native`].
pub struct NativeConnection<'t, DB: Backend> {
    guard: OwnedMutexGuard<Physical<DB>>,
    _hold: Hold<DB>,
    transaction: PhantomData<&'t mut ()>,
}

impl<DB: Backend> fmt::Debug for NativeConnection<'_, DB> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NativeConnection").field("backend", &DB::NAME).finish()
    }
}

impl<DB: Backend> Deref for NativeConnection<'_, DB> {
    type Target = DB::Connection;

    fn deref(&self) -> &Self::Target {
        &self.guard
    }
}

impl<DB: Backend> DerefMut for NativeConnection<'_, DB> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.guard
    }
}

/// A transaction's physical connection, shared by its savepoints and by the queries that join it.
///
/// It's held as a `dyn` [`Share`], whose `Send` and `Sync` come from the trait's bounds, so the
/// compiler's auto-trait check for every future that holds a transaction stops here. Walking down into
/// SQLx's connection types instead overflows the depth limit in application handlers.
pub(super) type Shared<DB> = dyn Share<DB>;

pub(super) trait Share<DB: Backend>: Send + Sync {
    fn state(&self) -> &SharedState<DB>;
}

impl<DB: Backend> Share<DB> for SharedState<DB> {
    fn state(&self) -> &SharedState<DB> {
        self
    }
}

impl<DB: Backend> Deref for Shared<DB> {
    type Target = SharedState<DB>;

    fn deref(&self) -> &Self::Target {
        self.state()
    }
}

pub(super) struct SharedState<DB: Backend> {
    physical: Arc<Mutex<Physical<DB>>>,
    /// Set when a level ends while another holder has the connection locked, so it can't record that in
    /// the connection's [`State`]. The next lock and the connection's drop read it.
    abandoned: Arc<AtomicBool>,
    /// What holds the connection beyond one statement, which a joined query would wait on forever.
    held: tokio::sync::watch::Sender<Option<Holder>>,
    /// PostgreSQL cursors dropped before they finished, to close before the next cursor opens.
    unclosed_cursors: std::sync::Mutex<Vec<String>>,
}

/// What holds a transaction's connection beyond one statement.
#[derive(Clone, Copy)]
pub(super) enum Holder {
    /// A [`NativeConnection`] guard.
    Native,
    /// A cursor streaming rows on the connection.
    Cursor,
}

impl<DB: Backend> SharedState<DB> {
    fn hold(&self, holder: Holder) {
        self.held.send_replace(Some(holder));
    }

    fn release(&self) {
        self.held.send_replace(None);
    }

    /// Fail instead of waiting on a `Transaction::native` guard or a streaming cursor.
    fn ensure_free(&self) -> Result<()> {
        let held = *self.held.borrow();
        let message = match held {
            None => return Ok(()),
            Some(Holder::Native) => {
                "the transaction's connection is locked by `Transaction::native`; drop that guard before running \
                 other queries"
            }
            Some(Holder::Cursor) => {
                "a cursor is reading from the transaction's connection, so other queries in the transaction can't \
                 run until it finishes or is dropped; read the rows with `select()` first, or page through them \
                 by key"
            }
        };
        Err(crate::error::fail(message))
    }
}

/// Share a pooled connection for a new root transaction.
pub(super) fn share<DB: Backend>(connection: Lease<DB>) -> Pinned<DB> {
    let abandoned = Arc::<AtomicBool>::default();
    let shared: Arc<Shared<DB>> = Arc::new(SharedState {
        physical: Arc::new(Mutex::new(Physical {
            connection,
            state: State::Usable,
            depth: 0,
            abandoned: Arc::clone(&abandoned),
        })),
        abandoned,
        held: tokio::sync::watch::Sender::new(None),
        unclosed_cursors: std::sync::Mutex::default(),
    });
    Pinned {
        shared,
        failed: Arc::default(),
        depth: 0,
    }
}

/// One transaction level's view of the shared connection, with its own failure state, so rolling back
/// a failed savepoint leaves its parent usable. A newly shared connection is level zero.
pub(super) struct Pinned<DB: Backend> {
    shared: Arc<Shared<DB>>,
    /// The statement error that failed this level, after which PostgreSQL rejects other statements.
    failed: Arc<OnceLock<Error>>,
    pub(super) depth: usize,
}

impl<DB: Backend> Clone for Pinned<DB> {
    fn clone(&self) -> Self {
        Self {
            shared: Arc::clone(&self.shared),
            failed: Arc::clone(&self.failed),
            depth: self.depth,
        }
    }
}

impl<DB: Backend> Pinned<DB> {
    /// Lock the connection for a statement in this level. Fails instead of waiting on a
    /// `Transaction::native` guard or a streaming cursor, when the transaction is unusable, and while a
    /// savepoint inside this level is open, because the statement would run in that savepoint.
    pub(super) async fn lock(&self) -> Result<Locked<DB>> {
        let locked = self.lock_usable().await?;
        locked.ensure_innermost()?;
        Ok(locked)
    }

    /// Lock the connection to read from a server-side cursor this level declared. A savepoint begun
    /// since then doesn't affect the cursor, but the level must still be open.
    pub(super) async fn lock_for_cursor(&self) -> Result<Locked<DB>> {
        let locked = self.lock_usable().await?;
        if locked.physical.depth < self.depth {
            return Err(crate::error::fail(
                "the nested transaction this cursor was opened in has ended, which closed the cursor; read the \
                 cursor before the nested transaction finishes, or open it in the enclosing transaction",
            ));
        }
        Ok(locked)
    }

    async fn lock_usable(&self) -> Result<Locked<DB>> {
        let mut locked = self.lock_any().await?;
        locked.state().ensure_usable()?;
        if let Some(failed) = self.failed.get() {
            return Err(crate::error::fail(format!(
                "the database rejects further statements in this transaction until it rolls back to before \
                     the failure, such as by returning the error from a `db::transaction` closure. The query {}",
                describe(failed)
            ))
            .without_location());
        }
        Ok(locked)
    }

    /// Lock the connection to roll this level back, whatever its state. Returns `None` when a cursor
    /// holds the connection, which marks the transaction abandoned rather than waiting for the cursor.
    async fn lock_for_rollback(&self) -> Option<Locked<DB>> {
        match self.lock_any().await {
            Ok(locked) => Some(locked),
            Err(_) => {
                self.shared.abandoned.store(true, Ordering::Release);
                None
            }
        }
    }

    async fn lock_any(&self) -> Result<Locked<DB>> {
        let mut held = self.shared.held.subscribe();
        let physical = Arc::clone(&self.shared.physical).lock_owned();
        tokio::pin!(physical);

        loop {
            self.shared.ensure_free()?;
            // Keep our place in the statement queue, but stop waiting if a cursor or native guard takes it...
            tokio::select! {
                biased;
                _ = held.changed() => {}
                physical = &mut physical => return Ok(Locked {
                    physical,
                    pinned: self.clone(),
                }),
            }
        }
    }

    /// Mark the locked connection held beyond one statement, so other queries fail instead of waiting.
    pub(super) fn hold(&self, holder: Holder) -> Hold<DB> {
        self.shared.hold(holder);
        Hold {
            shared: Arc::clone(&self.shared),
        }
    }

    /// Queue a PostgreSQL cursor dropped before it finished, to close before the next cursor opens.
    pub(super) fn abandon_cursor(&self, name: String) {
        self.shared
            .unclosed_cursors
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(name);
    }

    pub(super) fn take_unclosed_cursors(&self) -> Vec<String> {
        std::mem::take(
            &mut *self
                .shared
                .unclosed_cursors
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        )
    }
}

/// A transaction level's connection, locked. Statements reach the connection only through
/// [`Self::statement`], which marks them running until the database answers.
pub(super) struct Locked<DB: Backend> {
    physical: OwnedMutexGuard<Physical<DB>>,
    pinned: Pinned<DB>,
}

impl<DB: Backend> Locked<DB> {
    pub(super) const fn pinned(&self) -> &Pinned<DB> {
        &self.pinned
    }

    /// The connection's state, counting a level that ended while another holder had the lock.
    fn state(&mut self) -> &State {
        let physical = &mut *self.physical;
        if physical.state.is_usable() && physical.abandoned.swap(false, Ordering::AcqRel) {
            physical.state = State::Uncertain(Uncertainty::Abandoned);
        }
        &physical.state
    }

    /// Refuse to use this level while a savepoint inside it is open, such as one that another branch
    /// of a `join!` began. A statement would run in that savepoint, and a commit would release it.
    fn ensure_innermost(&self) -> Result<()> {
        match self.physical.depth.cmp(&self.pinned.depth) {
            std::cmp::Ordering::Equal => Ok(()),
            std::cmp::Ordering::Greater => Err(crate::error::fail(
                "a nested transaction on this connection is still open; finish it first, and don't run \
                 work in a transaction concurrently with a nested transaction, such as in `join!`",
            )),
            std::cmp::Ordering::Less => Err(crate::error::fail(ENDED)),
        }
    }

    /// Run one statement, which counts as running until the database answers, and record its error
    /// against the transaction.
    pub(super) async fn run<T>(
        &mut self,
        info: &QueryInfo,
        statement: impl for<'s> FnOnce(&'s mut DB::Connection) -> BoxFuture<'s, sqlx::Result<T>>,
    ) -> Result<T> {
        let (connection, state) = self.statement(info.location);
        let result = statement(connection).await;
        state.answered();
        self.finish(result, info)
    }

    /// Start a statement built at `location`. A streaming cursor uses this, because its rows arrive after
    /// the database answers. The connection counts as running it until [`State::answered`], so a
    /// statement canceled before then leaves the transaction unusable. Pass its result to [`Self::finish`].
    pub(super) fn statement(&mut self, location: &'static Location<'static>) -> (&mut DB::Connection, &mut State) {
        let physical = &mut *self.physical;
        physical.state = State::Running(location);
        (&mut *physical.connection, &mut physical.state)
    }

    /// Locate a statement's error, and record how it affects the transaction.
    pub(super) fn finish<T>(&mut self, result: sqlx::Result<T>, info: &QueryInfo) -> Result<T> {
        result.map_err(|error| {
            let error = super::query::explain_busy::<DB>(info.error(error), super::query::Waiting::Transaction);
            self.record(&error);
            error
        })
    }

    /// Track a failed statement: some errors make the transaction uncertain, and some fail this level.
    fn record(&mut self, error: &Error) {
        if DB::invalidates_transaction(error) || super::is_lost_connection(error) {
            self.physical.state = State::Uncertain(Uncertainty::Failed(error.clone()));
        }
        if DB::aborts_transaction_scope(error) {
            let _ = self.pinned.failed.set(error.clone());
        }
    }

    /// Begin, commit or roll back the innermost level, as a statement of its own: it has a span, and
    /// the returned details reach query listeners once the caller lets go of the lock.
    async fn lifecycle(&mut self, command: Lifecycle, entry: &Entry) -> Result<QueryInfo> {
        // An interrupted command leaves the whole physical transaction's state uncertain...
        self.physical.state = State::Uncertain(Uncertainty::Lifecycle);
        let driver = entry.driver::<DB>();
        // The statement SQLx sends, which is a savepoint's below the root level...
        let depth = self.physical.depth;
        let sql = match command {
            Lifecycle::Begin => sqlx_core::transaction::begin_ansi_transaction_sql(depth),
            Lifecycle::Commit => sqlx_core::transaction::commit_ansi_transaction_sql(depth),
            Lifecycle::Rollback => sqlx_core::transaction::rollback_ansi_transaction_sql(depth),
        };
        let span = super::query::span(driver, sql.as_str());
        let connection: &mut DB::Connection = &mut self.physical.connection;
        let started = crate::wasm::Instant::now();
        let result = tracing::Instrument::instrument(
            async {
                match command {
                    Lifecycle::Begin => DB::TransactionManager::begin(connection, None).await,
                    Lifecycle::Commit => DB::TransactionManager::commit(connection).await,
                    Lifecycle::Rollback => DB::TransactionManager::rollback(connection).await,
                }
            },
            span.clone(),
        )
        .await
        .map_err(Error::from);
        let elapsed = started.elapsed();
        if let Err(error) = &result {
            crate::foundation::telemetry::fail(&span, error);
        }
        // A database that rejects a begin or commit still has the transaction open, so it can roll back.
        // A failed rollback leaves nothing to fall back on...
        let answered = match &result {
            Ok(()) => true,
            Err(error) => command != Lifecycle::Rollback && rejected_by_database(error),
        };
        if answered {
            self.physical.state = State::Usable;
        }
        if result.is_ok() {
            match command {
                Lifecycle::Begin => self.physical.depth += 1,
                Lifecycle::Commit | Lifecycle::Rollback => self.physical.depth -= 1,
            }
            // The server confirmed the transaction ended, so the next query can reuse the connection
            // as it is. A rollback that a dropped transaction only queued never reaches here.
            if self.physical.depth == 0 {
                self.physical.connection.mark_clean();
            }
        }
        result.map(|()| QueryInfo {
            connection: entry.name.clone(),
            driver,
            sql: sql.as_str().to_owned(),
            bindings: Vec::new(),
            read: false,
            joined_transaction: false,
            elapsed: elapsed.into(),
            location: Location::caller(),
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Lifecycle {
    Begin,
    Commit,
    Rollback,
}

const ENDED: &str = "this transaction already ended with an enclosing transaction";

/// Releases a hold on the transaction's connection when dropped.
pub(super) struct Hold<DB: Backend> {
    shared: Arc<Shared<DB>>,
}

impl<DB: Backend> Drop for Hold<DB> {
    fn drop(&mut self) {
        self.shared.release();
    }
}

/// What a transaction's callback frame keeps for the queries that join it. It holds the connection
/// weakly, so a frame captured in a context doesn't keep the connection checked out.
struct Handle<DB: Backend> {
    shared: Weak<Shared<DB>>,
    failed: Arc<OnceLock<Error>>,
    depth: usize,
}

/// The transaction level that a connection's queries join in the current task.
pub(super) struct Joined<DB: Backend> {
    pub(super) pinned: Pinned<DB>,
    pub(super) frame: Arc<Frame>,
}

impl<DB: Backend> Joined<DB> {
    pub(super) fn from_frame(frame: Arc<Frame>) -> Option<Self> {
        // A definition replaced with another backend's can't join the transaction it had open...
        let handle = frame.handle::<Handle<DB>>()?;
        let pinned = Pinned {
            shared: handle.shared.upgrade()?,
            failed: Arc::clone(&handle.failed),
            depth: handle.depth,
        };
        Some(Self { pinned, frame })
    }
}

/// One level of a transaction: the root, or a savepoint, with the frame its after-commit callbacks
/// wait in. An unfinished level rolls back on drop and discards its callbacks.
struct Level<DB: Backend> {
    pinned: Pinned<DB>,
    frame: Arc<Frame>,
    open: bool,
}

impl<DB: Backend> Drop for Level<DB> {
    fn drop(&mut self) {
        if !self.open {
            return;
        }
        self.frame.abort();
        let shared = &self.pinned.shared;
        let Ok(mut physical) = shared.physical.try_lock() else {
            // A statement or cursor still has the connection, so this level can't roll back...
            shared.abandoned.store(true, Ordering::Release);
            return;
        };
        if !physical.state.is_usable() || shared.abandoned.load(Ordering::Acquire) {
            return;
        }
        if physical.depth == self.pinned.depth {
            // Some drivers, such as SQLite's, only queue the rollback here, so the connection's own depth
            // records that the level ended...
            DB::TransactionManager::start_rollback(&mut physical);
            physical.depth -= 1;
        } else if physical.depth > self.pinned.depth {
            physical.state = State::Uncertain(Uncertainty::Abandoned);
        }
    }
}

pub(super) struct Physical<DB: Backend> {
    connection: Lease<DB>,
    state: State,
    /// The transaction levels open on the connection. Unlike the driver's depth, it changes as soon as
    /// a dropped level queues its rollback.
    depth: usize,
    /// See [`SharedState::abandoned`].
    abandoned: Arc<AtomicBool>,
}

impl<DB: Backend> Deref for Physical<DB> {
    type Target = DB::Connection;

    fn deref(&self) -> &Self::Target {
        &self.connection
    }
}

impl<DB: Backend> DerefMut for Physical<DB> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.connection
    }
}

impl<DB: Backend> Drop for Physical<DB> {
    fn drop(&mut self) {
        if !self.state.is_usable() || self.abandoned.load(Ordering::Acquire) {
            // Uncertain server state cannot be repaired with the driver's current transaction depth...
            self.connection.close_on_drop();
        }
    }
}

/// How a backend turns foreign key checks off and on for one connection. They're a session
/// setting, and SQLite ignores its setting inside a transaction, so they change before a
/// transaction begins on the connection and after it ends.
#[cfg(any(feature = "database-mysql", feature = "database-sqlite"))]
pub(super) trait ForeignKeyChecks: Backend {
    fn enabled(connection: &mut Self::Connection) -> BoxFuture<'_, Result<bool>>;
    fn set(connection: &mut Self::Connection, enabled: bool) -> BoxFuture<'_, Result<()>>;
}

#[cfg(feature = "database-sqlite")]
impl ForeignKeyChecks for sqlx::Sqlite {
    fn enabled(connection: &mut Self::Connection) -> BoxFuture<'_, Result<bool>> {
        Box::pin(async move { Ok(sqlx::query_scalar("pragma foreign_keys").fetch_one(connection).await?) })
    }

    fn set(connection: &mut Self::Connection, enabled: bool) -> BoxFuture<'_, Result<()>> {
        let sql = if enabled {
            "pragma foreign_keys = on"
        } else {
            "pragma foreign_keys = off"
        };
        Box::pin(async move { Ok(sqlx::raw_sql(sql).execute(connection).await.map(drop)?) })
    }
}

#[cfg(feature = "database-mysql")]
impl ForeignKeyChecks for sqlx::MySql {
    fn enabled(connection: &mut Self::Connection) -> BoxFuture<'_, Result<bool>> {
        Box::pin(async move {
            let enabled: i64 = sqlx::query_scalar("select cast(@@foreign_key_checks as signed)")
                .fetch_one(connection)
                .await?;
            Ok(enabled != 0)
        })
    }

    fn set(connection: &mut Self::Connection, enabled: bool) -> BoxFuture<'_, Result<()>> {
        let sql = if enabled {
            "set foreign_key_checks = 1"
        } else {
            "set foreign_key_checks = 0"
        };
        Box::pin(async move { Ok(sqlx::raw_sql(sql).execute(connection).await.map(drop)?) })
    }
}

/// Foreign key checks turned off on a connection. Dropping it before [`Self::restore`] discards
/// the connection, so the pool never hands out a connection without checks.
#[cfg(any(feature = "database-mysql", feature = "database-sqlite"))]
pub(super) struct ForeignKeysOff<DB: Backend> {
    pinned: Option<Pinned<DB>>,
}

#[cfg(any(feature = "database-mysql", feature = "database-sqlite"))]
impl<DB: ForeignKeyChecks> ForeignKeysOff<DB> {
    /// Turn checks off on the connection, outside any transaction. Returns `None` when they were off.
    pub(super) async fn turn_off(pinned: &Pinned<DB>) -> Result<Option<Self>> {
        let mut locked = pinned.lock_any().await?;
        if !DB::enabled(&mut locked.physical).await? {
            return Ok(None);
        }
        let off = Self {
            pinned: Some(pinned.clone()),
        };
        DB::set(&mut locked.physical, false).await?;
        Ok(Some(off))
    }

    /// Turn checks back on once the transaction has ended. A transaction still open, such as
    /// after a failed rollback, leaves the connection to be discarded instead.
    pub(super) async fn restore(mut self) -> Result<()> {
        let Some(pinned) = &self.pinned else {
            return Ok(());
        };
        let mut locked = pinned.lock_any().await?;
        if locked.physical.depth == 0 && locked.state().is_usable() {
            DB::set(&mut locked.physical, true).await?;
            self.pinned = None;
        }
        Ok(())
    }
}

#[cfg(any(feature = "database-mysql", feature = "database-sqlite"))]
impl<DB: Backend> Drop for ForeignKeysOff<DB> {
    fn drop(&mut self) {
        if let Some(pinned) = &self.pinned {
            pinned.shared.abandoned.store(true, Ordering::Release);
        }
    }
}

/// Erase a future that locks or drives the physical connection, so its connection internals stay out...
/// of every caller's future type, where rustc's layout and `Send` checks would walk them...
fn erased<'a, T>(future: impl Future<Output = T> + Send + 'a) -> BoxFuture<'a, T> {
    Box::pin(future)
}
