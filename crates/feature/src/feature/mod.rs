//! `laravel::feature`, which the `laravel-rust` package documents.

mod any;
mod check;
mod middleware;
mod store;

use std::any::{Any, TypeId};
use std::fmt;
use std::future::Future;

use futures_util::future::BoxFuture;
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::auth::Authenticatable;
use crate::context::{Context, Internals};
use crate::error::Result;

pub use self::any::{AnyFlag, defined, find, similar};
pub use self::check::{Fakes, Memos};
#[cfg(feature = "minijinja")]
pub use self::middleware::add_template_function;
pub use self::middleware::{__RequestScope, RequireFeature, ShareFeatures};
pub use self::store::{Drivers, DriversInternals, FeatureStore, Store, StoredValues};

/// Make a function a feature flag.
///
/// The function decides the feature's first value for a scope. The attribute turns it into a unit
/// struct of the same name, which the [`feature`](self) functions take:
///
/// ```no_run,standalone_crate
/// use laravel::feature::flag;
/// use laravel::lottery::Lottery;
///
/// # pub struct User { pub is_staff: bool }
/// # impl laravel::feature::HasFeatures for User {
/// #     fn feature_key(&self) -> laravel::feature::ScopeKey { laravel::feature::ScopeKey::new("User", 1) }
/// # }
/// # pub struct Flags { pub checkout_paused: bool, pub maintenance: bool }
/// #[derive(Clone, serde::Serialize, serde::Deserialize)]
/// #[serde(rename_all = "kebab-case")]
/// pub enum ButtonColor { BlueSapphire, SeafoamGreen, TartOrange }
///
/// #[flag]
/// pub async fn new_api(user: &User) -> bool {
///     user.is_staff || Lottery::odds(1, 100).draw()
/// }
///
/// #[flag(name = "purchase-button")]
/// pub fn purchase_button(_user: &User) -> Option<ButtonColor> {
///     Some(ButtonColor::SeafoamGreen)
/// }
///
/// #[flag(before = new_checkout_paused)]
/// pub fn new_checkout(_user: &User) -> bool {
///     true
/// }
///
/// fn new_checkout_paused(user: &User) -> Option<bool> {
///     laravel::config().section::<Flags>().checkout_paused.then_some(user.is_staff)
/// }
///
/// #[flag]
/// pub fn holiday_banner(user: Option<&User>) -> bool {
///     user.is_none()
/// }
///
/// #[flag(before = maintenance_from_config)]
/// pub fn maintenance_banner() -> bool {
///     false
/// }
///
/// fn maintenance_from_config() -> Option<bool> {
///     laravel::config().section::<Flags>().maintenance.then_some(true)
/// }
/// ```
///
/// The first parameter decides the feature's scope:
///
/// - `&User` checks the feature for a user. The feature is inactive for guests, and neither the
///   function nor its `before` hook runs for them.
/// - `Option<&User>` also runs for guests, with `None`, and every guest shares one value.
/// - Without a scope parameter, the feature has one value for the whole application.
///
/// The other parameters are [`Inject<T>`](crate::container::Inject) services and
/// [`Section<T>`](struct@crate::config::Section) config sections, in any order. Laravel resolves
/// them only when the function runs. A check that finds a stored value doesn't resolve them, and a
/// stored value doesn't change when the config changes.
///
/// The function returns `bool`, or `Option<T>` for a rich value, where `None` means inactive. It
/// may also return a `laravel::Result` of either, and it may be async. The store keeps rich values
/// as JSON, so `T` must implement `Serialize`, `Deserialize`, and `Clone`.
///
/// `name = ".."` sets the stored name, which defaults to the function's name. Keep the name
/// stable, because renaming it orphans every stored value. The application fails to boot when two
/// features share a name.
///
/// `before = function` names a hook that runs on every check, before Laravel reads the stored
/// value. The hook takes the feature's scope parameter, or no parameters for an application-wide
/// feature, and returns an `Option` of the feature's value. `Some` takes priority over the stored
/// value without replacing it, and `None` lets the stored value decide. To follow config on every
/// check, read the config in the hook, as `maintenance_from_config` does.
///
/// A feature checks one scope type, so checking it for another type doesn't compile:
///
/// ```compile_fail,E0271
/// use laravel::feature::{flag, HasFeatures, ScopeKey};
///
/// pub struct User;
/// pub struct Team;
/// # impl HasFeatures for User {
/// #     fn feature_key(&self) -> ScopeKey { ScopeKey::new("User", 1) }
/// # }
/// # impl HasFeatures for Team {
/// #     fn feature_key(&self) -> ScopeKey { ScopeKey::new("Team", 1) }
/// # }
///
/// #[flag]
/// pub fn new_api(_user: &User) -> bool { true }
///
/// async fn check(team: Team) -> laravel::Result<bool> {
///     team.features().active(new_api).await
/// }
/// ```
///
/// A rich feature activates with a value, so [`activate`] doesn't take one:
///
/// ```compile_fail,E0271
/// use laravel::feature::{self, flag};
///
/// #[flag]
/// pub fn greeting() -> Option<String> { None }
///
/// async fn launch() -> laravel::Result<()> {
///     feature::activate(greeting).await
/// }
/// ```
///
/// Only the scope is borrowed. A parameter after the scope that isn't `Inject<T>` or `Section<T>`
/// doesn't compile:
///
/// ```compile_fail,E0277
/// # use laravel::feature::{HasFeatures, ScopeKey};
/// # pub struct User;
/// # impl HasFeatures for User {
/// #     fn feature_key(&self) -> ScopeKey { ScopeKey::new("User", 1) }
/// # }
/// pub struct Plans;
///
/// #[laravel::feature::flag]
/// pub fn new_api(_user: &User, _plans: Plans) -> bool { true }
/// ```
pub use laravel_rust_macros::flag;

/// A feature flag, which [`#[flag]`](macro@flag) implements for the unit struct it makes from a
/// function.
///
/// Don't implement this trait yourself, because its hidden methods belong to the attribute.
pub trait Feature: Copy + Send + Sync + 'static {
    /// The stored name, which is the function's name unless `#[flag(name = "..")]` sets another.
    const NAME: &'static str;

    /// The type the feature is checked for: the type the function borrows, or [`Global`] when the
    /// function takes no scope.
    type Scope: HasFeatures;

    /// The type the feature resolves to: `bool`, or `Option<T>` for a rich value.
    type Value: Value;

    /// What the function receives for a scope: `&Scope`, `Option<&Scope>`, or `()`.
    #[doc(hidden)]
    type __Input<'a>;

    /// `None` when the function doesn't run for this scope, which is a guest when it takes `&Scope`.
    #[doc(hidden)]
    fn __input(scope: Option<&Self::Scope>) -> Option<Self::__Input<'_>>;

    #[doc(hidden)]
    fn __before(scope: Option<&Self::Scope>) -> Option<Self::Value>;

    /// `None` when the function doesn't run for this scope, which is a guest when it takes `&Scope`.
    #[doc(hidden)]
    fn __resolve(scope: Option<&Self::Scope>) -> Option<impl Future<Output = Result<Self::Value>> + Send>;
}

/// A feature's value, which is `bool`, or `Option<T>` for a rich value such as a button color.
///
/// `false` and `None` are inactive, and the store keeps both as JSON `false`. The store keeps
/// `Some(value)` as the value's JSON. When a stored value no longer decodes, such as an enum
/// variant you removed, Laravel resolves the feature again and replaces the stored value.
#[diagnostic::on_unimplemented(
    message = "a feature can't return `{Self}`",
    note = "return `bool`, `Option<T>` for a rich value, or a `laravel::Result` of either"
)]
pub trait Value: Clone + Send + Sync + 'static + sealed::Sealed {}

impl Value for bool {}

impl<T> Value for Option<T> where T: Serialize + DeserializeOwned + Clone + Send + Sync + 'static {}

mod sealed {
    use serde::Serialize;
    use serde::de::DeserializeOwned;
    use serde_json::Value as Json;

    pub trait Sealed: Sized {
        const RICH: bool;

        fn is_active(&self) -> bool;

        fn inactive() -> Self;

        fn to_json(&self) -> crate::Result<Json>;

        /// `None` when the JSON doesn't fit the type, so the feature resolves again.
        fn from_json(json: &Json) -> Option<Self>;

        /// The value an `AnyFlag` writes, which must fit the type exactly.
        fn decode(json: Json) -> serde_json::Result<Self>;
    }

    impl Sealed for bool {
        const RICH: bool = false;

        fn is_active(&self) -> bool {
            *self
        }

        fn inactive() -> Self {
            false
        }

        fn to_json(&self) -> crate::Result<Json> {
            Ok(Json::Bool(*self))
        }

        fn from_json(json: &Json) -> Option<Self> {
            Some(*json != Json::Bool(false))
        }

        fn decode(json: Json) -> serde_json::Result<Self> {
            serde_json::from_value(json)
        }
    }

    impl<T: Serialize + DeserializeOwned> Sealed for Option<T> {
        const RICH: bool = true;

        fn is_active(&self) -> bool {
            self.is_some()
        }

        fn inactive() -> Self {
            None
        }

        fn to_json(&self) -> crate::Result<Json> {
            let Some(value) = self else {
                return Ok(Json::Bool(false));
            };

            let json = serde_json::to_value(value)?;
            if json == Json::Bool(false) {
                return Err(crate::error::fail(
                    "a rich feature value can't serialize to `false`, which is stored as inactive",
                ));
            }

            Ok(json)
        }

        fn from_json(json: &Json) -> Option<Self> {
            if *json == Json::Bool(false) {
                return Some(None);
            }

            T::deserialize(json).ok().map(Some)
        }

        fn decode(json: Json) -> serde_json::Result<Self> {
            if json == Json::Bool(false) {
                return Ok(None);
            }

            serde_json::from_value(json).map(Some)
        }
    }
}

/// What a `#[flag]` function may return: a [`Value`], or a `laravel::Result` of one.
#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "a feature can't return `{Self}`",
    note = "return `bool`, `Option<T>` for a rich value, or a `laravel::Result` of either"
)]
pub trait __Outcome {
    type Value: Value;

    fn into_result(self) -> Result<Self::Value>;
}

impl<V: Value> __Outcome for V {
    type Value = V;

    fn into_result(self) -> Result<V> {
        Ok(self)
    }
}

impl<V: Value> __Outcome for Result<V> {
    type Value = V;

    fn into_result(self) -> Result<V> {
        self
    }
}

/// A flag that the [`feature`](self) functions take: a `#[flag]`, checked when it compiles, or an
/// [`AnyFlag`], checked when it runs.
#[doc(hidden)]
pub trait __Flag: Send + Sync {
    /// The flag's [`Value`], or its JSON for an `AnyFlag`.
    type Value: Send;

    fn __is_active(value: &Self::Value) -> bool;

    fn __inactive() -> Self::Value;

    fn __write_everyone(self, value: Option<Self::Value>) -> impl Future<Output = Result<()>> + Send;
}

/// A flag that [`Features`] of the scope type `S` take.
#[doc(hidden)]
pub trait __For<S: HasFeatures>: __Flag {
    fn __value(self, scope: Option<&S>) -> impl Future<Output = Result<Self::Value>> + Send;

    /// Store `Some(value)`, or delete the stored value.
    fn __write(self, scope: Option<&S>, value: Option<Self::Value>) -> impl Future<Output = Result<()>> + Send;
}

/// A flag that `activate` stores `true` for.
#[doc(hidden)]
pub trait __Activate: __Flag {
    fn __active(&self) -> Result<Self::Value>;
}

/// A flag that `activate_with` stores a `T` for.
#[doc(hidden)]
pub trait __ActivateWith<T>: __Flag {
    fn __with(&self, value: T) -> Result<Self::Value>;
}

/// A flag that the application-wide functions, such as [`active`], take.
#[doc(hidden)]
pub trait __Global: __Flag {
    type Scope: __ApplicationWide;
}

impl<F: Feature> __Flag for F {
    type Value = F::Value;

    fn __is_active(value: &F::Value) -> bool {
        sealed::Sealed::is_active(value)
    }

    fn __inactive() -> F::Value {
        sealed::Sealed::inactive()
    }

    async fn __write_everyone(self, value: Option<F::Value>) -> Result<()> {
        check::write_everyone::<F>(value).await
    }
}

impl<S: HasFeatures, F: Feature<Scope = S>> __For<S> for F {
    async fn __value(self, scope: Option<&S>) -> Result<F::Value> {
        check::value::<F>(scope).await
    }

    async fn __write(self, scope: Option<&S>, value: Option<F::Value>) -> Result<()> {
        check::write::<F>(scope, value).await
    }
}

impl<F: Feature<Value = bool>> __Activate for F {
    fn __active(&self) -> Result<bool> {
        Ok(true)
    }
}

pub(crate) struct Input<T>(T);

impl<T> From<T> for Input<T> {
    fn from(value: T) -> Self {
        Self(value)
    }
}

impl<T: Clone> From<&T> for Input<T> {
    fn from(value: &T) -> Self {
        Self(value.clone())
    }
}

impl<T: Send + Sync, I: Into<Input<T>>, F: Feature<Value = Option<T>>> __ActivateWith<I> for F {
    fn __with(&self, value: I) -> Result<Option<T>> {
        Ok(Some(value.into().0))
    }
}

impl<F: Feature> __Global for F
where
    F::Scope: __ApplicationWide,
{
    type Scope = F::Scope;
}

/// A type that features are checked for, such as a user or a team.
///
/// Check and change a scope's features through [`features`](Self::features). Every
/// [`Authenticatable`] user has features, keyed by the type's name and the user's ID, as `User|42`.
/// Implement this trait for other scopes:
///
/// ```no_run
/// use laravel::feature::{HasFeatures, ScopeKey};
///
/// pub struct Team {
///     pub id: i64,
/// }
///
/// impl HasFeatures for Team {
///     fn feature_key(&self) -> ScopeKey {
///         ScopeKey::new("Team", self.id)
///     }
/// }
/// ```
///
/// [`Global`] is the scope of application-wide features. The prelude imports this trait, so
/// `features` is available without an import.
#[diagnostic::on_unimplemented(
    message = "`{Self}` doesn't have features",
    note = "implement `laravel::feature::HasFeatures` for `{Self}`, with its `feature_key`"
)]
pub trait HasFeatures: Sized + Send + Sync + 'static {
    /// The key the store keeps this scope's values under.
    ///
    /// Keep the key stable across deploys, because changing it orphans every stored value of the
    /// type.
    fn feature_key(&self) -> ScopeKey;

    /// Check and change features for this scope.
    ///
    /// ```no_run,standalone_crate
    /// # use laravel::feature::{flag, HasFeatures, ScopeKey};
    /// # pub struct Team;
    /// # impl HasFeatures for Team {
    /// #     fn feature_key(&self) -> ScopeKey { ScopeKey::new("Team", 1) }
    /// # }
    /// # #[flag] fn billing_v2(_team: &Team) -> bool { true }
    /// # async fn example(team: Team) -> laravel::Result<()> {
    /// if team.features().active(billing_v2).await? {
    ///     // ...
    /// }
    /// # Ok(()) }
    /// ```
    fn features(&self) -> Features<'_, Self> {
        Features { scope: Some(self) }
    }
}

/// Check and change features on an `Option<S>` or `Option<&S>`, treating `None` as a guest.
///
/// The prelude imports this trait, so `user.features()` works on `Option<User>` and
/// `Option<&User>` without an extra import:
///
/// ```no_run,standalone_crate
/// # use laravel::feature::{flag, HasFeatures, OptionalFeatures, ScopeKey};
/// # pub struct User;
/// # impl HasFeatures for User {
/// #     fn feature_key(&self) -> ScopeKey { ScopeKey::new("User", 1) }
/// # }
/// # #[flag] fn holiday_banner(user: Option<&User>) -> bool { user.is_none() }
/// # async fn example(user: Option<User>) -> laravel::Result<()> {
/// let banner = user.features().active(holiday_banner).await?;
/// # Ok(()) }
/// ```
pub trait OptionalFeatures<S: HasFeatures> {
    /// Check and change features for the scope, or for a guest when `None`.
    fn features(&self) -> Features<'_, S>;
}

impl<S: HasFeatures> OptionalFeatures<S> for Option<S> {
    fn features(&self) -> Features<'_, S> {
        Features { scope: self.as_ref() }
    }
}

impl<S: HasFeatures> OptionalFeatures<S> for Option<&S> {
    fn features(&self) -> Features<'_, S> {
        Features { scope: *self }
    }
}

/// A user's key is its type's name and ID, as `User|42`.
impl<U: Authenticatable> HasFeatures for U {
    /// # Panics
    ///
    /// Panics if the user's ID doesn't serialize to JSON.
    fn feature_key(&self) -> ScopeKey {
        let id = crate::auth::id_string(&self.auth_id())
            .unwrap_or_else(|error| panic!("the user's ID doesn't serialize: {error}"));

        ScopeKey::new(short_type_name(std::any::type_name::<U>()), id)
    }
}

/// The scope of application-wide features, whose function takes no scope.
///
/// For example, `fn maintenance_banner() -> bool` is an application-wide feature. The free
/// functions, such as [`active`], check these features, so you name this type only to ask whether
/// a flag is application-wide.
///
/// ```
/// use laravel::feature::{self, Global, flag};
///
/// #[flag]
/// fn maintenance_banner() -> bool {
///     false
/// }
///
/// let application_wide: Vec<String> = feature::defined()
///     .filter(|flag| flag.is_for::<Global>())
///     .map(|flag| flag.name().to_owned())
///     .collect();
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Global;

impl HasFeatures for Global {
    fn feature_key(&self) -> ScopeKey {
        ScopeKey("__laravel_global".to_owned())
    }
}

/// `User` for `app::models::User`, and `Account` for `app::Account<Admin>`.
fn short_type_name(path: &'static str) -> &'static str {
    let path = path.split_once('<').map_or(path, |(path, _)| path);

    path.rsplit_once("::").map_or(path, |(_, name)| name)
}

/// The scope of application-wide features, which the free functions check.
#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "this function checks application-wide features, not `{Self}` features",
    note = "check a `{Self}` feature through its scope, as `user.features().active(new_api)`, or through `feature::guest::<{Self}>()` for a guest"
)]
pub trait __ApplicationWide: HasFeatures {
    const SCOPE: &'static Self;
}

impl __ApplicationWide for Global {
    const SCOPE: &'static Self = &Global;
}

/// How the store identifies a scope, by its kind and ID, as `User|42`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ScopeKey(String);

impl ScopeKey {
    /// Create the key for the `kind` value with this ID.
    ///
    /// Use a short kind that stays stable, such as the type's name, rather than a Rust path.
    ///
    /// ```
    /// use laravel::feature::ScopeKey;
    ///
    /// assert_eq!(ScopeKey::new("Team", 42).as_str(), "Team|42");
    /// ```
    pub fn new(kind: &str, id: impl fmt::Display) -> Self {
        Self(format!("{kind}|{id}"))
    }

    pub(crate) fn guest() -> Self {
        Self("__laravel_null".to_owned())
    }

    /// The key as the store keeps it.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ScopeKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Whether the application-wide feature is active, meaning its value is `true`, or `Some` for a
/// rich value.
///
/// ```no_run,standalone_crate
/// # use laravel::feature::{self, flag};
/// # #[flag] fn maintenance_banner() -> bool { false }
/// # async fn example() -> laravel::Result<()> {
/// if feature::active(maintenance_banner).await? {
///     // ...
/// }
/// # Ok(()) }
/// ```
///
/// Check a feature of another scope through the scope, as in `user.features().active(new_api)`.
/// Passing a scoped feature to this function doesn't compile:
///
/// ```compile_fail,E0277
/// # use laravel::feature::{self, flag, HasFeatures, ScopeKey};
/// # pub struct User;
/// # impl HasFeatures for User {
/// #     fn feature_key(&self) -> ScopeKey { ScopeKey::new("User", 1) }
/// # }
/// #[flag]
/// pub fn new_api(_user: &User) -> bool { true }
///
/// async fn check() -> laravel::Result<bool> {
///     feature::active(new_api).await
/// }
/// ```
///
/// # Errors
///
/// Returns an error if the store or the feature's function fails, or if an [`AnyFlag`] doesn't
/// fit.
///
/// # Panics
///
/// Panics if called outside an application context.
pub async fn active<F>(feature: F) -> Result<bool>
where
    F: __Global + __For<<F as __Global>::Scope>,
{
    F::Scope::SCOPE.features().active(feature).await
}

/// The application-wide feature's value, which is `bool`, or `Option<T>` for a rich value.
///
/// For an [`AnyFlag`], the value is JSON, and `false` when the feature is inactive.
///
/// # Errors
///
/// Returns the same errors as [`active`].
///
/// # Panics
///
/// Panics if called outside an application context.
pub async fn value<F>(feature: F) -> Result<F::Value>
where
    F: __Global + __For<<F as __Global>::Scope>,
{
    F::Scope::SCOPE.features().value(feature).await
}

/// Store `true` for the application-wide feature.
///
/// # Errors
///
/// Returns an error if the store fails, or if an [`AnyFlag`] doesn't fit.
///
/// # Panics
///
/// Panics if called outside an application context.
pub async fn activate<F>(feature: F) -> Result<()>
where
    F: __Global + __For<<F as __Global>::Scope> + __Activate,
{
    F::Scope::SCOPE.features().activate(feature).await
}

/// Store `Some(value)` for the application-wide feature.
///
/// ```no_run,standalone_crate
/// # use laravel::feature::{self, flag};
/// # #[flag(name = "purchase-button")] fn purchase_button() -> Option<String> { None }
/// # async fn example() -> laravel::Result<()> {
/// feature::activate_with(purchase_button, "tart-orange".to_owned()).await?;
/// # Ok(()) }
/// ```
///
/// # Errors
///
/// Returns an error if the value doesn't serialize, if the store fails, or if an [`AnyFlag`]
/// doesn't fit.
///
/// # Panics
///
/// Panics if called outside an application context.
pub async fn activate_with<F, T>(feature: F, value: T) -> Result<()>
where
    F: __Global + __For<<F as __Global>::Scope> + __ActivateWith<T>,
{
    F::Scope::SCOPE.features().activate_with(feature, value).await
}

/// Store the inactive value, `false` or `None`, for the application-wide feature.
///
/// # Errors
///
/// Returns an error if the store fails, or if an [`AnyFlag`] doesn't fit.
///
/// # Panics
///
/// Panics if called outside an application context.
pub async fn deactivate<F>(feature: F) -> Result<()>
where
    F: __Global + __For<<F as __Global>::Scope>,
{
    F::Scope::SCOPE.features().deactivate(feature).await
}

/// Delete the application-wide feature's stored value, so the next check resolves it again.
///
/// # Errors
///
/// Returns an error if the store fails, or if an [`AnyFlag`] doesn't fit.
///
/// # Panics
///
/// Panics if called outside an application context.
pub async fn forget<F>(feature: F) -> Result<()>
where
    F: __Global + __For<<F as __Global>::Scope>,
{
    F::Scope::SCOPE.features().forget(feature).await
}

/// The value of every application-wide feature as JSON, keyed by stored name.
///
/// Inactive values are `false`. To list a scope's features, use that scope's [`Features::all`].
///
/// # Errors
///
/// Returns the same errors as [`active`], for any of the features.
///
/// # Panics
///
/// Panics if called outside an application context.
pub async fn all() -> Result<serde_json::Map<String, serde_json::Value>> {
    Global.features().all().await
}

/// Features of the scope type `S` for a visitor who isn't logged in.
///
/// A feature that takes `Option<&User>` runs for guests with `None`, and every guest shares its
/// value. A feature that takes `&User` is inactive for guests, and changing it for a guest returns
/// an error.
///
/// ```no_run,standalone_crate
/// # use laravel::feature::{self, flag, HasFeatures, ScopeKey};
/// # pub struct User;
/// # impl HasFeatures for User {
/// #     fn feature_key(&self) -> ScopeKey { ScopeKey::new("User", 1) }
/// # }
/// # #[flag] fn holiday_banner(user: Option<&User>) -> bool { user.is_none() }
/// # async fn example(user: Option<User>) -> laravel::Result<()> {
/// let features = match &user {
///     Some(user) => user.features(),
///     None => feature::guest::<User>(),
/// };
///
/// let banner = features.active(holiday_banner).await?;
/// # Ok(()) }
/// ```
#[must_use]
pub fn guest<S: HasFeatures>() -> Features<'static, S> {
    Features { scope: None }
}

/// Read the feature's values for many scopes with one store query, and resolve the missing ones.
///
/// Later checks for those scopes in the same context don't query the store. Scopes that this
/// context already checked keep their values.
///
/// ```no_run,standalone_crate
/// # use laravel::feature::{self, flag, HasFeatures, ScopeKey};
/// # pub struct Team;
/// # impl HasFeatures for Team {
/// #     fn feature_key(&self) -> ScopeKey { ScopeKey::new("Team", 1) }
/// # }
/// # #[flag] fn billing_v2(_team: &Team) -> bool { true }
/// # async fn example(teams: Vec<Team>) -> laravel::Result<()> {
/// feature::load(billing_v2, &teams).await?;
///
/// for team in &teams {
///     let billing = team.features().active(billing_v2).await?;
///     // ...
/// }
/// # Ok(()) }
/// ```
///
/// # Errors
///
/// Returns an error if the store or the feature's function fails.
///
/// # Panics
///
/// Panics if called outside an application context.
pub async fn load<'s, F: Feature>(feature: F, scopes: impl IntoIterator<Item = &'s F::Scope>) -> Result<()> {
    let _ = feature;

    check::load::<F>(scopes).await
}

/// Change a feature's stored values for every scope at once, as in
/// `feature::everyone().forget(new_api)`.
///
/// [`Everyone`] lists the changes you may make.
pub fn everyone() -> Everyone {
    Everyone(())
}

/// Make every check of the feature return this value, for every scope, for the rest of the
/// application's life.
///
/// The fake doesn't read or write the store. Use it in tests, where each test gets an application
/// of its own.
///
/// ```no_run,standalone_crate
/// # use laravel::feature::{self, flag};
/// # #[flag] fn new_api() -> bool { false }
/// # async fn example() {
/// feature::fake(new_api, true);
/// # }
/// ```
///
/// # Panics
///
/// Panics if called outside an application context, or if the value doesn't serialize.
#[track_caller]
#[expect(
    clippy::needless_pass_by_value,
    reason = "callers pin a value, as in `fake(new_api, true)`"
)]
pub fn fake<F: Feature>(feature: F, value: F::Value) {
    let _ = feature;
    let json = sealed::Sealed::to_json(&value)
        .unwrap_or_else(|error| panic!("the fake value of the `{}` feature doesn't serialize: {error}", F::NAME));

    Context::expect("laravel::feature::fake()")
        .part::<Fakes>()
        .insert(F::NAME, check::Fake::Value(json));
}

/// Make every check of the feature return what the closure returns, for the rest of the
/// application's life.
///
/// Use it when a test gives scopes different values. The closure takes what the feature's
/// function takes, such as `&User`, and returns the feature's value:
///
/// ```no_run,standalone_crate
/// # use laravel::feature::{self, flag};
/// # pub struct User { id: i64 }
/// # impl laravel::feature::HasFeatures for User {
/// #     fn feature_key(&self) -> laravel::feature::ScopeKey { laravel::feature::ScopeKey::new("User", self.id) }
/// # }
/// # #[flag] fn new_api(_user: &User) -> bool { false }
/// # async fn example() {
/// feature::fake_using(new_api, |user| user.id == 1);
/// # }
/// ```
///
/// The closure runs on every check, as the feature's `before` hook does, and the store keeps
/// nothing. As with the feature's function, the closure doesn't run for a guest when the feature
/// takes `&User`, so the feature is inactive for guests.
///
/// # Panics
///
/// Panics if called outside an application context.
#[track_caller]
pub fn fake_using<F: Feature>(feature: F, using: impl for<'a> Fn(F::__Input<'a>) -> F::Value + Send + Sync + 'static) {
    let _ = feature;
    let using: check::Using<F> = Box::new(using);

    Context::expect("laravel::feature::fake_using()")
        .part::<Fakes>()
        .insert(F::NAME, check::Fake::Using(std::sync::Arc::new(using)));
}

/// The features of one scope, from [`HasFeatures::features`], or of a guest, from [`guest`].
///
/// Each method takes a feature of the scope's type, which the compiler checks, or an [`AnyFlag`],
/// whose scope type the method checks when it runs.
#[derive(Debug, Clone, Copy)]
pub struct Features<'a, S> {
    scope: Option<&'a S>,
}

impl<S: HasFeatures> Features<'_, S> {
    /// Whether the feature is active for this scope, meaning its value is `true`, or `Some` for a
    /// rich value.
    ///
    /// # Errors
    ///
    /// Returns an error if the store or the feature's function fails, or if an [`AnyFlag`] doesn't
    /// fit.
    ///
    /// # Panics
    ///
    /// Panics if called outside an application context.
    pub async fn active<F: __For<S>>(&self, feature: F) -> Result<bool> {
        Ok(F::__is_active(&self.value(feature).await?))
    }

    /// The feature's value for this scope, which is `bool`, or `Option<T>` for a rich value.
    ///
    /// For an [`AnyFlag`], the value is JSON, and `false` when the feature is inactive.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`active`](Self::active).
    ///
    /// # Panics
    ///
    /// Panics if called outside an application context.
    pub async fn value<F: __For<S>>(&self, feature: F) -> Result<F::Value> {
        feature.__value(self.scope).await
    }

    /// Store `true` for this scope.
    ///
    /// # Errors
    ///
    /// Returns an error if the store fails, if the scope is a guest and the feature doesn't run
    /// for guests, or if an [`AnyFlag`] doesn't fit.
    ///
    /// # Panics
    ///
    /// Panics if called outside an application context.
    pub async fn activate<F: __For<S> + __Activate>(&self, feature: F) -> Result<()> {
        let value = feature.__active()?;
        feature.__write(self.scope, Some(value)).await
    }

    /// Store `Some(value)` for this scope.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`activate`](Self::activate), or an error if the value doesn't
    /// serialize.
    ///
    /// # Panics
    ///
    /// Panics if called outside an application context.
    pub async fn activate_with<F, T>(&self, feature: F, value: T) -> Result<()>
    where
        F: __For<S> + __ActivateWith<T>,
    {
        let value = feature.__with(value)?;
        feature.__write(self.scope, Some(value)).await
    }

    /// Store the inactive value, `false` or `None`, for this scope.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`activate`](Self::activate).
    ///
    /// # Panics
    ///
    /// Panics if called outside an application context.
    pub async fn deactivate<F: __For<S>>(&self, feature: F) -> Result<()> {
        feature.__write(self.scope, Some(F::__inactive())).await
    }

    /// Delete this scope's stored value, so the next check resolves it again.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`activate`](Self::activate).
    ///
    /// # Panics
    ///
    /// Panics if called outside an application context.
    pub async fn forget<F: __For<S>>(&self, feature: F) -> Result<()> {
        feature.__write(self.scope, None).await
    }

    /// The value of every feature of this scope's type as JSON, keyed by stored name.
    ///
    /// Inactive values are `false`, and one store query reads all the stored values. You may share
    /// the map with pages, such as through Inertia's shared props. To share a user's features with
    /// templates, use [`ShareFeatures`].
    ///
    /// ```no_run
    /// # #[derive(Clone, laravel::auth::Authenticatable)]
    /// # pub struct User { id: i64, password: Option<laravel::hash::PasswordHash>, remember_token: Option<laravel::auth::RememberToken> }
    /// use laravel::feature::HasFeatures;
    ///
    /// # async fn example(user: User) -> laravel::Result<()> {
    /// let features = user.features().all().await?;
    ///
    /// let new_api = features["new_api"] == true;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`active`](Self::active), for any of the features.
    ///
    /// # Panics
    ///
    /// Panics if called outside an application context.
    pub async fn all(&self) -> Result<serde_json::Map<String, serde_json::Value>> {
        let externals = check::externals(&[check::key_of(self.scope)]).await?;

        check::values(registered(self.scope), externals).await
    }

    /// Find the flag with this stored name.
    ///
    /// The flag is one the application defines, as [`find`] returns it, or an external flag that
    /// the [store](FeatureStore::defined_for) defines for this scope, such as a feature flag
    /// service's flag. Returns `None` if neither defines it.
    ///
    /// ```no_run
    /// # #[derive(Clone, laravel::auth::Authenticatable)]
    /// # pub struct User { id: i64, password: Option<laravel::hash::PasswordHash>, remember_token: Option<laravel::auth::RememberToken> }
    /// use laravel::feature::HasFeatures;
    ///
    /// # async fn example(user: User) -> laravel::Result<()> {
    /// if let Some(flag) = user.features().find("new-onboarding").await? {
    ///     let active = user.features().active(flag).await?;
    /// }
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Returns an error if the store fails.
    ///
    /// # Panics
    ///
    /// Panics if called outside an application context.
    pub async fn find(&self, name: &str) -> Result<Option<AnyFlag>> {
        if let Some(flag) = find(name) {
            return Ok(Some(flag));
        }

        let store = crate::resolve::<Store>().await?;
        let defined = store.defined_for(&check::key_of(self.scope)).await?;

        Ok(defined
            .into_iter()
            .find(|defined| defined == name)
            .map(AnyFlag::external))
    }
}

/// Changes to a feature's stored values for every scope, from [`everyone`].
///
/// Scopes without a stored value still resolve the feature on their next check, so also change the
/// feature's function when a rollout is final.
#[derive(Debug)]
pub struct Everyone(());

impl Everyone {
    /// Store `true` over every stored value.
    ///
    /// # Errors
    ///
    /// Returns an error if the store fails, or if an [`AnyFlag`] doesn't fit.
    ///
    /// # Panics
    ///
    /// Panics if called outside an application context.
    pub async fn activate<F: __Activate>(&self, feature: F) -> Result<()> {
        let value = feature.__active()?;
        feature.__write_everyone(Some(value)).await
    }

    /// Store `Some(value)` over every stored value.
    ///
    /// # Errors
    ///
    /// Returns an error if the value doesn't serialize, if the store fails, or if an [`AnyFlag`]
    /// doesn't fit.
    ///
    /// # Panics
    ///
    /// Panics if called outside an application context.
    pub async fn activate_with<F: __ActivateWith<T>, T>(&self, feature: F, value: T) -> Result<()> {
        let value = feature.__with(value)?;
        feature.__write_everyone(Some(value)).await
    }

    /// Store the inactive value, `false` or `None`, over every stored value.
    ///
    /// # Errors
    ///
    /// Returns an error if the store fails, or if an [`AnyFlag`] doesn't fit.
    ///
    /// # Panics
    ///
    /// Panics if called outside an application context.
    pub async fn deactivate<F: __Flag>(&self, feature: F) -> Result<()> {
        feature.__write_everyone(Some(F::__inactive())).await
    }

    /// Delete every stored value of the feature, so every scope resolves it again.
    ///
    /// # Errors
    ///
    /// Returns an error if the store fails, or if an [`AnyFlag`] doesn't fit.
    ///
    /// # Panics
    ///
    /// Panics if called outside an application context.
    pub async fn forget<F: __Flag>(&self, feature: F) -> Result<()> {
        feature.__write_everyone(None).await
    }
}

/// A scope whose type a [`__Registration`] knows, or `None` for a guest.
type Erased<'a> = Option<&'a (dyn Any + Send + Sync)>;

/// One `#[flag]`, for [`AnyFlag`], [`Features::all`], [`ShareFeatures`], and
/// `feature:purge --except-defined`.
#[doc(hidden)]
#[derive(Debug)]
pub struct __Registration {
    pub(crate) name: &'static str,
    pub(crate) type_name: fn() -> &'static str,
    pub(crate) scope: fn() -> TypeId,
    pub(crate) scope_name: fn() -> &'static str,
    pub(crate) rich: bool,
    pub(crate) lookup: fn(&Context, Erased<'_>) -> Result<check::Lookup<serde_json::Value>>,
    pub(crate) settle: Settle,
    pub(crate) write: for<'a> fn(Erased<'a>, Option<serde_json::Value>) -> BoxFuture<'a, Result<()>>,
    pub(crate) write_everyone: fn(Option<serde_json::Value>) -> BoxFuture<'static, Result<()>>,
}

/// [`check::settle`] for one feature, with its value as JSON.
type Settle = for<'a> fn(
    &'a Context,
    &'a Store,
    Erased<'a>,
    ScopeKey,
    Option<String>,
) -> BoxFuture<'a, Result<serde_json::Value>>;

impl __Registration {
    #[must_use]
    pub const fn new<F: Feature>() -> Self {
        Self {
            name: F::NAME,
            type_name: std::any::type_name::<F>,
            scope: TypeId::of::<F::Scope>,
            scope_name: std::any::type_name::<F::Scope>,
            rich: <F::Value as sealed::Sealed>::RICH,
            lookup: lookup_json::<F>,
            settle: settle_json::<F>,
            write: write_json::<F>,
            write_everyone: write_everyone_json::<F>,
        }
    }
}

inventory::collect!(__Registration);

/// Every registered feature's stored name and Rust type name, for checking duplicates at boot.
pub fn registered_names() -> impl Iterator<Item = (&'static str, &'static str)> {
    inventory::iter::<__Registration>
        .into_iter()
        .map(|feature| (feature.name, (feature.type_name)()))
}

fn lookup_json<F: Feature>(context: &Context, scope: Erased<'_>) -> Result<check::Lookup<serde_json::Value>> {
    Ok(match check::lookup::<F>(context, downcast::<F>(scope)) {
        check::Lookup::Decided(value) => check::Lookup::Decided(sealed::Sealed::to_json(&value)?),
        check::Lookup::Missing(key) => check::Lookup::Missing(key),
    })
}

fn settle_json<'a, F: Feature>(
    context: &'a Context,
    store: &'a Store,
    scope: Erased<'a>,
    key: ScopeKey,
    stored: Option<String>,
) -> BoxFuture<'a, Result<serde_json::Value>> {
    Box::pin(async move {
        let value = check::settle::<F>(context, store, downcast::<F>(scope), key, stored).await?;

        sealed::Sealed::to_json(&value)
    })
}

fn write_json<F: Feature>(scope: Erased<'_>, value: Option<serde_json::Value>) -> BoxFuture<'_, Result<()>> {
    Box::pin(async move { check::write::<F>(downcast::<F>(scope), decode::<F>(value)?).await })
}

fn write_everyone_json<F: Feature>(value: Option<serde_json::Value>) -> BoxFuture<'static, Result<()>> {
    Box::pin(async move { check::write_everyone::<F>(decode::<F>(value)?).await })
}

/// The flag's value from an [`AnyFlag`]'s JSON, or a `422` naming the flag when it doesn't fit.
fn decode<F: Feature>(value: Option<serde_json::Value>) -> Result<Option<F::Value>> {
    value
        .map(sealed::Sealed::decode)
        .transpose()
        .map_err(|error| crate::abort_with(422, format!("The value doesn't fit the `{}` flag: {error}", F::NAME)))
}

fn erase<S: HasFeatures>(scope: Option<&S>) -> Erased<'_> {
    scope.map(|scope| scope as &(dyn Any + Send + Sync))
}

fn downcast<F: Feature>(scope: Erased<'_>) -> Option<&F::Scope> {
    scope.and_then(|scope| scope.downcast_ref::<F::Scope>())
}

/// Every registered feature of the scope type `S`, paired with the scope to check it for.
fn registered<S: HasFeatures>(scope: Option<&S>) -> impl Iterator<Item = (&'static __Registration, Erased<'_>)> {
    let scope = erase(scope);

    inventory::iter::<__Registration>
        .into_iter()
        .filter(|feature| (feature.scope)() == TypeId::of::<S>())
        .map(move |feature| (feature, scope))
}
