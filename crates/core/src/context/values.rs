use std::sync::{Arc, PoisonError};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::Context;
use crate::context::Internals;

/// What a context carries into the jobs and workflows started in it.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Values {
    /// The values that log lines carry.
    pub logged: Map<String, Value>,
    pub hidden: Map<String, Value>,
    /// The language [`lang::set_locale`](crate::lang::set_locale) chose, if it chose one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub locale: Option<String>,
}

/// Adds a value to the current context, such as the user or tenant that a request is for.
///
/// Every log line written in the context from then on carries the value, including the report of
/// an error that fails the request. Adding a key again replaces its value.
///
/// ```no_run
/// use laravel::http::{Middleware, Next, Request, Response};
///
/// # fn tenant_of(request: &Request) -> &'static str { "acme" }
/// struct IdentifyTenant;
///
/// impl Middleware for IdentifyTenant {
///     async fn handle(&self, request: Request, next: Next) -> laravel::Result<Response> {
///         laravel::context::add("tenant", tenant_of(&request));
///
///         Ok(next.run(request).await)
///     }
/// }
/// ```
///
/// If the value can't be serialized as JSON, `add` logs an error and leaves
/// the context unchanged.
///
/// # Panics
///
/// Panics outside the application.
#[track_caller]
pub fn add(key: &str, value: impl Serialize) {
    Context::expect("laravel::context::add()").add_value(key, value, false);
}

/// Adds a value to the current context that log lines don't carry, such as a token that only
/// your own code reads.
///
/// Read the value with [`get_hidden`].
///
/// If the value can't be serialized as JSON, `add_hidden` logs an error and
/// leaves the context unchanged.
///
/// # Panics
///
/// Panics outside the application.
#[track_caller]
pub fn add_hidden(key: &str, value: impl Serialize) {
    Context::expect("laravel::context::add_hidden()").add_value(key, value, true);
}

/// Returns the value added to the current context with [`add`], or `None` if
/// the key has no value or the value doesn't deserialize as a `T`.
///
/// ```no_run
/// # fn example() {
/// let tenant: Option<String> = laravel::context::get("tenant");
/// # }
/// ```
///
/// # Panics
///
/// Panics outside the application.
#[track_caller]
#[must_use]
pub fn get<T: DeserializeOwned>(key: &str) -> Option<T> {
    Context::expect("laravel::context::get()").value(key, false)
}

/// Returns the value added to the current context with [`add_hidden`], or
/// `None` if the key has no hidden value or the value doesn't deserialize as
/// a `T`.
///
/// # Panics
///
/// Panics outside the application.
#[track_caller]
#[must_use]
pub fn get_hidden<T: DeserializeOwned>(key: &str) -> Option<T> {
    Context::expect("laravel::context::get_hidden()").value(key, true)
}

/// Returns whether the current context has a value for `key`, added with
/// [`add`]. Hidden values don't count.
///
/// # Panics
///
/// Panics outside the application.
#[track_caller]
#[must_use]
pub fn has(key: &str) -> bool {
    Context::expect("laravel::context::has()")
        .values()
        .logged
        .contains_key(key)
}

/// Removes the value added with [`add`] for `key`, so later log lines don't
/// carry it.
///
/// # Panics
///
/// Panics outside the application.
#[track_caller]
pub fn forget(key: &str) {
    Context::expect("laravel::context::forget()").change_values(|values| values.logged.remove(key));
}

/// Removes the value added with [`add_hidden`] for `key`.
///
/// # Panics
///
/// Panics outside the application.
#[track_caller]
pub fn forget_hidden(key: &str) {
    Context::expect("laravel::context::forget_hidden()").change_values(|values| values.hidden.remove(key));
}

/// Returns every value added to the current context with [`add`], without
/// the hidden ones.
///
/// A `tracing` layer also receives events written outside the application, such as at startup,
/// so check for a context before calling `all`:
///
/// ```
/// use laravel::context::{self, Context};
///
/// let values = Context::current().map(|_| context::all()).unwrap_or_default();
/// ```
///
/// # Panics
///
/// Panics outside the application.
#[track_caller]
#[must_use]
pub fn all() -> Map<String, Value> {
    Context::expect("laravel::context::all()").values().logged.clone()
}

impl Context {
    fn add_value(&self, key: &str, value: impl Serialize, hidden: bool) {
        // Serialize before locking because serialization may log and read these values...
        let value = match serde_json::to_value(value) {
            Ok(value) => value,
            Err(error) => {
                crate::foundation::telemetry::logging(
                    &error,
                    || tracing::error!(key, %error, "the context value can't be serialized as JSON, so it wasn't added"),
                );
                return;
            }
        };

        self.change_values(|values| {
            let values = if hidden { &mut values.hidden } else { &mut values.logged };

            values.insert(key.to_owned(), value);
        });
    }

    fn value<T: DeserializeOwned>(&self, key: &str, hidden: bool) -> Option<T> {
        // Deserialize from a snapshot outside the lock so deserialization can reenter...
        let snapshot = self.values();
        let values = if hidden { &snapshot.hidden } else { &snapshot.logged };

        T::deserialize(values.get(key)?).ok()
    }

    pub(crate) fn change_values<R>(&self, change: impl FnOnce(&mut Values) -> R) -> R {
        let mut values = self.state.cold().values.lock().unwrap_or_else(PoisonError::into_inner);

        change(Arc::make_mut(&mut values))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::App;

    fn context() -> Context {
        Context::new(App::empty(), None)
    }

    #[test]
    fn values_are_added_read_and_forgotten() {
        context().sync_scope(|| {
            add("user_id", 42);
            add_hidden("token", "secret");

            assert_eq!(get::<u64>("user_id"), Some(42));
            assert_eq!(get::<String>("user_id"), None, "not a `String`");
            assert_eq!(get::<String>("token"), None, "hidden");
            assert_eq!(get_hidden::<String>("token").as_deref(), Some("secret"));
            assert!(has("user_id"));
            assert_eq!(
                all(),
                serde_json::json!({ "user_id": 42 }).as_object().cloned().unwrap()
            );

            forget("user_id");
            forget_hidden("token");
            assert!(!has("user_id"));
            assert_eq!(get_hidden::<String>("token"), None);
        });
    }

    #[test]
    fn a_value_can_add_values_while_its_serialized() {
        struct Tenant;

        impl Serialize for Tenant {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                add("serialized", true);
                serializer.serialize_str("acme")
            }
        }

        context().sync_scope(|| {
            add("tenant", Tenant);

            assert_eq!(get::<String>("tenant").as_deref(), Some("acme"));
            assert!(has("serialized"));
        });
    }
}
