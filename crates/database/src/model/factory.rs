//! Model factories, which build a model's default row for tests and seeders.
//!
//! A factory may change its rows with states and sequences, and create related models with them.

use std::any::{Any, TypeId};
use std::cell::RefCell;
use std::collections::HashMap;
use std::fmt;
use std::panic::Location;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use futures_util::future::BoxFuture;
use tokio::sync::OnceCell;

use super::create::{CreateBuilder, CreateMany, IntoParent, Parent};
use super::faker::{Faker, FakerState};
use super::join_row::{JoinItem, JoinRow, JoinValues};
use super::morph::{Morph, MorphField, MorphParent, MorphQuery, Variant};
use super::query::table_of;
use super::relation::{Relation, RelationQuery};
use super::write::runs;
use super::{__BelongsTo, __Has, __HasMany, ManyToMany, Model};
use crate::Result;
use crate::context::{Context, Internals};
use crate::db::{Builder, Values};
use crate::hash::PasswordHash;

/// The message that tells the reader how to fix a factory's `insert` of rows that would create
/// related models.
const PARENTS_THAT_EXIST: &str =
    "give the factory parents that exist with `for_` or `recycle`, and create children with `create`";

/// The state that factories keep for one application.
///
/// It holds the faker's random generator and unique-value history, and the hashes of the
/// passwords that definitions set.
#[derive(Debug, Default)]
pub struct Factories {
    pub(crate) faker: Arc<FakerState>,
    passwords: Mutex<HashMap<String, Arc<OnceCell<PasswordHash>>>>,
}

impl Factories {
    /// Seeds the faker from `name` (FNV-1a 64-bit) unless an explicit seed was already set.
    pub fn seed_faker_default(&self, name: &str) {
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        for byte in name.as_bytes() {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
        self.faker.seed_default(hash);
    }
}

/// A step that a factory applies to each row's create, in the order the code added it.
///
/// A step is a state, a sequence, a parent, or children. It receives the row's position among the
/// rows of one `create`.
type Step<M> = Arc<dyn Fn(CreateBuilder<M>, &mut Faker, &Scope, usize) -> CreateBuilder<M> + Send + Sync>;

type Callback<M> = Arc<dyn Fn(M) -> BoxFuture<'static, Result<()>> + Send + Sync>;

/// The rows of model `M` that a factory makes, before any of them are created.
///
/// `#[factory]` wraps this type in the application's factory, such as `UserFactory`, which adds
/// the factory's own states. The [`factory`](macro@super::factory) attribute describes how to
/// define one.
#[must_use = "a factory does nothing until it creates its rows"]
pub struct Factory<M: Model> {
    definition: fn(&mut Faker) -> CreateBuilder<M>,
    steps: Vec<Step<M>>,
    callbacks: Vec<Callback<M>>,
    recycled: Recycled,
}

impl<M: Model> Factory<M> {
    #[doc(hidden)]
    pub fn __new(definition: fn(&mut Faker) -> CreateBuilder<M>) -> Self {
        Self {
            definition,
            steps: Vec::new(),
            callbacks: Vec::new(),
            recycled: Recycled::default(),
        }
    }

    /// Changes each row's create after the definition and the earlier states.
    ///
    /// The closure receives the create builder and the [`Faker`].
    pub fn state(self, state: impl Fn(M::Create, &mut Faker) -> M::Create + Send + Sync + 'static) -> Self {
        self.step(move |create, fake, _, _| state(create.into(), fake).into())
    }

    /// Creates `children` with each row through `relation`.
    ///
    /// The `children` are a factory, or `count` of a factory through a `#[has_many]` or
    /// `#[belongs_to_many]` relation. Through a `#[belongs_to_many]` relation, `children` may also
    /// be existing models, or a pair of either and the values of their join rows, such as
    /// `(&tags, db::values! { pinned: true })`.
    ///
    /// When the child's model declares a `#[belongs_to]` relation back to the new row, each
    /// created child holds the row in that relation before the child's
    /// [`after_creating`](Self::after_creating) callbacks run.
    ///
    /// # Panics
    ///
    /// The compiler usually rejects a relation and children that don't fit. When the model has
    /// relations of several kinds to the same model, the check happens at runtime instead, and
    /// this method panics when `relation` is a `#[belongs_to]` relation, or when it's a
    /// `#[has_one]` relation and `children` is `count` of a factory.
    #[track_caller]
    pub fn has<R, Q, C>(self, relation: R, children: C) -> Self
    where
        R: Fn(&M) -> Q + Copy + Send + Sync + 'static,
        Q: ChildrenQuery<M>,
        C: IntoChildren<M, Q>,
    {
        let children = children_of(relation, children);
        self.step(move |create, _, scope, _| Q::__create(create, relation, &children, scope))
    }

    /// Gives each row `parent` through `relation`.
    ///
    /// The relation is a `#[belongs_to]` relation, or a `#[morph_to]` relation with a model of any
    /// type that its `#[morph]` enum lists. The parent is a model, a reference to one, or a
    /// factory, which creates one model for all the rows of a `create`.
    ///
    /// # Panics
    ///
    /// The compiler usually rejects a relation that isn't `#[belongs_to]` or `#[morph_to]`. When
    /// the model also has a `#[belongs_to]` relation to the same model, the check happens at
    /// runtime instead, and this method panics.
    #[track_caller]
    pub fn for_<R, Q, P>(self, relation: R, parent: P) -> Self
    where
        R: Fn(&M) -> Q + Copy + Send + Sync + 'static,
        Q: ParentQuery<M, P>,
    {
        Q::__for(self, relation, parent)
    }

    /// Uses `models` for each parent of their type that a definition or `for_` would otherwise
    /// create from a factory.
    ///
    /// The models apply to this factory and to the factories it runs. When `models` is a list,
    /// each parent gets one of its models at random.
    pub fn recycle<N: Model>(mut self, models: impl IntoModels<N>) -> Self {
        self.recycled = self.recycled.with(models.__models());
        self
    }

    /// Runs `callback` with each model the factory creates.
    ///
    /// The callback runs inside the create's transaction, once the model holds the related models
    /// that the factory wrote. An error from the callback rolls back the create.
    ///
    /// ```no_run
    /// # use laravel::model::{Faker, IntoCreate, create, factory, model};
    /// # #[model] pub struct User { pub id: i64, pub name: String }
    /// # #[factory(User)] pub struct UserFactory;
    /// # impl UserFactory { fn definition(fake: &mut Faker) -> impl IntoCreate<User> { create!(User { name: fake.name() }) } }
    /// impl UserFactory {
    ///     pub fn announced(self) -> Self {
    ///         self.after_creating(|user| async move {
    ///             tracing::info!(user = user.id, "Created a user");
    ///
    ///             Ok(())
    ///         })
    ///     }
    /// }
    /// ```
    pub fn after_creating<F, Fut>(mut self, callback: F) -> Self
    where
        F: Fn(M) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<()>> + Send + 'static,
    {
        self.callbacks.push(Arc::new(move |model| Box::pin(callback(model))));
        self
    }

    /// Returns `count` rows of the factory, which are created together.
    pub fn count(self, count: usize) -> Many<M> {
        Many { factory: self, count }
    }

    /// Returns the create of one row, built from the definition and the factory's states.
    ///
    /// Await it to create the row, or call a setter first to change a column.
    ///
    /// # Panics
    ///
    /// Panics when called outside an application, because the application holds the factory's fake
    /// data.
    #[track_caller]
    pub fn create(self) -> M::Create {
        self.build(&Scope::default(), 0).into()
    }

    #[doc(hidden)]
    pub fn __parent(self) -> Parent<M> {
        let scope = Scope::current();
        match scope.pick::<M>() {
            Some(model) => Parent::Model(model),
            // The factory builds its create once the row needs the parent, so a later value for...
            // the column leaves it unbuilt, and a model recycled after overrides replaces it...
            None => Parent::Later(Box::pin(async move {
                match scope.pick::<M>() {
                    Some(model) => Ok(model),
                    None => self.build(&scope, 0).run().await,
                }
            })),
        }
    }

    fn step(
        mut self,
        step: impl Fn(CreateBuilder<M>, &mut Faker, &Scope, usize) -> CreateBuilder<M> + Send + Sync + 'static,
    ) -> Self {
        self.steps.push(Arc::new(step));
        self
    }

    /// Returns the create of the row at `index` among the rows of one create.
    #[track_caller]
    fn build(&self, scope: &Scope, index: usize) -> CreateBuilder<M> {
        let scope = scope.recycling(&self.recycled);
        let _building = Building::enter(&scope);
        let mut fake = Faker::current();
        let mut create = (self.definition)(&mut fake);
        for step in &self.steps {
            create = step(create, &mut fake, &scope, index);
        }
        for callback in &self.callbacks {
            let callback = Arc::clone(callback);
            create = create.created(move |model| callback(model.clone()));
        }
        create.scope = Some(scope);
        create
    }
}

impl<M: Model> Clone for Factory<M> {
    fn clone(&self) -> Self {
        Self {
            definition: self.definition,
            steps: self.steps.clone(),
            callbacks: self.callbacks.clone(),
            recycled: self.recycled.clone(),
        }
    }
}

impl<M: Model> fmt::Debug for Factory<M> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Factory")
            .field("model", &M::META.name)
            .field("steps", &self.steps.len())
            .field("callbacks", &self.callbacks.len())
            .finish_non_exhaustive()
    }
}

impl<M: Model> IntoParent<M> for Factory<M> {
    fn __parent(self) -> Parent<M> {
        Factory::__parent(self)
    }
}

/// Several rows of a factory, which [`Factory::count`] returns.
///
/// It has the factory's generic methods and [`sequence`](Self::sequence), but not the states of
/// the application's factory. Call those states before `count`.
#[must_use = "a factory does nothing until it creates its rows"]
pub struct Many<M: Model> {
    factory: Factory<M>,
    count: usize,
}

impl<M: Model> Many<M> {
    /// Changes each row's create, like [`Factory::state`].
    pub fn state(self, state: impl Fn(M::Create, &mut Faker) -> M::Create + Send + Sync + 'static) -> Self {
        self.map(|factory| factory.state(state))
    }

    /// Changes each row's create by its position, counting from 0, such as to make every other
    /// user an admin.
    ///
    /// The closure receives the create builder, the [`Faker`], and the position.
    pub fn sequence(
        self,
        sequence: impl Fn(M::Create, &mut Faker, usize) -> M::Create + Send + Sync + 'static,
    ) -> Self {
        self.map(|factory| factory.step(move |create, fake, _, index| sequence(create.into(), fake, index).into()))
    }

    /// Creates `children` with each row, like [`Factory::has`].
    ///
    /// # Panics
    ///
    /// Panics in the same cases as [`Factory::has`].
    #[track_caller]
    pub fn has<R, Q, C>(self, relation: R, children: C) -> Self
    where
        R: Fn(&M) -> Q + Copy + Send + Sync + 'static,
        Q: ChildrenQuery<M>,
        C: IntoChildren<M, Q>,
    {
        let factory = self.factory.has(relation, children);
        Self { factory, ..self }
    }

    /// Gives each row `parent`, like [`Factory::for_`]. A factory creates one model, which every
    /// row belongs to.
    ///
    /// # Panics
    ///
    /// Panics in the same cases as [`Factory::for_`].
    #[track_caller]
    pub fn for_<R, Q, P>(self, relation: R, parent: P) -> Self
    where
        R: Fn(&M) -> Q + Copy + Send + Sync + 'static,
        Q: ParentQuery<M, P>,
    {
        let factory = self.factory.for_(relation, parent);
        Self { factory, ..self }
    }

    /// Uses `models` for the parents of their type, like [`Factory::recycle`].
    pub fn recycle<N: Model>(self, models: impl IntoModels<N>) -> Self {
        self.map(|factory| factory.recycle(models))
    }

    /// Runs `callback` with each model, like [`Factory::after_creating`].
    pub fn after_creating<F, Fut>(self, callback: F) -> Self
    where
        F: Fn(M) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<()>> + Send + 'static,
    {
        self.map(|factory| factory.after_creating(callback))
    }

    /// Returns the create of the rows, which runs in one transaction.
    ///
    /// Await it to create the rows and get them back in order.
    ///
    /// # Panics
    ///
    /// Panics when called outside an application, because the application holds the factory's fake
    /// data.
    #[track_caller]
    pub fn create(self) -> CreateMany<M> {
        CreateMany::new(self.builds())
    }

    /// Inserts the rows without reading them back, and returns the number of inserted rows.
    ///
    /// The method uses as few statements as the driver's limit on parameters allows. Like a
    /// model's `insert`, it sets timestamps and generated keys, and runs no hooks, no events, and
    /// no [`after_creating`](Self::after_creating) callbacks. Give it existing parents with `for_`
    /// or `recycle`.
    ///
    /// # Errors
    ///
    /// Returns an error when a row would create related models, when the factory has
    /// `after_creating` callbacks, when a row lacks a required column, or when a query fails.
    ///
    /// # Panics
    ///
    /// Panics when called outside an application, because the application holds the factory's fake
    /// data.
    #[track_caller]
    pub fn insert(self) -> impl Future<Output = Result<u64>> + Send + 'static {
        let location = Location::caller();
        let creates = self.builds();
        async move {
            let mut rows = Vec::with_capacity(creates.len());
            for create in creates {
                rows.push(create.into_row("insert", PARENTS_THAT_EXIST).await?);
            }
            let mut inserted = 0;
            for run in runs(rows) {
                let per_insert = (PARAMETERS / run[0].len().max(1)).max(1);
                for rows in run.chunks(per_insert) {
                    inserted += table_of::<M>().called_at(location).insert(rows.to_vec()).await?;
                }
            }
            Ok(inserted)
        }
    }

    #[track_caller]
    fn builds(&self) -> Vec<CreateBuilder<M>> {
        let scope = Scope::default();
        let mut builds = Vec::with_capacity(self.count);
        // A loop rather than `map`, so a missing application names the caller...
        for index in 0..self.count {
            builds.push(self.factory.build(&scope, index));
        }
        builds
    }

    fn map(self, change: impl FnOnce(Factory<M>) -> Factory<M>) -> Self {
        Self {
            factory: change(self.factory),
            count: self.count,
        }
    }
}

/// The most values that one insert binds. SQLite allows 32,766, and PostgreSQL and MySQL allow
/// 65,535.
const PARAMETERS: usize = 30_000;

impl<M: Model> Clone for Many<M> {
    fn clone(&self) -> Self {
        Self {
            factory: self.factory.clone(),
            count: self.count,
        }
    }
}

impl<M: Model> fmt::Debug for Many<M> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Many")
            .field("factory", &self.factory)
            .field("count", &self.count)
            .finish()
    }
}

/// The state that one `create` of a factory shares with the factories it runs.
///
/// It holds the recycled models and the parents that `for_` created.
#[derive(Clone, Default)]
#[doc(hidden)]
pub struct Scope {
    recycled: Recycled,
    /// The models that the create's `recycle` added after its factory built it. Every factory of
    /// the create shares them.
    late: Arc<Mutex<Recycled>>,
    shared: Arc<Mutex<HashMap<u64, Box<dyn Any + Send>>>>,
}

impl fmt::Debug for Scope {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("Scope").finish_non_exhaustive()
    }
}

impl Scope {
    /// Returns the scope of the factory whose definition or states are running, if any.
    fn current() -> Self {
        Building::current().unwrap_or_default()
    }

    fn recycling(&self, recycled: &Recycled) -> Self {
        Self {
            recycled: self.recycled.merge(recycled),
            late: Arc::clone(&self.late),
            shared: Arc::clone(&self.shared),
        }
    }

    /// Returns a random one of the models of type `N` that the create recycles.
    fn pick<N: Model>(&self) -> Option<N> {
        let late = self.late.lock().unwrap_or_else(PoisonError::into_inner).clone();
        self.recycled.merge(&late).pick()
    }

    /// Recycles `models` in every factory of the create, including the parents it already built.
    pub(super) fn recycle<N: Model>(&self, models: Vec<N>) {
        let mut late = self.late.lock().unwrap_or_else(PoisonError::into_inner);
        *late = late.with(models);
    }

    /// Returns the cell that holds the parent of the `for_` call `id` for the rows of this create.
    ///
    /// When the scope has a recycled model, the cell starts with it.
    fn shared<N: Model>(&self, id: u64) -> Arc<OnceCell<N>> {
        if let Some(cell) = self.shared.lock().unwrap_or_else(PoisonError::into_inner).get(&id) {
            return Arc::clone(
                cell.downcast_ref::<Arc<OnceCell<N>>>()
                    .expect("each `for_` call holds one model type"),
            );
        }

        let mut initial = Some(Arc::new(OnceCell::new_with(self.pick::<N>())));
        let cell = {
            let mut shared = self.shared.lock().unwrap_or_else(PoisonError::into_inner);
            let cell = shared
                .entry(id)
                .or_insert_with(|| Box::new(initial.take().expect("initial cell")));
            Arc::clone(
                cell.downcast_ref::<Arc<OnceCell<N>>>()
                    .expect("each `for_` call holds one model type"),
            )
        };
        drop(initial);
        cell
    }
}

/// The parent that `for_` gives each row.
#[doc(hidden)]
pub enum Shared<N: Model> {
    Model(N),
    /// A factory, which creates one parent for the rows of each create with that create's scope.
    /// When the scope recycles a parent, the factory uses it instead.
    Factory(MakeFactory<N>),
}

/// Creates a factory's model with the scope of the factory that it runs for.
type MakeFactory<N> = Arc<dyn Fn(&Scope) -> BoxFuture<'static, Result<N>> + Send + Sync>;

impl<N: Model> fmt::Debug for Shared<N> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Model(_) => formatter.write_str("Model"),
            Self::Factory(_) => formatter.write_str("Factory"),
        }
    }
}

impl<N: Model> Shared<N> {
    fn get(&self, scope: &Scope, id: u64) -> Parent<N> {
        match self {
            Self::Model(model) => Parent::Model(model.clone()),
            Self::Factory(make) => {
                let cell = scope.shared::<N>(id);
                if let Some(parent) = cell.get() {
                    return Parent::Model(parent.clone());
                }
                let make = Arc::clone(make);
                let scope = scope.clone();
                Parent::Later(Box::pin(async move {
                    let make = async || match scope.pick::<N>() {
                        Some(model) => Ok(model),
                        None => make(&scope).await,
                    };
                    cell.get_or_try_init(make).await.cloned()
                }))
            }
        }
    }
}

/// A parent that [`Factory::for_`] gives every row.
///
/// The parent is a model, a reference to one, or a factory, which creates one model for the rows
/// of each `create`.
#[diagnostic::on_unimplemented(
    message = "`{Self}` can't be the parent of every row",
    label = "expected a model, a reference to one, or a factory",
    note = "a create makes its model once; pass the factory, which `for_` runs for each `create`"
)]
pub trait ForParent<N: Model> {
    #[doc(hidden)]
    fn __for_parent(self) -> Shared<N>;
}

impl<N: Model> ForParent<N> for N {
    fn __for_parent(self) -> Shared<N> {
        Shared::Model(self)
    }
}

impl<N: Model> ForParent<N> for &N {
    fn __for_parent(self) -> Shared<N> {
        Shared::Model(self.clone())
    }
}

impl<N: Model> ForParent<N> for Factory<N> {
    fn __for_parent(self) -> Shared<N> {
        Shared::Factory(Arc::new(move |scope| self.build(scope, 0).run()))
    }
}

/// Returns a new id for one `for_` call, whose parent the rows of each `create` share.
fn shared_id() -> u64 {
    static SHARED: AtomicU64 = AtomicU64::new(0);
    SHARED.fetch_add(1, Ordering::Relaxed)
}

/// The query of a relation that [`Factory::for_`] gives `parent` through, which is a
/// `#[belongs_to]` or `#[morph_to]` relation's query.
#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "`for_` can't give a parent through a relation that returns `{Self}`",
    label = "expected a `#[belongs_to]` or `#[morph_to]` relation",
    note = "`for_` sets a `#[belongs_to]` or `#[morph_to]` parent; create other related models with `has`"
)]
pub trait ParentQuery<M: Model, P>: Sized {
    fn __for<R>(factory: Factory<M>, relation: R, parent: P) -> Factory<M>
    where
        R: Fn(&M) -> Self + Copy + Send + Sync + 'static;
}

impl<M: Model + __BelongsTo<N>, N: Model, P: ForParent<N>> ParentQuery<M, P> for Builder<N> {
    #[track_caller]
    fn __for<R>(factory: Factory<M>, relation: R, parent: P) -> Factory<M>
    where
        R: Fn(&M) -> Self + Copy + Send + Sync + 'static,
    {
        let definition = relation.__relation();
        let Some(set) = definition.parent_setter() else {
            panic!(
                "`{}` isn't a `#[belongs_to]` relation, so `for_` can't set it; create its models with `has`",
                definition.name()
            );
        };
        let id = shared_id();
        let parent = Arc::new(parent.__for_parent());
        factory.step(move |create, _, scope, _| set(create, parent.get(scope, id)))
    }
}

impl<K: MorphField, P: ForMorph<K::Enum>> ParentQuery<K::Parent, P> for MorphQuery<K> {
    fn __for<R>(factory: Factory<K::Parent>, _relation: R, parent: P) -> Factory<K::Parent>
    where
        R: Fn(&K::Parent) -> Self + Copy + Send + Sync + 'static,
    {
        let id = shared_id();
        let parent = parent.__for_morph();
        factory.step(move |create, _, scope, _| create.morph_to::<K>(parent(scope, id)))
    }
}

/// The parent of every row that [`Factory::for_`] gives through a `#[morph_to]` relation.
///
/// The parent is a model of the `#[morph]` enum `E`, a reference to one, or a factory for one.
#[doc(hidden)]
pub type MorphShared<E> = Arc<dyn Fn(&Scope, u64) -> MorphParent<E> + Send + Sync>;

/// A parent that [`Factory::for_`] gives every row through a `#[morph_to]` relation.
///
/// The parent is a reference to a model that the `#[morph]` enum `E` lists, or a factory for one.
#[diagnostic::on_unimplemented(
    message = "`{Self}` isn't a model that `{E}` lists",
    label = "expected a reference to a model of the `#[morph]` enum, or a factory of one",
    note = "pass one of the enum's models, such as `&post`, or a factory such as `Post::factory()`"
)]
pub trait ForMorph<E: Morph> {
    #[doc(hidden)]
    fn __for_morph(self) -> MorphShared<E>;
}

/// Converts the `for_` parent `parent` into one of `E`'s models.
#[doc(hidden)]
pub fn __for_morph<E, N>(parent: impl ForParent<N>) -> MorphShared<E>
where
    E: Morph + Variant<N>,
    N: Model,
{
    let parent = parent.__for_parent();
    Arc::new(move |scope, id| MorphParent::__of(parent.get(scope, id)))
}

impl<E: Morph + Variant<N>, N: Model> ForMorph<E> for &N {
    fn __for_morph(self) -> MorphShared<E> {
        __for_morph::<E, N>(self)
    }
}

impl<E: Morph + Variant<N>, N: Model> ForMorph<E> for Factory<N> {
    fn __for_morph(self) -> MorphShared<E> {
        __for_morph::<E, N>(self)
    }
}

/// The recycled models, stored as one `Arc<Vec<N>>` for each model type.
#[derive(Clone, Default)]
struct Recycled(Arc<Vec<(TypeId, Arc<dyn Any + Send + Sync>)>>);

impl Recycled {
    fn with<N: Model>(&self, models: Vec<N>) -> Self {
        let mut recycled = (*self.0).clone();
        recycled.push((TypeId::of::<N>(), Arc::new(models)));
        Self(Arc::new(recycled))
    }

    fn merge(&self, other: &Self) -> Self {
        if other.0.is_empty() {
            return self.clone();
        }
        let mut recycled = (*self.0).clone();
        recycled.extend(other.0.iter().cloned());
        Self(Arc::new(recycled))
    }

    /// Returns a random one of the recycled models of type `N`.
    fn pick<N: Model>(&self) -> Option<N> {
        let models: Vec<&N> = self
            .0
            .iter()
            .filter(|(model, _)| *model == TypeId::of::<N>())
            .filter_map(|(_, models)| models.downcast_ref::<Vec<N>>())
            .flatten()
            .collect();
        if models.is_empty() {
            return None;
        }
        Some(models[fake::rand::random_range(0..models.len())].clone())
    }
}

thread_local! {
    /// The scopes of the factories whose definitions and states are running on this thread.
    static BUILDING: RefCell<Vec<Scope>> = const { RefCell::new(Vec::new()) };
}

/// A guard that marks a factory's definition and states as running with its scope while it
/// lives.
struct Building;

impl Building {
    fn enter(scope: &Scope) -> Self {
        BUILDING.with_borrow_mut(|scopes| scopes.push(scope.clone()));
        Self
    }

    fn current() -> Option<Scope> {
        BUILDING.with_borrow(|scopes| scopes.last().cloned())
    }
}

impl Drop for Building {
    fn drop(&mut self) {
        BUILDING.with_borrow_mut(Vec::pop);
    }
}

/// Returns the hash of `password`.
///
/// A factory's definitions and states share one hash for each password in the application, so
/// creating many users hashes their password only once.
pub(super) fn hash(password: String) -> BoxFuture<'static, Result<PasswordHash>> {
    let shared = Building::current().and_then(|_| Context::current()).map(|context| {
        let mut passwords = context
            .part::<crate::model::Factories>()
            .passwords
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        Arc::clone(passwords.entry(password.clone()).or_default())
    });
    Box::pin(async move {
        match shared {
            Some(hash) => hash.get_or_try_init(|| crate::hash::make(password)).await.cloned(),
            None => crate::hash::make(password).await,
        }
    })
}

/// Models of `N` for [`Factory::recycle`], which may be a model, a reference to one, or a `Vec` or
/// slice of them.
#[diagnostic::on_unimplemented(
    message = "`{Self}` isn't a model or a list of models",
    label = "expected a model, a reference to one, or a `Vec` or slice of them"
)]
pub trait IntoModels<N: Model> {
    #[doc(hidden)]
    fn __models(self) -> Vec<N>;
}

impl<N: Model> IntoModels<N> for N {
    fn __models(self) -> Vec<N> {
        vec![self]
    }
}

impl<N: Model> IntoModels<N> for &N {
    fn __models(self) -> Vec<N> {
        vec![self.clone()]
    }
}

impl<N: Model> IntoModels<N> for Vec<N> {
    fn __models(self) -> Vec<N> {
        self
    }
}

impl<N: Model> IntoModels<N> for &[N] {
    fn __models(self) -> Vec<N> {
        self.to_vec()
    }
}

impl<N: Model> IntoModels<N> for &Vec<N> {
    fn __models(self) -> Vec<N> {
        self.clone()
    }
}

type ChildCreates<N> = Arc<dyn Fn(&Scope) -> Vec<CreateBuilder<N>> + Send + Sync>;

/// The related models that [`Factory::has`] creates or attaches for each row.
#[doc(hidden)]
pub struct Children<N: Model> {
    /// The number of related models for each row.
    count: usize,
    /// The creates of the related models for one row.
    creates: Option<ChildCreates<N>>,
    /// The existing models to attach.
    existing: Arc<Vec<N>>,
    /// The values of each join row, by the related model's position.
    values: Option<Arc<dyn Fn(usize) -> Values + Send + Sync>>,
}

impl<N: Model> fmt::Debug for Children<N> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Children")
            .field("existing", &self.existing.len())
            .finish_non_exhaustive()
    }
}

impl<N: Model> Children<N> {
    fn created(count: usize, factory: Factory<N>) -> Self {
        Self {
            count,
            creates: Some(Arc::new(move |scope| {
                (0..count).map(|index| factory.build(scope, index)).collect()
            })),
            existing: Arc::new(Vec::new()),
            values: None,
        }
    }

    /// Returns these children with `values` for the join row of each child, by its position.
    fn with_values(self, values: impl Fn(usize) -> Values + Send + Sync + 'static) -> Self {
        Self {
            values: Some(Arc::new(values)),
            ..self
        }
    }

    fn existing(models: Vec<N>) -> Self {
        Self {
            count: models.len(),
            creates: None,
            existing: Arc::new(models),
            values: None,
        }
    }
}

/// The related models that [`Factory::has`] accepts through a relation of `P` whose method
/// returns `Q`.
///
/// Every relation accepts a factory, and a `#[has_many]` relation also accepts `count` of one. A
/// `#[belongs_to_many]` relation also accepts existing models, alone or in an array, `Vec`, or
/// slice, by value or by reference. It also accepts a pair of any of these and the values of
/// their join rows.
#[diagnostic::on_unimplemented(
    message = "`{Self}` can't be the related models of this relation",
    label = "expected a factory of the related model, or `count` of one",
    note = "through a `#[belongs_to_many]` relation, `has` also takes models that exist, and a pair of either and `db::values!`"
)]
pub trait IntoChildren<P: Model, Q: RelationQuery> {
    #[doc(hidden)]
    fn __children(self) -> Children<Q::Related>;
}

impl<P: Model + __Has<N>, N: Model> IntoChildren<P, Builder<N>> for Factory<N> {
    fn __children(self) -> Children<N> {
        Children::created(1, self)
    }
}

impl<P: Model, N: Model, J: JoinItem<N>> IntoChildren<P, ManyToMany<P, N, J>> for Factory<N> {
    fn __children(self) -> Children<N> {
        Children::created(1, self)
    }
}

impl<P: Model + __HasMany<N>, N: Model> IntoChildren<P, Builder<N>> for Many<N> {
    fn __children(self) -> Children<N> {
        Children::created(self.count, self.factory)
    }
}

impl<P: Model, N: Model, J: JoinItem<N>> IntoChildren<P, ManyToMany<P, N, J>> for Many<N> {
    fn __children(self) -> Children<N> {
        Children::created(self.count, self.factory)
    }
}

impl<P: Model, N: Model, J: JoinItem<N>> IntoChildren<P, ManyToMany<P, N, J>> for &N {
    fn __children(self) -> Children<N> {
        Children::existing(vec![self.clone()])
    }
}

impl<P: Model, N: Model, J: JoinItem<N>> IntoChildren<P, ManyToMany<P, N, J>> for &[N] {
    fn __children(self) -> Children<N> {
        Children::existing(self.to_vec())
    }
}

impl<P: Model, N: Model, J: JoinItem<N>> IntoChildren<P, ManyToMany<P, N, J>> for &Vec<N> {
    fn __children(self) -> Children<N> {
        Children::existing(self.clone())
    }
}

impl<P: Model, N: Model, J: JoinItem<N>> IntoChildren<P, ManyToMany<P, N, J>> for Vec<N> {
    fn __children(self) -> Children<N> {
        Children::existing(self)
    }
}

impl<P: Model, N: Model, J: JoinItem<N>> IntoChildren<P, ManyToMany<P, N, J>> for Vec<&N> {
    fn __children(self) -> Children<N> {
        Children::existing(self.into_iter().cloned().collect())
    }
}

impl<P: Model, N: Model, J: JoinItem<N>> IntoChildren<P, ManyToMany<P, N, J>> for &[&N] {
    fn __children(self) -> Children<N> {
        Children::existing(self.iter().copied().cloned().collect())
    }
}

impl<P: Model, N: Model, J: JoinItem<N>, const COUNT: usize> IntoChildren<P, ManyToMany<P, N, J>> for [N; COUNT] {
    fn __children(self) -> Children<N> {
        Children::existing(self.into())
    }
}

impl<P: Model, N: Model, J: JoinItem<N>, const COUNT: usize> IntoChildren<P, ManyToMany<P, N, J>> for [&N; COUNT] {
    fn __children(self) -> Children<N> {
        Children::existing(self.into_iter().cloned().collect())
    }
}

impl<P: Model, N: Model, J: JoinItem<N>, const COUNT: usize> IntoChildren<P, ManyToMany<P, N, J>> for &[N; COUNT] {
    fn __children(self) -> Children<N> {
        Children::existing(self.to_vec())
    }
}

/// Related models with the same values for each of their join rows, through a relation without
/// a join row.
impl<P, N, C> IntoChildren<P, ManyToMany<P, N>> for (C, Values)
where
    P: Model,
    N: Model,
    C: IntoChildren<P, ManyToMany<P, N>>,
{
    fn __children(self) -> Children<N> {
        let (children, values) = self;
        children.__children().with_values(move |_| values.clone())
    }
}

/// Related models with the same values for each of their join rows, through a relation with the
/// join row `J`.
impl<P, N, J, C> IntoChildren<P, ManyToMany<P, N, J>> for (C, JoinValues<J>)
where
    P: Model,
    N: Model,
    J: JoinRow,
    C: IntoChildren<P, ManyToMany<P, N, J>>,
{
    fn __children(self) -> Children<N> {
        let (children, values) = self;
        let values = values.into_values();
        children.__children().with_values(move |_| values.clone())
    }
}

/// Related models with the values of each join row by the related model's position.
impl<P, N, J, C, F> IntoChildren<P, ManyToMany<P, N, J>> for (C, F)
where
    P: Model,
    N: Model,
    J: JoinItem<N>,
    C: IntoChildren<P, ManyToMany<P, N, J>>,
    F: Fn(usize) -> J::Values + Send + Sync + 'static,
{
    fn __children(self) -> Children<N> {
        let (children, values) = self;
        children
            .__children()
            .with_values(move |index| J::__values(values(index)))
    }
}

/// A query that a relation of `P` returns, through which [`Factory::has`] writes related models.
///
/// The query is either a model query or a [`ManyToMany`].
pub trait ChildrenQuery<P: Model>: RelationQuery {
    #[doc(hidden)]
    fn __create<R>(
        create: CreateBuilder<P>,
        relation: R,
        children: &Children<Self::Related>,
        scope: &Scope,
    ) -> CreateBuilder<P>
    where
        R: Fn(&P) -> Self + Copy + Send + Sync + 'static;
}

impl<P: Model, N: Model> ChildrenQuery<P> for Builder<N> {
    fn __create<R>(create: CreateBuilder<P>, relation: R, children: &Children<N>, scope: &Scope) -> CreateBuilder<P>
    where
        R: Fn(&P) -> Self + Copy + Send + Sync + 'static,
    {
        let creates = children
            .creates
            .as_ref()
            .map_or_else(Vec::new, |creates| creates(scope));
        create.children(relation, creates)
    }
}

impl<P: Model, N: Model, J: JoinItem<N>> ChildrenQuery<P> for ManyToMany<P, N, J> {
    fn __create<R>(create: CreateBuilder<P>, relation: R, children: &Children<N>, scope: &Scope) -> CreateBuilder<P>
    where
        R: Fn(&P) -> Self + Copy + Send + Sync + 'static,
    {
        let mut create = match &children.creates {
            Some(creates) => {
                let values = children.values.clone();
                create.children_through(relation, creates(scope), move |query: Self, child, index| {
                    query.attaching_with(child, values.as_ref().map(|values| values(index)))
                })
            }
            None => create,
        };
        if children.existing.is_empty() {
            return create;
        }
        let collected = create.collected(relation);
        let existing = Arc::clone(&children.existing);
        let values = children.values.clone();
        let location = create.location();
        create.after(move |parent| {
            let rows = existing
                .iter()
                .enumerate()
                .map(|(index, model)| {
                    let key = N::META.key.get(model).clone();
                    (key, values.as_ref().map(|values| values(index)))
                })
                .collect();
            collected
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .extend(existing.iter().cloned());
            Box::pin(relation(parent).insert_rows(rows, location))
        })
    }
}

/// Returns `children` through `relation`, after checking them against the relation's kind.
#[track_caller]
fn children_of<M, R, Q, C>(relation: R, children: C) -> Children<Q::Related>
where
    M: Model,
    R: Fn(&M) -> Q + Copy + Send + Sync + 'static,
    Q: ChildrenQuery<M>,
    C: IntoChildren<M, Q>,
{
    let definition = relation.__relation();
    assert!(
        definition.parent_setter().is_none(),
        "`{}` is a `#[belongs_to]` relation, so `has` can't create its model; give the parent with `for_`",
        definition.name()
    );
    let children = children.__children();
    assert!(
        !definition.holds_one() || children.count == 1,
        "`{}` is a `#[has_one]` relation, so `has` takes one factory, not `count({})` of one",
        definition.name(),
        children.count
    );
    children
}

impl<M: Model> CreateBuilder<M> {
    /// Creates `children` with the row through `relation`, as [`Factory::has`] does for each row
    /// of a factory, such as after `create!(Video::factory() { title: "Intro" })`.
    ///
    /// # Panics
    ///
    /// Panics in the same cases as [`Factory::has`].
    #[track_caller]
    pub fn has<R, Q, C>(self, relation: R, children: C) -> Self
    where
        R: Fn(&M) -> Q + Copy + Send + Sync + 'static,
        Q: ChildrenQuery<M>,
        C: IntoChildren<M, Q>,
    {
        let children = children_of(relation, children);
        let scope = self.scope.clone().unwrap_or_else(Scope::current);
        Q::__create(self, relation, &children, &scope)
    }

    /// Uses `models` for each parent of their type that the factories of the create would
    /// otherwise create, like [`Factory::recycle`], such as after
    /// `create!(Comment::factory() { body: "Hi" })`.
    ///
    /// # Panics
    ///
    /// Panics when the create doesn't come from a factory, because only a factory recycles
    /// models.
    #[track_caller]
    pub fn recycle<N: Model>(self, models: impl IntoModels<N>) -> Self {
        let Some(scope) = &self.scope else {
            panic!(
                "`recycle` replaces the parents that a factory would create, so start the create from `{}::factory()`",
                M::META.name
            );
        };
        scope.recycle(models.__models());
        self
    }
}
