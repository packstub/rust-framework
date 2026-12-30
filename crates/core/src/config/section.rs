use std::any::{TypeId, type_name};
use std::fmt;
use std::ops::Deref;
use std::str::FromStr;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use axum_core::extract::FromRequestParts;
use http::request::Parts;

use crate::error::Error;

use super::{Config, Env};
use crate::type_map::TypeMap;

pub(super) type Sections = TypeMap;

static DEFAULT_CONFIG: LazyLock<Arc<Config>> = LazyLock::new(Arc::default);

/// Returns the configuration of the application handling a request, or a default
/// configuration when neither the request's extensions nor the active context hold one.
pub fn config_of(extensions: &http::Extensions) -> Arc<Config> {
    crate::context::from_request_or_context(extensions, |context| {
        Arc::clone(crate::context::Internals::config(context))
    })
    .unwrap_or_else(|| Arc::clone(&DEFAULT_CONFIG))
}

/// A config section, taken as a handler argument.
///
/// `T` may be one of the application's own sections or one of the framework's, such as
/// [`App`](super::app::App). `Section<T>` dereferences to `T`. Service factories, `#[inject]`
/// fields, jobs, listeners, and scheduled callbacks may take a `Section<T>` too.
///
/// ```
/// use laravel::config::Section;
///
/// pub struct Services {
///     pub stripe_key: String,
/// }
///
/// async fn checkout(services: Section<Services>) -> String {
///     format!("Charging with {}", services.stripe_key)
/// }
/// ```
///
/// If the section isn't [set](super::Config::set), the request fails with a `500` server error.
pub struct Section<T>(Arc<T>);

impl<T> Deref for Section<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.0
    }
}

impl<T> Clone for Section<T> {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

impl<T: fmt::Debug> fmt::Debug for Section<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl<S, T> FromRequestParts<S> for Section<T>
where
    S: Send + Sync,
    T: Send + Sync + 'static,
{
    type Rejection = Error;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        Self::of(&config_of(&parts.extensions))
    }
}

impl<T: Send + Sync + 'static> Section<T> {
    pub(crate) fn of(config: &Config) -> Result<Self, Error> {
        config
            .sections
            .shared()
            .or_else(|| config.shared_builtin())
            .map(Section)
            .ok_or_else(|| crate::error::fail(missing::<T>()))
    }
}

impl<T: Send + Sync + 'static> crate::container::__Dependency for Section<T> {
    async fn resolve(container: &crate::container::Container) -> Result<Self, Error> {
        Self::of(container.config())
    }
}

pub(super) fn missing<T>() -> String {
    format!(
        "the config section `{}` isn't set: derive `laravel::config::Section` for it, or set it with \
         `config.set(..)` in `with_config`",
        type_name::<T>()
    )
}

/// A section that [`#[derive(Section)]`](super::Section) registers for discovery.
#[doc(hidden)]
#[derive(Debug)]
pub struct __Registration {
    pub crate_name: &'static str,
    pub name: fn() -> &'static str,
    pub configure: fn(&mut Config, &Env),
}
inventory::collect!(__Registration);

/// A framework section that a [`#[config::section]`](macro@super::section) function may return,
/// and the field of [`Config`] that the section replaces.
#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "`{Self}` isn't one of the framework's config sections",
    note = "derive `laravel::config::Section` for a section of the application's own"
)]
pub trait __Builtin {
    fn __assign(self, config: &mut Config);
}

/// Sets a derived section from the environment, and keeps the problems recorded while reading it
/// with the section, so replacing the section with [`Config::set`] drops them.
#[doc(hidden)]
pub fn __configure<T: Send + Sync + 'static>(config: &mut Config, env: &Env, from_env: fn(&Env) -> T) {
    let (section, problems) = env.read_apart(from_env);
    config.set(section);
    config.section_problems.insert(TypeId::of::<T>(), problems);
}

pub(super) fn discover(config: &mut Config, env: &Env, crate_name: &str) {
    let mut sections: Vec<_> = inventory::iter::<__Registration>
        .into_iter()
        .filter(|section| section.crate_name == crate_name)
        .collect();
    sections.sort_unstable_by_key(|section| (section.name)());

    for section in sections {
        (section.configure)(config, env);
    }
}

/// A whole number of seconds, the format that a `#[env(.., seconds)]` field reads.
#[doc(hidden)]
#[derive(Debug)]
pub struct __Seconds(pub Duration);

impl FromStr for __Seconds {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        whole(value, "seconds", 1).map(Self)
    }
}

/// A whole number of minutes, the format that a `#[env(.., minutes)]` field reads.
#[doc(hidden)]
#[derive(Debug)]
pub struct __Minutes(pub Duration);

impl FromStr for __Minutes {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        whole(value, "minutes", 60).map(Self)
    }
}

/// A whole number of `unit`s, each `seconds` long.
fn whole(value: &str, unit: &str, seconds: u64) -> Result<Duration, String> {
    let count: u64 = value
        .parse()
        .map_err(|_| format!("it isn't a whole number of {unit}"))?;

    count
        .checked_mul(seconds)
        .map(Duration::from_secs)
        .ok_or_else(|| format!("it's too many {unit}"))
}

/// Splits a list held in one variable, as a `#[env(.., separator = ",")]` field reads it. Each
/// item is trimmed, and empty items are left out.
#[doc(hidden)]
#[must_use]
pub fn __split(list: &str, separator: &str) -> Vec<String> {
    list.split(separator)
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(str::to_owned)
        .collect()
}
