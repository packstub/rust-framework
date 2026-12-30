use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::sync::Arc;

use futures_util::future::BoxFuture;

use super::ErasedStore;
use super::store::Store;
use crate::config::workflow::{CustomStore, StoreConfig};
use crate::config::{Config, DriverSettings};
use crate::container::Container;
use crate::error::Result;

pub(super) type Factory =
    Arc<dyn Fn(Container, StoreDefinition) -> BoxFuture<'static, Result<Arc<dyn ErasedStore>>> + Send + Sync>;

pub struct Factories(pub(super) HashMap<String, Factory>);

impl fmt::Debug for Factories {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Factories").finish_non_exhaustive()
    }
}

/// Workflow store factories, configured before the application boots.
///
/// A store configured with [`StoreConfig::custom`] names its driver, and the driver's factory
/// creates the store when a run first needs it. A later registration replaces an earlier one with
/// the same name, including the built-in `database` and `memory` drivers.
///
/// ```
/// use laravel::Application;
/// use laravel::config::workflow::StoreConfig;
/// # use std::time::Duration;
/// # use laravel::time::Timestamp;
/// # use laravel::workflow::RunId;
/// # use laravel::workflow::store::{Claim, Created, Delivery, Entry, Filter, Lease, NewRun, Outcome, RunRecord, Store, Waited};
/// # #[derive(Default)]
/// # struct DynamoStore;
/// # impl Store for DynamoStore {
/// #     async fn create(&self, _: NewRun) -> laravel::Result<Created> { Ok(Created::Saved) }
/// #     async fn claim(&self, _: RunId, _: Duration) -> laravel::Result<Claim> { Ok(Claim::Ended) }
/// #     async fn record(&self, _: RunId, _: &Lease, _: Entry) -> laravel::Result<bool> { Ok(true) }
/// #     async fn wait(&self, _: RunId, _: &Lease, _: &str, _: u32) -> laravel::Result<Waited> { Ok(Waited::Waiting) }
/// #     async fn stop_waiting(&self, _: RunId, _: &Lease, _: &str) -> laravel::Result<bool> { Ok(true) }
/// #     async fn resume(&self, _: &str, _: String) -> laravel::Result<Delivery> { Ok(Delivery::NotFound) }
/// #     async fn waiting(&self, _: &str) -> laravel::Result<Option<RunId>> { Ok(None) }
/// #     async fn set_attributes(&self, _: RunId, _: &Lease, _: std::collections::BTreeMap<String, String>) -> laravel::Result<bool> { Ok(true) }
/// #     async fn renew(&self, _: RunId, _: &Lease, _: Duration) -> laravel::Result<bool> { Ok(true) }
/// #     async fn release(&self, _: RunId, _: &Lease, _: Outcome, _: Timestamp) -> laravel::Result<bool> { Ok(true) }
/// #     async fn find(&self, _: RunId) -> laravel::Result<Option<RunRecord>> { Ok(None) }
/// #     async fn entries(&self, _: RunId) -> laravel::Result<Vec<Entry>> { Ok(Vec::new()) }
/// #     async fn list(&self, _: Filter) -> laravel::Result<Vec<RunRecord>> { Ok(Vec::new()) }
/// #     async fn cancel(&self, _: RunId, _: Option<String>, _: Timestamp) -> laravel::Result<bool> { Ok(false) }
/// #     async fn retry(&self, _: RunId, _: Timestamp) -> laravel::Result<bool> { Ok(false) }
/// #     async fn overdue(&self, _: Timestamp) -> laravel::Result<Vec<RunRecord>> { Ok(Vec::new()) }
/// #     async fn prune(&self, _: Timestamp) -> laravel::Result<u64> { Ok(0) }
/// # }
///
/// Application::configure()
///     .with_config(|config, _| {
///         config.workflow.add_store("dynamodb", StoreConfig::custom("dynamodb"));
///         config.workflow.default = "dynamodb".into();
///     })
///     .with_services(|app| {
///         app.workflow().extend("dynamodb", |_app, _definition| async { Ok(DynamoStore::default()) });
///     });
/// ```
///
/// The factory receives the store's [`StoreDefinition`]. You may give a store its own
/// [settings](crate::config::workflow::CustomStore::settings) and read them in the factory with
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
    /// The factory receives the container, with final configuration and asynchronous service
    /// resolution, and the definition of the store it creates. The factory runs in its own
    /// context when a run first needs the store, as a service's factory does. If the factory fails
    /// or panics, the operation that needed the store fails, and the next operation calls the
    /// factory again.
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
    /// Validates configured custom workflow drivers and returns their factories.
    ///
    /// # Errors
    ///
    /// Fails when the default store is missing, a custom driver isn't registered, or workflow names conflict.
    fn register(self, config: &Config) -> Result<Factories, String>;
}

impl DriversInternals for Drivers {
    fn register(self, config: &Config) -> Result<Factories, String> {
        let workflow = &config.workflow;
        if !workflow.stores.contains_key(&workflow.default) {
            return Err(format!("default workflow store `{}` isn't defined", workflow.default));
        }
        for (name, store) in &workflow.stores {
            if let StoreConfig::Custom(CustomStore { driver, .. }) = store
                && !self.factories.contains_key(&driver.to_ascii_lowercase())
            {
                return Err(format!(
                    "workflow store `{name}` uses driver `{driver}`, which isn't registered"
                ));
            }
        }
        super::registration::check_names()?;

        Ok(Factories(self.factories))
    }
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

    /// The store's configuration, such as a built-in driver's settings after an application
    /// replaced that driver's factory.
    #[must_use]
    pub const fn config(&self) -> &StoreConfig {
        &self.config
    }

    /// The store's own settings, set with
    /// [`CustomStore::settings`](crate::config::workflow::CustomStore::settings), as the driver's
    /// own type.
    ///
    /// # Errors
    ///
    /// Returns an error if the store has no settings, or if the settings are of another type.
    pub fn settings<T: 'static>(&self) -> Result<&T> {
        let settings = match &self.config {
            StoreConfig::Custom(CustomStore { settings, .. }) => settings.as_ref(),
            _ => None,
        };

        DriverSettings::downcast(settings, format_args!("workflow store `{}`", self.name))
    }
}
