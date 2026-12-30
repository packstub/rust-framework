use std::any::TypeId;
use std::fmt;
use std::sync::Arc;

use serde_json::Value as Json;

use super::{__Activate, __ActivateWith, __Flag, __For, __Global, __Registration, HasFeatures, Input, check, erase};
use crate::error::Result;

/// A flag found by its stored name while the application runs.
///
/// Use it for admin pages and APIs that receive a flag's name. Every method that takes a `#[flag]`
/// also takes an `AnyFlag`:
///
/// ```no_run
/// # #[derive(Clone, laravel::auth::Authenticatable)]
/// # pub struct User { id: i64, password: Option<laravel::hash::PasswordHash>, remember_token: Option<laravel::auth::RememberToken> }
/// use laravel::OrAbort;
/// use laravel::feature::{self, HasFeatures};
///
/// # async fn example(user: User, name: &str, value: Option<serde_json::Value>) -> laravel::Result<()> {
/// let flag = feature::find(name).or_abort(404)?;
///
/// match value {
///     Some(value) => user.features().activate_with(flag, value).await?,
///     None => user.features().deactivate(flag).await?,
/// }
/// # Ok(()) }
/// ```
///
/// With an `AnyFlag`, `value` returns the flag's JSON, which is `false` when the flag is inactive,
/// and `activate_with` takes JSON that must fit the flag's value type. The compiler checks these
/// rules for a `#[flag]`. For an `AnyFlag`, the method checks them when it runs and returns an
/// error if one fails:
///
/// - JSON that doesn't fit the value type returns a `422` error that names the flag, and the store
///   keeps nothing.
/// - A flag of another scope type, such as a team flag on `user.features()`, returns a `500` error.
/// - `activate` on a rich flag returns a `500` error. `activate_with` on a `bool` flag takes `true`,
///   and any other value returns a `422` error.
///
/// An external flag, which a [store](super::FeatureStore::defined_for) defines and
/// [`Features::find`](super::Features::find) returns, has no function or value type. Its value is
/// whatever JSON the store holds, or `false` when the store holds none, and both `activate` and
/// `activate_with` store a value for it.
#[derive(Clone)]
pub struct AnyFlag(Kind);

#[derive(Clone)]
enum Kind {
    Defined(&'static __Registration),
    External(Arc<str>),
}

impl AnyFlag {
    /// The stored name, such as `purchase-button`.
    #[must_use]
    pub fn name(&self) -> &str {
        match &self.0 {
            Kind::Defined(flag) => flag.name,
            Kind::External(name) => name,
        }
    }

    pub(super) fn external(name: String) -> Self {
        Self(Kind::External(Arc::from(name)))
    }

    /// Whether a store defines the flag, instead of a `#[flag]` in the application's code.
    #[must_use]
    pub const fn is_external(&self) -> bool {
        matches!(self.0, Kind::External(_))
    }

    /// Whether the flag has a rich value, `Option<T>`, which `activate_with` stores.
    ///
    /// A flag that isn't rich is a `bool`, which `activate` stores, or `activate_with` with `true`.
    /// An external flag isn't rich, and takes either method.
    #[must_use]
    pub const fn is_rich(&self) -> bool {
        match &self.0 {
            Kind::Defined(flag) => flag.rich,
            Kind::External(_) => false,
        }
    }

    /// Whether the flag is checked for the scope type `S`, such as `User`.
    ///
    /// Application-wide flags are for [`Global`](super::Global). An external flag is for every
    /// scope type, because its store found it for a scope.
    ///
    /// ```no_run
    /// # #[derive(Clone, laravel::auth::Authenticatable)]
    /// # pub struct User { id: i64, password: Option<laravel::hash::PasswordHash>, remember_token: Option<laravel::auth::RememberToken> }
    /// use laravel::feature;
    ///
    /// let user_flags: Vec<String> = feature::defined()
    ///     .filter(|flag| flag.is_for::<User>())
    ///     .map(|flag| flag.name().to_owned())
    ///     .collect();
    /// ```
    #[must_use]
    pub fn is_for<S: HasFeatures>(&self) -> bool {
        match &self.0 {
            Kind::Defined(flag) => (flag.scope)() == TypeId::of::<S>(),
            Kind::External(_) => true,
        }
    }

    fn expect_scope<S: HasFeatures>(flag: &'static __Registration) -> Result<()> {
        if (flag.scope)() == TypeId::of::<S>() {
            return Ok(());
        }

        Err(crate::error::fail(format!(
            "the `{}` flag is checked for `{}`, not `{}`",
            flag.name,
            (flag.scope_name)(),
            std::any::type_name::<S>()
        )))
    }
}

impl fmt::Debug for AnyFlag {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("AnyFlag").field(&self.name()).finish()
    }
}

/// Find the flag with this stored name, or return `None` if the application doesn't define one.
///
/// ```no_run
/// use laravel::feature;
///
/// # async fn example() -> laravel::Result<()> {
/// if let Some(flag) = feature::find("maintenance_banner") {
///     feature::deactivate(flag).await?;
/// }
/// # Ok(()) }
/// ```
#[must_use]
pub fn find(name: &str) -> Option<AnyFlag> {
    inventory::iter::<__Registration>
        .into_iter()
        .find(|flag| flag.name == name)
        .map(|flag| AnyFlag(Kind::Defined(flag)))
}

/// The defined name that differs from `name` only by `-` and `_`, such as `holiday_banner` for
/// `holiday-banner`, for errors about an unknown name.
pub fn similar(name: &str) -> Option<&'static str> {
    let unify = |name: &str| name.replace('-', "_");
    let wanted = unify(name);

    inventory::iter::<__Registration>
        .into_iter()
        .map(|flag| flag.name)
        .filter(|defined| *defined != name && unify(defined) == wanted)
        .min()
}

/// Every flag the application defines, sorted by stored name.
pub fn defined() -> impl Iterator<Item = AnyFlag> {
    let mut flags: Vec<&'static __Registration> = inventory::iter::<__Registration>.into_iter().collect();
    flags.sort_unstable_by_key(|flag| flag.name);

    flags.into_iter().map(|flag| AnyFlag(Kind::Defined(flag)))
}

impl __Flag for AnyFlag {
    type Value = Json;

    fn __is_active(value: &Json) -> bool {
        <&Self as __Flag>::__is_active(value)
    }

    fn __inactive() -> Json {
        <&Self as __Flag>::__inactive()
    }

    async fn __write_everyone(self, value: Option<Json>) -> Result<()> {
        (&self).__write_everyone(value).await
    }
}

impl __Flag for &AnyFlag {
    type Value = Json;

    fn __is_active(value: &Json) -> bool {
        *value != Json::Bool(false)
    }

    fn __inactive() -> Json {
        Json::Bool(false)
    }

    async fn __write_everyone(self, value: Option<Json>) -> Result<()> {
        match &self.0 {
            Kind::Defined(flag) => (flag.write_everyone)(value).await,
            Kind::External(name) => check::write_everyone_json(name, value).await,
        }
    }
}

impl<S: HasFeatures> __For<S> for AnyFlag {
    async fn __value(self, scope: Option<&S>) -> Result<Json> {
        (&self).__value(scope).await
    }

    async fn __write(self, scope: Option<&S>, value: Option<Json>) -> Result<()> {
        (&self).__write(scope, value).await
    }
}

impl<S: HasFeatures> __For<S> for &AnyFlag {
    async fn __value(self, scope: Option<&S>) -> Result<Json> {
        let (features, externals) = match &self.0 {
            Kind::Defined(flag) => {
                AnyFlag::expect_scope::<S>(flag)?;
                (vec![(*flag, erase(scope))], Vec::new())
            }
            Kind::External(name) => (Vec::new(), vec![(name.to_string(), check::key_of(scope))]),
        };

        let mut values = check::values(features, externals).await?;
        Ok(values
            .remove(self.name())
            .expect("`values` returns a value for every flag"))
    }

    async fn __write(self, scope: Option<&S>, value: Option<Json>) -> Result<()> {
        match &self.0 {
            Kind::Defined(flag) => {
                AnyFlag::expect_scope::<S>(flag)?;
                (flag.write)(erase(scope), value).await
            }
            Kind::External(name) => check::write_json(name, check::key_of(scope), value).await,
        }
    }
}

impl __Activate for AnyFlag {
    fn __active(&self) -> Result<Json> {
        if self.is_rich() {
            return Err(crate::error::fail(format!(
                "the `{}` flag has a rich value, so it activates with `activate_with`",
                self.name()
            )));
        }

        Ok(Json::Bool(true))
    }
}

impl __Activate for &AnyFlag {
    fn __active(&self) -> Result<Json> {
        (*self).__active()
    }
}

impl<I: Into<Input<Json>>> __ActivateWith<I> for AnyFlag {
    fn __with(&self, value: I) -> Result<Json> {
        let value = value.into().0;

        if value == Json::Bool(false) {
            return Err(crate::abort_with(
                422,
                format!(
                    "The `{}` flag's value can't be `false`. Deactivate it instead.",
                    self.name()
                ),
            ));
        }

        Ok(value)
    }
}

impl<I: Into<Input<Json>>> __ActivateWith<I> for &AnyFlag {
    fn __with(&self, value: I) -> Result<Json> {
        (*self).__with(value)
    }
}

impl __Global for AnyFlag {
    type Scope = super::Global;
}

impl __Global for &AnyFlag {
    type Scope = super::Global;
}
