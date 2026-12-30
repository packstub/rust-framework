use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::future::Future;
use std::sync::Arc;

use futures_util::future::BoxFuture;

use super::store::ErasedStore;
use super::{CacheManager, Store};
use crate::config::DriverSettings;
use crate::config::cache::{CustomStore, StoreConfig};
use crate::container::{Bindings, Container};
use crate::error::Result;

pub(super) type Factory =
    Arc<dyn Fn(Container, StoreDefinition) -> BoxFuture<'static, Result<Arc<dyn ErasedStore>>> + Send + Sync>;

pub struct Factories(pub(super) HashMap<String, Factory>);

impl fmt::Debug for Factories {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Factories").finish_non_exhaustive()
    }
}

/// Cache driver factories, configured before the application boots.
///
/// A store configured with [`StoreConfig::custom`] names its driver, and the driver's factory
/// creates the store when it's first used. Later registrations replace earlier ones, including
/// the built-in `memory`, `database`, `redis`, `discard`, and `failover` drivers.
///
/// ```
/// use laravel::Application;
/// use laravel::cache::MemoryStore;
/// use laravel::config::cache::StoreConfig;
///
/// Application::configure()
///     .with_config(|config, _| {
///         config.cache.add_store("shared", StoreConfig::custom("shared"));
///     })
///     .with_services(|app| {
///         app.singleton(|_| async { Ok(MemoryStore::default()) });
///         app.cache().extend("shared", |app, _definition| async move {
///             app.resolve::<MemoryStore>().await
///         });
///     });
/// ```
///
/// The factory runs once for each store that uses the driver, and receives that store's
/// [`StoreDefinition`]. To use one driver differently in several stores, give each store its own
/// [settings](crate::config::cache::CustomStore::settings), and read them in the factory with
/// [`StoreDefinition::settings`].
#[derive(Default)]
pub struct Drivers {
    factories: HashMap<String, Factory>,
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
    /// The factory receives the container, which has the final configuration and resolves
    /// services asynchronously. It also receives the definition of the store it creates. The
    /// factory runs on the store's first cache operation, in a context of its own, as a service's
    /// factory does. If the factory fails or panics, that operation fails, and the next operation
    /// calls the factory again.
    ///
    /// A factory that resolves a service whose own factory uses the store fails with a "depends on
    /// itself" error. The application's `with_services` callbacks run after every provider's
    /// `register`, so a driver that a callback registers replaces a provider's driver of the same
    /// name.
    pub fn extend<S, F, Fut>(&mut self, name: &str, factory: F) -> &mut Self
    where
        S: Store,
        F: Fn(Container, StoreDefinition) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<S>> + Send + 'static,
    {
        self.factories.insert(
            name.to_ascii_lowercase(),
            Arc::new(move |app, definition| {
                let store = factory(app, definition);
                Box::pin(async move { Ok(Arc::new(store.await?) as Arc<dyn ErasedStore>) })
            }),
        );
        self
    }
}

/// Framework-only helpers on [`Drivers`].
pub trait DriversInternals {
    /// Validates configured custom cache drivers and returns their factories unless the
    /// application already bound a [`CacheManager`].
    ///
    /// # Errors
    ///
    /// Fails when a configured custom driver isn't registered or failover configuration is invalid.
    fn register(self, app: &Bindings) -> Result<Option<Factories>>;
}

impl DriversInternals for Drivers {
    fn register(self, app: &Bindings) -> Result<Option<Factories>> {
        for (name, store) in &app.config().cache.stores {
            if let StoreConfig::Custom(store) = store
                && !self.factories.contains_key(&store.driver.to_ascii_lowercase())
            {
                return Err(crate::error::fail(format!(
                    "cache store `{name}` uses driver `{}`, which isn't registered",
                    store.driver
                )));
            }
        }

        check_failovers(&app.config().cache.stores)?;

        if app.is_bound::<CacheManager>() {
            return Ok(None);
        }

        Ok(Some(Factories(self.factories)))
    }
}

fn check_failovers(stores: &BTreeMap<String, StoreConfig>) -> Result<()> {
    fn visit<'a>(name: &'a str, stores: &'a BTreeMap<String, StoreConfig>, path: &mut Vec<&'a str>) -> Result<()> {
        let Some(StoreConfig::Failover(failover)) = stores.get(name) else {
            return Ok(());
        };
        if path.contains(&name) {
            return Err(crate::error::fail(format!("cache store `{name}` fails over to itself")));
        }
        if failover.stores.is_empty() {
            return Err(crate::error::fail(format!(
                "failover cache store `{name}` has no stores"
            )));
        }

        path.push(name);
        for store in &failover.stores {
            if !stores.contains_key(store) {
                return Err(crate::error::fail(format!(
                    "failover cache store `{name}` uses store `{store}`, which isn't defined"
                )));
            }
            visit(store, stores, path)?;
        }
        path.pop();

        Ok(())
    }

    stores.keys().try_for_each(|name| visit(name, stores, &mut Vec::new()))
}

/// The name and configuration of the store that a driver's factory creates.
#[derive(Debug, Clone)]
pub struct StoreDefinition {
    name: String,
    config: StoreConfig,
}

impl StoreDefinition {
    pub(super) fn new(name: &str, config: StoreConfig) -> Self {
        Self {
            name: name.to_owned(),
            config,
        }
    }

    /// The store's name, as configured.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The store's configuration, such as a built-in driver's settings when its factory
    /// was replaced.
    #[must_use]
    pub const fn config(&self) -> &StoreConfig {
        &self.config
    }

    /// The store's own settings, given with [`CustomStore::settings`](crate::config::cache::CustomStore::settings),
    /// as the driver's own type.
    ///
    /// # Errors
    ///
    /// Fails when the store wasn't given settings, or when the settings have another type.
    pub fn settings<T: 'static>(&self) -> Result<&T> {
        let settings = match &self.config {
            StoreConfig::Custom(CustomStore { settings, .. }) => settings.as_ref(),
            _ => None,
        };

        DriverSettings::downcast(settings, format_args!("cache store `{}`", self.name))
    }
}
