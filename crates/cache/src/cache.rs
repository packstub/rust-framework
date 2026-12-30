//! The implementation of `laravel::cache`. The `laravel-rust` package documents this module.

mod drivers;
mod failover;
mod lazy;
mod lock;
mod memo;
mod memory;
#[cfg(feature = "redis")]
mod redis;
mod repository;
mod store;

use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use jiff::ZonedDateTimeArithmetic;
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::Result;
use crate::config::cache::{Cache as CacheConfig, StoreConfig};
#[cfg(feature = "redis")]
use crate::container::ContainerInternals as _;
use crate::container::{Container, Inject};

pub use self::drivers::Factories;
use self::drivers::Factory;
pub use self::drivers::{Drivers, DriversInternals, StoreDefinition};
pub use self::lock::{Block, Lock, LockTimeout, hand_off, owner_token};
pub use self::memory::MemoryStore;
pub use self::repository::Repository;
pub use self::store::{DiscardStore, ErasedStore, Store, add_to_integer};

/// The application's cache stores, looked up by name.
///
/// Looking up a store never opens its backend. Resolve the manager with [`manager`] or inject it with `Inject<CacheManager>`.
pub struct CacheManager {
    default: String,
    prefix: Arc<str>,
    stores: Mutex<BTreeMap<String, Slot>>,
    drivers: Factories,
    /// Creates the database store, which sits above the cache.
    database: Option<DatabaseStoreFactory>,
    /// Gives drivers' factories, and the database store, the application's services.
    services: Container,
}

/// Creates a database cache store from its configuration.
pub type DatabaseStoreFactory = fn(&Container, &crate::config::cache::DatabaseStore) -> Result<Arc<dyn ErasedStore>>;

enum Slot {
    Defined(StoreConfig),
    Created { id: u64, store: Arc<dyn ErasedStore> },
}

fn next_store_id() -> u64 {
    static NEXT_ID: AtomicU64 = AtomicU64::new(1);

    NEXT_ID.fetch_add(1, Ordering::Relaxed)
}

/// Create an isolated in-memory repository for a scoped framework fake.
pub fn memory_repository(name: &str) -> Repository {
    Repository::new(name, "".into(), Arc::new(MemoryStore::default()), next_store_id())
}

/// Methods that Laravel's own crates use to build and check a [`CacheManager`].
///
/// The `laravel` crate doesn't export this trait, so applications can't call these methods.
pub trait CacheManagerInternals: Sized {
    /// Build a cache manager from the configuration, the registered drivers, and the container.
    fn new(
        config: &CacheConfig,
        drivers: Factories,
        services: Container,
        database: Option<DatabaseStoreFactory>,
    ) -> Self;

    /// Check that the configured default cache store is defined.
    ///
    /// # Errors
    ///
    /// Fails when `config.cache.default` isn't defined.
    fn check_default_store(&self) -> Result<()>;
}

impl CacheManagerInternals for CacheManager {
    fn new(
        config: &CacheConfig,
        drivers: Factories,
        services: Container,
        database: Option<DatabaseStoreFactory>,
    ) -> Self {
        let stores = config
            .stores
            .iter()
            .map(|(name, store)| (name.clone(), Slot::Defined(store.clone())))
            .collect();

        Self {
            default: config.default.clone(),
            prefix: config.prefix.as_str().into(),
            stores: Mutex::new(stores),
            drivers,
            database,
            services,
        }
    }

    fn check_default_store(&self) -> Result<()> {
        if self.stores().contains_key(&self.default) {
            return Ok(());
        }

        let message = match self.default.as_str() {
            "array" => "default cache store `array` isn't defined; use `memory` for the in-memory store".to_owned(),
            name => format!("default cache store `{name}` isn't defined"),
        };

        Err(crate::error::fail(message))
    }
}

impl CacheManager {
    /// The store with the given name. The first lookup creates the store, and later lookups share it.
    ///
    /// ```no_run
    /// # async fn example(cache: laravel::container::Inject<laravel::cache::CacheManager>) -> laravel::Result<()> {
    /// let visits: Option<i64> = cache.store("database")?.get("visits").await?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Fails when no store has the name, or when its configuration is invalid, such as a database
    /// store whose table name isn't an identifier. A store whose driver needs a Cargo feature that
    /// isn't enabled fails on its first operation instead.
    pub fn store(&self, name: &str) -> Result<Repository> {
        let (id, store) = self.resolve(name)?;

        Ok(Repository::new(name, Arc::clone(&self.prefix), store, id))
    }

    fn stores(&self) -> MutexGuard<'_, BTreeMap<String, Slot>> {
        self.stores.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn resolve(&self, name: &str) -> Result<(u64, Arc<dyn ErasedStore>)> {
        let config = match self.stores().get(name) {
            None => return Err(crate::error::fail(format!("cache store `{name}` isn't defined"))),
            Some(Slot::Created { id, store }) => return Ok((*id, Arc::clone(store))),
            Some(Slot::Defined(config)) => config.clone(),
        };

        // Create outside the lock, since a failover store resolves the stores it uses...
        let created = self.create(name, &config)?;

        let mut replaced = None;
        let resolved = {
            let mut stores = self.stores();
            if let Some(Slot::Created { id, store }) = stores.get(name) {
                (*id, Arc::clone(store))
            } else {
                let id = next_store_id();
                let resolved = (id, Arc::clone(&created));
                replaced = stores.insert(name.to_owned(), Slot::Created { id, store: created });
                resolved
            }
        };
        drop((replaced, config));

        Ok(resolved)
    }

    /// The default store, named by `config.cache.default`.
    ///
    /// # Errors
    ///
    /// Fails when no store has the default name, or when its configuration is invalid.
    pub fn default_store(&self) -> Result<Repository> {
        self.store(&self.default)
    }

    /// The default store's name.
    pub fn default_store_name(&self) -> &str {
        &self.default
    }

    /// The names of every configured store in sorted order, including stores that haven't been used yet.
    pub fn store_names(&self) -> Vec<String> {
        self.stores().keys().cloned().collect()
    }

    /// Add a store under `name`, or replace the store that has that name. Repositories that were
    /// already returned keep the store they had.
    ///
    /// ```
    /// use laravel::{Application, cache::{MemoryStore, CacheManager}};
    ///
    /// Application::configure().booted(|app| async move {
    ///     app.resolve::<CacheManager>().await?.add_store("sessions", MemoryStore::default());
    ///     Ok(())
    /// });
    /// ```
    pub fn add_store(&self, name: impl Into<String>, store: impl Store) {
        let slot = Slot::Created {
            id: next_store_id(),
            store: Arc::new(store),
        };
        let replaced = self.stores().insert(name.into(), slot);
        drop(replaced);
    }

    fn create(&self, name: &str, config: &StoreConfig) -> Result<Arc<dyn ErasedStore>> {
        if let Some(factory) = self.drivers.0.get(&config.driver().to_ascii_lowercase()) {
            return Ok(self.lazy(name, config, Arc::clone(factory)));
        }

        match config {
            StoreConfig::Memory => Ok(Arc::new(MemoryStore::default())),
            StoreConfig::Discard => Ok(Arc::new(DiscardStore)),
            StoreConfig::Database(store) => match self.database {
                Some(create) => create(&self.services, store),
                None => Ok(self.unavailable(
                    name,
                    config,
                    "the database cache store needs a database driver feature: `database-sqlite`, \
                     `database-postgres` or `database-mysql`",
                )),
            },
            #[cfg(feature = "redis")]
            StoreConfig::Redis(store) => self.create_redis_store(store),
            #[cfg(not(feature = "redis"))]
            StoreConfig::Redis(_) => {
                Ok(self.unavailable(name, config, "the redis cache store needs the `redis` feature"))
            }
            StoreConfig::Failover(failover) => {
                let stores = failover
                    .stores
                    .iter()
                    .map(|store| Ok((store.clone(), self.resolve(store)?.1)))
                    .collect::<Result<_>>()?;

                Ok(Arc::new(failover::FailoverStore::new(name, stores)))
            }
            _ => unreachable!("boot checks that every custom store's driver is registered"),
        }
    }

    #[cfg(feature = "redis")]
    fn create_redis_store(&self, config: &crate::config::cache::RedisStore) -> Result<Arc<dyn ErasedStore>> {
        let Some(redis) = self.services.built::<crate::redis::RedisManager>() else {
            return Err(crate::error::fail("the redis cache store needs the Redis manager"));
        };

        Ok(Arc::new(redis::RedisStore::new(redis, config)))
    }

    fn unavailable(&self, name: &str, config: &StoreConfig, message: &'static str) -> Arc<dyn ErasedStore> {
        let factory: Factory = Arc::new(move |_, _| Box::pin(std::future::ready(Err(crate::error::fail(message)))));

        self.lazy(name, config, factory)
    }

    fn lazy(&self, name: &str, config: &StoreConfig, factory: Factory) -> Arc<dyn ErasedStore> {
        Arc::new(lazy::LazyStore::new(
            format!("cache store `{name}`"),
            StoreDefinition::new(name, config.clone()),
            factory,
            self.services.clone(),
        ))
    }
}

impl fmt::Debug for CacheManager {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CacheManager")
            .field("default", &self.default)
            .field("prefix", &self.prefix)
            .field("stores", &self.store_names())
            .finish()
    }
}

/// Resolve the application's cache manager from its context.
///
/// # Panics
///
/// Panics outside an application context.
#[must_use]
#[track_caller]
pub fn manager() -> Inject<CacheManager> {
    crate::container::built("laravel::cache::manager()")
}

/// The store with the given name, from the application's cache manager. See [`CacheManager::store`].
///
/// # Errors
///
/// Fails when no store has the name, or when its configuration is invalid.
///
/// # Panics
///
/// Panics outside an application context.
#[track_caller]
pub fn store(name: &str) -> Result<Repository> {
    manager().store(name)
}

/// The default store with a memo, which remembers the values it reads for the rest of the
/// request. See [`Repository::memo`].
///
/// # Errors
///
/// Fails when the default store isn't defined, or when its configuration is invalid.
///
/// # Panics
///
/// Panics outside an application context.
#[track_caller]
pub fn memo() -> Result<Repository> {
    Ok(default_store()?.memo())
}

/// The value of a key in the default store. See [`Repository::get`].
///
/// # Errors
///
/// Fails when the store can't be read, or when the value can't be read as a `T`.
///
/// # Panics
///
/// Panics outside an application context.
pub async fn get<T: DeserializeOwned>(key: &str) -> Result<Option<T>> {
    default_store()?.get(key).await
}

/// Whether a key has a value in the default store. See [`Repository::has`].
///
/// # Errors
///
/// Fails when the store can't be read.
///
/// # Panics
///
/// Panics outside an application context.
pub async fn has(key: &str) -> Result<bool> {
    default_store()?.has(key).await
}

/// The values of several keys in the default store. See [`Repository::many`].
///
/// # Errors
///
/// Fails when the store can't be read, or when a value can't be read as a `T`.
///
/// # Panics
///
/// Panics outside an application context.
pub async fn many<T: DeserializeOwned>(keys: impl IntoIterator<Item = impl AsRef<str>>) -> Result<Vec<Option<T>>> {
    default_store()?.many(keys).await
}

/// Remove a key from the default store and return the value it had. See [`Repository::pull`].
///
/// # Errors
///
/// Fails when the store can't be read or written, or when the value can't be read as a `T`.
///
/// # Panics
///
/// Panics outside an application context.
pub async fn pull<T: DeserializeOwned>(key: &str) -> Result<Option<T>> {
    default_store()?.pull(key).await
}

/// Store a value in the default store for `ttl`. See [`Repository::put`].
///
/// # Errors
///
/// Fails when the value can't be serialized, or when the store can't be written.
///
/// # Panics
///
/// Panics outside an application context.
pub async fn put(key: &str, value: impl Serialize, ttl: impl Into<ZonedDateTimeArithmetic>) -> Result<()> {
    default_store()?.put(key, value, ttl).await
}

/// Store several values in the default store for `ttl`. See [`Repository::put_many`].
///
/// # Errors
///
/// Fails when a value can't be serialized, or when the store can't be written.
///
/// # Panics
///
/// Panics outside an application context.
pub async fn put_many<K: AsRef<str>, V: Serialize>(
    values: impl IntoIterator<Item = (K, V)>,
    ttl: impl Into<ZonedDateTimeArithmetic>,
) -> Result<()> {
    default_store()?.put_many(values, ttl).await
}

/// Store a value in the default store when the key has none. See [`Repository::add`].
///
/// # Errors
///
/// Fails when the value can't be serialized, or when the store can't be written.
///
/// # Panics
///
/// Panics outside an application context.
pub async fn add(key: &str, value: impl Serialize, ttl: impl Into<ZonedDateTimeArithmetic>) -> Result<bool> {
    default_store()?.add(key, value, ttl).await
}

/// Add `by` to an integer value in the default store. See [`Repository::increment`].
///
/// # Errors
///
/// Fails when the store can't be written, when the value isn't an integer, or on overflow.
///
/// # Panics
///
/// Panics outside an application context.
pub async fn increment(key: &str, by: i64) -> Result<Option<i64>> {
    default_store()?.increment(key, by).await
}

/// Add `by` to an integer value in the default store, or store `by` for `ttl` when the key is
/// missing. See [`Repository::increment_or_add`].
///
/// # Errors
///
/// Fails when the store can't be written, when the value isn't an integer, or on overflow.
///
/// # Panics
///
/// Panics outside an application context.
pub async fn increment_or_add(key: &str, by: i64, ttl: impl Into<ZonedDateTimeArithmetic>) -> Result<i64> {
    default_store()?.increment_or_add(key, by, ttl).await
}

/// Subtract `by` from an integer value in the default store. See [`Repository::decrement`].
///
/// # Errors
///
/// Fails when the store can't be written, when the value isn't an integer, or on overflow.
///
/// # Panics
///
/// Panics outside an application context.
pub async fn decrement(key: &str, by: i64) -> Result<Option<i64>> {
    default_store()?.decrement(key, by).await
}

/// Remove a key from the default store. See [`Repository::forget`].
///
/// # Errors
///
/// Fails when the store can't be written.
///
/// # Panics
///
/// Panics outside an application context.
pub async fn forget(key: &str) -> Result<bool> {
    default_store()?.forget(key).await
}

/// Give a value in the default store a new lifetime. See [`Repository::touch`].
///
/// # Errors
///
/// Fails when the store can't be read or written.
///
/// # Panics
///
/// Panics outside an application context.
pub async fn touch(key: &str, ttl: impl Into<ZonedDateTimeArithmetic>) -> Result<bool> {
    default_store()?.touch(key, ttl).await
}

/// The cached value of a key in the default store, or else the callback's value, which is then
/// cached. See [`Repository::remember`].
///
/// # Errors
///
/// Fails when the store can't be read or written, or with the callback's error.
///
/// # Panics
///
/// Panics outside an application context.
pub async fn remember<T, F, Fut>(key: &str, ttl: impl Into<ZonedDateTimeArithmetic>, callback: F) -> Result<T>
where
    T: Serialize + DeserializeOwned,
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<T>>,
{
    default_store()?.remember(key, ttl, callback).await
}

/// The cached value of a key in the default store. A stale value is still returned while a
/// background task refreshes it. See [`Repository::flexible`].
///
/// # Errors
///
/// Fails when the store can't be read or written, or with the callback's error when it runs
/// before returning.
///
/// # Panics
///
/// Panics outside an application context.
pub async fn flexible<T, F, Fut>(
    key: &str,
    fresh: impl Into<ZonedDateTimeArithmetic>,
    stale: impl Into<ZonedDateTimeArithmetic>,
    callback: F,
) -> Result<T>
where
    T: Serialize + DeserializeOwned + Send + 'static,
    F: FnOnce() -> Fut + Send + 'static,
    Fut: Future<Output = Result<T>> + Send + 'static,
{
    default_store()?.flexible(key, fresh, stale, callback).await
}

/// A lock in the default store, held for `ttl` once it's taken. See [`Lock`].
///
/// # Errors
///
/// Fails when the default store isn't defined, or when its configuration is invalid.
///
/// # Panics
///
/// Panics outside an application context.
#[track_caller]
pub fn lock(name: &str, ttl: impl Into<ZonedDateTimeArithmetic>) -> Result<Lock> {
    Ok(default_store()?.lock(name, ttl))
}

/// A lock in the default store that `owner` holds. See [`Repository::restore_lock`].
///
/// # Errors
///
/// Fails when the default store isn't defined, or when its configuration is invalid.
///
/// # Panics
///
/// Panics outside an application context.
#[track_caller]
pub fn restore_lock(name: &str, owner: &str) -> Result<Lock> {
    Ok(default_store()?.restore_lock(name, owner))
}

/// Remove every value in the default store. See [`Repository::flush`].
///
/// # Errors
///
/// Fails when the store can't be written.
///
/// # Panics
///
/// Panics outside an application context.
pub async fn flush() -> Result<()> {
    default_store()?.flush().await
}

#[track_caller]
fn default_store() -> Result<Repository> {
    manager().default_store()
}
