//! The stores that keep feature values, as JSON text keyed by feature name and scope.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::fmt;
use std::future::Future;
use std::ops::Deref;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use futures_util::future::BoxFuture;

use super::ScopeKey;
use crate::config::features::Store as StoreKind;
use crate::container::{Bindings, Container};
#[cfg(feature = "database")]
use crate::db::{col, values};
use crate::error::Result;

/// Stored values, by feature name and scope.
pub type StoredValues = HashMap<(String, ScopeKey), String>;

/// A store that keeps feature values, for a driver registered through [`Drivers`].
///
/// Each value is a feature's JSON, as text, for one scope. The built-in `memory` and `database`
/// stores also implement this trait.
///
/// ```
/// use std::sync::Mutex;
///
/// use laravel::feature::{FeatureStore, ScopeKey, StoredValues};
///
/// #[derive(Default)]
/// pub struct LocalStore(Mutex<StoredValues>);
///
/// impl FeatureStore for LocalStore {
///     async fn get_many(&self, features: &[&str], scopes: &[ScopeKey]) -> laravel::Result<StoredValues> {
///         let rows = self.0.lock().unwrap();
///         let mut found = StoredValues::new();
///
///         for feature in features {
///             for scope in scopes {
///                 let key = ((*feature).to_owned(), scope.clone());
///                 if let Some(value) = rows.get(&key) {
///                     found.insert(key, value.clone());
///                 }
///             }
///         }
///
///         Ok(found)
///     }
///
///     async fn add(&self, feature: &str, scope: &ScopeKey, value: &str) -> laravel::Result<Option<String>> {
///         let mut rows = self.0.lock().unwrap();
///         let key = (feature.to_owned(), scope.clone());
///
///         if let Some(earlier) = rows.get(&key) {
///             return Ok(Some(earlier.clone()));
///         }
///
///         rows.insert(key, value.to_owned());
///
///         Ok(None)
///     }
///
///     async fn set(&self, feature: &str, scope: &ScopeKey, value: &str) -> laravel::Result<()> {
///         self.0.lock().unwrap().insert((feature.to_owned(), scope.clone()), value.to_owned());
///         Ok(())
///     }
///
///     async fn update_all(&self, feature: &str, value: &str) -> laravel::Result<()> {
///         for ((name, _), stored) in self.0.lock().unwrap().iter_mut() {
///             if name == feature {
///                 value.clone_into(stored);
///             }
///         }
///
///         Ok(())
///     }
///
///     async fn forget(&self, feature: &str, scope: &ScopeKey) -> laravel::Result<()> {
///         self.0.lock().unwrap().remove(&(feature.to_owned(), scope.clone()));
///         Ok(())
///     }
///
///     async fn purge(&self, features: &[&str]) -> laravel::Result<()> {
///         self.0.lock().unwrap().retain(|(name, _), _| !features.contains(&name.as_str()));
///         Ok(())
///     }
///
///     async fn stored_names(&self) -> laravel::Result<Vec<String>> {
///         Ok(self.0.lock().unwrap().keys().map(|(name, _)| name.clone()).collect())
///     }
/// }
/// ```
pub trait FeatureStore: Send + Sync + 'static {
    /// Return the stored values of these features for these scopes, in one read.
    ///
    /// Leave out the pairs without a value. A single check reads one feature for one scope.
    /// [`Features::all`] and [`ShareFeatures`] read every feature of a scope type, and
    /// [`load`](super::load) reads one feature for many scopes, so a request makes one read
    /// instead of one for each pair.
    ///
    /// [`Features::all`]: super::Features::all
    /// [`ShareFeatures`]: super::ShareFeatures
    ///
    /// # Errors
    ///
    /// Returns an error if the store can't be read. A missing value isn't an error.
    fn get_many(&self, features: &[&str], scopes: &[ScopeKey]) -> impl Future<Output = Result<StoredValues>> + Send;

    /// Store the value atomically unless the scope already has one.
    ///
    /// Return the value the scope had, or `None` if the store kept this value. When two requests
    /// check a feature for the same scope for the first time at once, both call `add`, and both
    /// use the value that the first one stored. Insert and read in one operation, such as an
    /// insert that ignores conflicts on a unique key, so a value stored between the two steps
    /// isn't lost.
    ///
    /// # Errors
    ///
    /// Returns an error if the store can't be written.
    fn add(&self, feature: &str, scope: &ScopeKey, value: &str) -> impl Future<Output = Result<Option<String>>> + Send;

    /// Store the value, replacing any value the scope had.
    ///
    /// # Errors
    ///
    /// Returns an error if the store can't be written.
    fn set(&self, feature: &str, scope: &ScopeKey, value: &str) -> impl Future<Output = Result<()>> + Send;

    /// Replace the value of every scope that has one. Leave scopes without a value as they are.
    ///
    /// # Errors
    ///
    /// Returns an error if the store can't be written.
    fn update_all(&self, feature: &str, value: &str) -> impl Future<Output = Result<()>> + Send;

    /// Delete the scope's value, if it has one.
    ///
    /// # Errors
    ///
    /// Returns an error if the store can't be written.
    fn forget(&self, feature: &str, scope: &ScopeKey) -> impl Future<Output = Result<()>> + Send;

    /// Delete every value of these features, for every scope. `features` is never empty.
    ///
    /// # Errors
    ///
    /// Returns an error if the store can't be written.
    fn purge(&self, features: &[&str]) -> impl Future<Output = Result<()>> + Send;

    /// Return the names of the features with a stored value, in any order. Names may repeat.
    ///
    /// # Errors
    ///
    /// Returns an error if the store can't be read.
    fn stored_names(&self) -> impl Future<Output = Result<Vec<String>>> + Send;

    /// Return the names of flags that this store defines for the scope and the application's code
    /// doesn't, such as the flags of a feature flag service.
    ///
    /// [`Features::find`] finds these flags, and [`Features::all`] and [`ShareFeatures`] list them.
    /// Their values come from [`get_many`](Self::get_many), and a missing value is inactive.
    /// Because the application never decides their values, Laravel never calls
    /// [`add`](Self::add) for them. By default, a store defines no external flags.
    ///
    /// [`Features::find`]: super::Features::find
    /// [`Features::all`]: super::Features::all
    /// [`ShareFeatures`]: super::ShareFeatures
    ///
    /// # Errors
    ///
    /// Returns an error if the store can't be read.
    fn defined_for(&self, scope: &ScopeKey) -> impl Future<Output = Result<Vec<String>>> + Send {
        let _ = scope;

        std::future::ready(Ok(Vec::new()))
    }
}

pub trait ErasedStore: Send + Sync {
    fn get_many<'a>(&'a self, features: &'a [&'a str], scopes: &'a [ScopeKey]) -> BoxFuture<'a, Result<StoredValues>>;
    fn add<'a>(
        &'a self,
        feature: &'a str,
        scope: &'a ScopeKey,
        value: &'a str,
    ) -> BoxFuture<'a, Result<Option<String>>>;
    fn set<'a>(&'a self, feature: &'a str, scope: &'a ScopeKey, value: &'a str) -> BoxFuture<'a, Result<()>>;
    fn update_all<'a>(&'a self, feature: &'a str, value: &'a str) -> BoxFuture<'a, Result<()>>;
    fn forget<'a>(&'a self, feature: &'a str, scope: &'a ScopeKey) -> BoxFuture<'a, Result<()>>;
    fn purge<'a>(&'a self, features: &'a [&'a str]) -> BoxFuture<'a, Result<()>>;
    fn stored_names(&self) -> BoxFuture<'_, Result<Vec<String>>>;
    fn defined_for<'a>(&'a self, scope: &'a ScopeKey) -> BoxFuture<'a, Result<Vec<String>>>;
}

impl<S: FeatureStore> ErasedStore for S {
    fn get_many<'a>(&'a self, features: &'a [&'a str], scopes: &'a [ScopeKey]) -> BoxFuture<'a, Result<StoredValues>> {
        Box::pin(FeatureStore::get_many(self, features, scopes))
    }

    fn add<'a>(
        &'a self,
        feature: &'a str,
        scope: &'a ScopeKey,
        value: &'a str,
    ) -> BoxFuture<'a, Result<Option<String>>> {
        Box::pin(FeatureStore::add(self, feature, scope, value))
    }

    fn set<'a>(&'a self, feature: &'a str, scope: &'a ScopeKey, value: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(FeatureStore::set(self, feature, scope, value))
    }

    fn update_all<'a>(&'a self, feature: &'a str, value: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(FeatureStore::update_all(self, feature, value))
    }

    fn forget<'a>(&'a self, feature: &'a str, scope: &'a ScopeKey) -> BoxFuture<'a, Result<()>> {
        Box::pin(FeatureStore::forget(self, feature, scope))
    }

    fn purge<'a>(&'a self, features: &'a [&'a str]) -> BoxFuture<'a, Result<()>> {
        Box::pin(FeatureStore::purge(self, features))
    }

    fn stored_names(&self) -> BoxFuture<'_, Result<Vec<String>>> {
        Box::pin(FeatureStore::stored_names(self))
    }

    fn defined_for<'a>(&'a self, scope: &'a ScopeKey) -> BoxFuture<'a, Result<Vec<String>>> {
        Box::pin(FeatureStore::defined_for(self, scope))
    }
}

/// The application's feature store, whichever driver it uses.
pub struct Store(Box<dyn ErasedStore>);

impl fmt::Debug for Store {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("Store").finish_non_exhaustive()
    }
}

impl Deref for Store {
    type Target = dyn ErasedStore;

    fn deref(&self) -> &Self::Target {
        &*self.0
    }
}

type Factory = Arc<dyn Fn(Container) -> BoxFuture<'static, Result<Store>> + Send + Sync>;

/// The registry of feature store drivers, from
/// [`Registrar::features`](crate::container::Registrar::features).
///
/// `FEATURE_STORE` selects a driver by name, and only the selected driver's factory runs, when the
/// application boots. A registration replaces an earlier one with the same name, including the
/// built-in `memory` and `database` stores.
///
/// ```
/// use laravel::Application;
/// # #[derive(Default)] struct LocalStore;
/// # impl laravel::feature::FeatureStore for LocalStore {
/// #     async fn get_many(&self, _: &[&str], _: &[laravel::feature::ScopeKey]) -> laravel::Result<laravel::feature::StoredValues> { Ok(Default::default()) }
/// #     async fn add(&self, _: &str, _: &laravel::feature::ScopeKey, _: &str) -> laravel::Result<Option<String>> { Ok(None) }
/// #     async fn set(&self, _: &str, _: &laravel::feature::ScopeKey, _: &str) -> laravel::Result<()> { Ok(()) }
/// #     async fn update_all(&self, _: &str, _: &str) -> laravel::Result<()> { Ok(()) }
/// #     async fn forget(&self, _: &str, _: &laravel::feature::ScopeKey) -> laravel::Result<()> { Ok(()) }
/// #     async fn purge(&self, _: &[&str]) -> laravel::Result<()> { Ok(()) }
/// #     async fn stored_names(&self) -> laravel::Result<Vec<String>> { Ok(Vec::new()) }
/// # }
///
/// Application::configure().with_services(|app| {
///     app.features().extend("local", |_app| async { Ok(LocalStore::default()) });
/// });
/// ```
pub struct Drivers {
    factories: HashMap<String, Factory>,
}

impl Default for Drivers {
    fn default() -> Self {
        let mut drivers = Self {
            factories: HashMap::new(),
        };
        drivers.extend("memory", |_app| async { Ok(MemoryStore::default()) });
        #[cfg(feature = "database")]
        drivers.extend("database", |app| async move {
            let config = &app.config().features;

            Ok(DatabaseStore {
                connection: config.connection.clone(),
                table: config.table.clone(),
            })
        });

        drivers
    }
}

impl fmt::Debug for Drivers {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut names: Vec<_> = self.factories.keys().collect();
        names.sort();
        f.debug_struct("Drivers").field("drivers", &names).finish()
    }
}

impl Drivers {
    /// Register a store factory under a case-insensitive driver name.
    ///
    /// The factory receives the container, with the final config and asynchronous service
    /// resolution. It runs once, when the application boots, and if it fails, the application
    /// doesn't boot.
    pub fn extend<S, F, Fut>(&mut self, name: &str, factory: F) -> &mut Self
    where
        S: FeatureStore,
        F: Fn(Container) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<S>> + Send + 'static,
    {
        self.factories.insert(
            name.to_ascii_lowercase(),
            Arc::new(move |app| {
                let store = factory(app);
                Box::pin(async move { Ok(Store(Box::new(store.await?))) })
            }),
        );
        self
    }
}

/// Framework-only helpers on [`Drivers`].
pub trait DriversInternals {
    /// Registers the configured feature store backend.
    ///
    /// # Errors
    ///
    /// Fails when the configured feature store isn't registered or requires an enabled feature.
    fn register(self, app: &mut Bindings) -> Result<()>;
}

impl DriversInternals for Drivers {
    fn register(mut self, app: &mut Bindings) -> Result<()> {
        let config = &app.config().features;
        let name = match &config.store {
            StoreKind::Memory => "memory",
            StoreKind::Database => "database",
            StoreKind::Custom(name) => name,
        };

        let Some(factory) = self.factories.remove(&name.to_ascii_lowercase()) else {
            return Err(crate::Error::msg(match name {
                "database" => "the `database` feature store needs a database driver feature: `database-sqlite`, \
                               `database-postgres` or `database-mysql`"
                    .to_owned(),
                "array" => "the feature store `array` isn't registered: the in-memory store is `memory`".to_owned(),
                name => format!("the feature store `{name}` isn't registered"),
            }));
        };
        app.singleton(move |app| factory(app));

        Ok(())
    }
}

/// Values in the application's memory, so tests never share them.
#[derive(Default)]
struct MemoryStore(Mutex<StoredValues>);

impl MemoryStore {
    fn rows(&self) -> MutexGuard<'_, StoredValues> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl FeatureStore for MemoryStore {
    async fn get_many(&self, features: &[&str], scopes: &[ScopeKey]) -> Result<StoredValues> {
        let rows = self.rows();

        Ok(features
            .iter()
            .flat_map(|feature| scopes.iter().map(|scope| ((*feature).to_owned(), scope.clone())))
            .filter_map(|key| {
                let value = rows.get(&key)?.clone();
                Some((key, value))
            })
            .collect())
    }

    async fn add(&self, feature: &str, scope: &ScopeKey, value: &str) -> Result<Option<String>> {
        match self.rows().entry((feature.to_owned(), scope.clone())) {
            Entry::Occupied(earlier) => Ok(Some(earlier.get().clone())),
            Entry::Vacant(entry) => {
                entry.insert(value.to_owned());
                Ok(None)
            }
        }
    }

    async fn set(&self, feature: &str, scope: &ScopeKey, value: &str) -> Result<()> {
        self.rows()
            .insert((feature.to_owned(), scope.clone()), value.to_owned());

        Ok(())
    }

    async fn update_all(&self, feature: &str, value: &str) -> Result<()> {
        for ((name, _), stored) in self.rows().iter_mut() {
            if name == feature {
                value.clone_into(stored);
            }
        }

        Ok(())
    }

    async fn forget(&self, feature: &str, scope: &ScopeKey) -> Result<()> {
        self.rows().remove(&(feature.to_owned(), scope.clone()));

        Ok(())
    }

    async fn purge(&self, features: &[&str]) -> Result<()> {
        self.rows().retain(|(name, _), _| !features.contains(&name.as_str()));

        Ok(())
    }

    async fn stored_names(&self) -> Result<Vec<String>> {
        Ok(self.rows().keys().map(|(name, _)| name.clone()).collect())
    }
}

/// The `features` table, on a connection or the default one.
#[cfg(feature = "database")]
struct DatabaseStore {
    connection: Option<String>,
    table: String,
}

#[cfg(feature = "database")]
impl DatabaseStore {
    fn rows(&self) -> crate::db::Builder {
        crate::db::table(self.table.as_str()).when_some(self.connection.clone(), crate::db::Builder::connection)
    }

    fn row(feature: &str, scope: &ScopeKey, value: &str) -> crate::db::Values {
        let now = crate::now().timestamp();

        values! { name: feature, scope: scope.as_str(), value: value, created_at: now, updated_at: now }
    }
}

#[cfg(feature = "database")]
impl FeatureStore for DatabaseStore {
    async fn get_many(&self, features: &[&str], scopes: &[ScopeKey]) -> Result<StoredValues> {
        let scopes: Vec<&str> = scopes.iter().map(ScopeKey::as_str).collect();
        let rows: Vec<(String, String, String)> = self
            .rows()
            .filter(col("name").is_in(features) & col("scope").is_in(scopes))
            .select(["name", "scope", "value"])
            .get()
            .await?;

        Ok(rows
            .into_iter()
            .map(|(name, scope, value)| ((name, ScopeKey(scope)), value))
            .collect())
    }

    async fn add(&self, feature: &str, scope: &ScopeKey, value: &str) -> Result<Option<String>> {
        // The row that won can be deleted before it's read, so try the insert again, a few times...
        for _ in 0..3 {
            let row = Self::row(feature, scope, value);
            if self.rows().insert_or_ignore(row).await? > 0 {
                return Ok(None);
            }

            // A locking read sees the row that won even when it's newer than this transaction's snapshot...
            let earlier: Option<String> = self
                .rows()
                .filter(col("name").eq(feature) & col("scope").eq(scope.as_str()))
                .shared_lock()
                .value("value")
                .await?;
            if earlier.is_some() {
                return Ok(earlier);
            }
        }

        Err(crate::error::fail(format!(
            "can't store the `{feature}` feature's value for `{scope}`: another process keeps deleting it"
        )))
    }

    async fn set(&self, feature: &str, scope: &ScopeKey, value: &str) -> Result<()> {
        let row = Self::row(feature, scope, value);
        self.rows()
            .upsert([row], ["name", "scope"], ["value", "updated_at"])
            .await?;

        Ok(())
    }

    async fn update_all(&self, feature: &str, value: &str) -> Result<()> {
        self.rows()
            .filter(col("name").eq(feature))
            .update(values! { value: value, updated_at: crate::now().timestamp() })
            .await?;

        Ok(())
    }

    async fn forget(&self, feature: &str, scope: &ScopeKey) -> Result<()> {
        self.rows()
            .filter(col("name").eq(feature) & col("scope").eq(scope.as_str()))
            .delete()
            .await?;

        Ok(())
    }

    async fn purge(&self, features: &[&str]) -> Result<()> {
        self.rows().filter(col("name").is_in(features)).delete().await?;

        Ok(())
    }

    async fn stored_names(&self) -> Result<Vec<String>> {
        self.rows().distinct().pluck("name").await
    }
}
