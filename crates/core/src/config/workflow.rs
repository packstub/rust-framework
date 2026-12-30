//! The `workflow` configuration section, which holds the named stores that keep workflow runs.

use std::collections::BTreeMap;
use std::fmt;

use super::{DriverSettings, Env};

/// The named workflow stores, each using a built-in or registered driver.
///
/// | Field | Variable | Default |
/// | --- | --- | --- |
/// | `default` | `WORKFLOW_STORE` | `database` |
/// | `stores` | | `database` and `memory` |
///
/// The `database` store reads `DB_WORKFLOW_CONNECTION`. Reading the configuration doesn't open any
/// store.
///
/// When `default` doesn't name a configured store, the application doesn't start.
///
/// ```
/// use laravel::config::workflow::{DatabaseStore, Workflow};
/// use laravel::config::{self, Env};
///
/// #[config::section]
/// fn workflow(env: &Env) -> Workflow {
///     let mut workflow = Workflow::from_env(env);
///
///     workflow.add_store("database", DatabaseStore::new().connection("workflows"));
///
///     workflow
/// }
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Workflow {
    /// The name of the store that keeps every run.
    pub default: String,
    /// The stores, keyed by name.
    pub stores: BTreeMap<String, StoreConfig>,
}

impl Default for Workflow {
    fn default() -> Self {
        let mut workflow = Self {
            default: "database".into(),
            stores: BTreeMap::new(),
        };
        workflow
            .add_store("database", DatabaseStore::new())
            .add_store("memory", StoreConfig::Memory);

        workflow
    }
}

impl Workflow {
    /// Reads the section from the environment, starting from its defaults.
    pub fn from_env(env: &Env) -> Self {
        let mut workflow = Self::default();
        workflow.default = env.get("WORKFLOW_STORE").unwrap_or(workflow.default);
        workflow.add_store("database", DatabaseStore::from_env(env));

        workflow
    }

    /// Adds a named store, replacing any store with the same name.
    ///
    /// ```
    /// use laravel::config::workflow::{DatabaseStore, Workflow};
    ///
    /// let mut workflow = Workflow::default();
    /// workflow.add_store("reporting", DatabaseStore::new().connection("reporting"));
    /// ```
    pub fn add_store(&mut self, name: impl Into<String>, store: impl Into<StoreConfig>) -> &mut Self {
        self.stores.insert(name.into(), store.into());

        self
    }
}

/// Where a named store keeps workflow runs.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum StoreConfig {
    /// Keeps runs in the application's memory for as long as the application runs. Runs don't
    /// survive a restart, so use it in tests and local experiments.
    Memory,
    /// Keeps runs in database tables. The application creates the tables with the workflow
    /// tables' schema.
    Database(DatabaseStore),
    /// Keeps runs with a driver that the application or a package registers by name. To learn
    /// more, read [`StoreConfig::custom`].
    Custom(CustomStore),
}

impl StoreConfig {
    /// Returns a store that uses a driver registered with
    /// [`Drivers::extend`](crate::workflow::Drivers::extend).
    ///
    /// ```
    /// use laravel::config::workflow::{StoreConfig, Workflow};
    ///
    /// let mut workflow = Workflow::default();
    /// workflow.add_store("dynamodb", StoreConfig::custom("dynamodb"));
    /// ```
    pub fn custom(driver: impl Into<String>) -> CustomStore {
        CustomStore {
            driver: driver.into(),
            settings: None,
        }
    }

    /// Returns the name of the driver that keeps the store's runs.
    #[must_use]
    pub fn driver(&self) -> &str {
        match self {
            Self::Memory => "memory",
            Self::Database(_) => "database",
            Self::Custom(store) => &store.driver,
        }
    }
}

/// A store that uses a driver the application or a package registers by name.
///
/// [`StoreConfig::custom`] returns one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomStore {
    /// The driver's name, matched case-insensitively.
    pub driver: String,
    /// The store's own settings, which the driver's factory reads with
    /// [`StoreDefinition::settings`](crate::workflow::StoreDefinition::settings).
    pub settings: Option<DriverSettings>,
}

impl CustomStore {
    /// Gives the store settings of a type that the driver defines.
    ///
    /// ```
    /// use laravel::config::workflow::{StoreConfig, Workflow};
    ///
    /// #[derive(Debug)]
    /// struct DynamoDbSettings {
    ///     table: String,
    /// }
    ///
    /// let mut workflow = Workflow::default();
    /// workflow.add_store(
    ///     "dynamodb",
    ///     StoreConfig::custom("dynamodb").settings(DynamoDbSettings {
    ///         table: "workflows".into(),
    ///     }),
    /// );
    /// ```
    #[must_use]
    pub fn settings<T: fmt::Debug + Send + Sync + 'static>(mut self, settings: T) -> Self {
        self.settings = Some(DriverSettings::new(settings));
        self
    }
}

impl From<CustomStore> for StoreConfig {
    fn from(store: CustomStore) -> Self {
        Self::Custom(store)
    }
}

/// A store that keeps runs in the `workflow_runs`, `workflow_steps`, `workflow_waits`,
/// `workflow_resumes`, and `workflow_attributes` tables, with the `database` driver.
///
/// Table names may contain only letters, digits, and underscores, and may be qualified by a
/// schema. A store without a `connection` uses the default connection.
///
/// ```
/// use laravel::config::workflow::DatabaseStore;
///
/// let store = DatabaseStore::new().connection("workflows");
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DatabaseStore {
    /// The name of the database connection, or `None` for the default connection.
    pub connection: Option<String>,
    /// The table of runs, optionally qualified by its schema.
    pub runs_table: String,
    /// The table of each run's recorded steps, sleeps, and waits.
    pub steps_table: String,
    /// The table of the tokens that runs are waiting for.
    pub waits_table: String,
    /// The table of the values that resumes gave each token.
    pub resumes_table: String,
    /// The table of each run's attributes.
    pub attributes_table: String,
}

impl DatabaseStore {
    /// Returns a store that uses the default database connection and the `workflow_runs`,
    /// `workflow_steps`, `workflow_waits`, `workflow_resumes`, and `workflow_attributes` tables.
    #[must_use]
    pub fn new() -> Self {
        Self {
            connection: None,
            runs_table: "workflow_runs".into(),
            steps_table: "workflow_steps".into(),
            waits_table: "workflow_waits".into(),
            resumes_table: "workflow_resumes".into(),
            attributes_table: "workflow_attributes".into(),
        }
    }

    /// Returns a store that reads `DB_WORKFLOW_CONNECTION`. When the variable isn't set, the store
    /// uses the default connection.
    pub fn from_env(env: &Env) -> Self {
        Self {
            connection: env.get("DB_WORKFLOW_CONNECTION"),
            ..Self::new()
        }
    }

    /// Sets the named database connection to use instead of the default connection.
    #[must_use]
    pub fn connection(mut self, name: impl Into<String>) -> Self {
        self.connection = Some(name.into());
        self
    }

    /// Sets the tables, each optionally qualified by its schema.
    #[must_use]
    pub fn tables(
        mut self,
        runs: impl Into<String>,
        steps: impl Into<String>,
        waits: impl Into<String>,
        resumes: impl Into<String>,
        attributes: impl Into<String>,
    ) -> Self {
        self.runs_table = runs.into();
        self.steps_table = steps.into();
        self.waits_table = waits.into();
        self.resumes_table = resumes.into();
        self.attributes_table = attributes.into();
        self
    }
}

impl Default for DatabaseStore {
    fn default() -> Self {
        Self::new()
    }
}

impl From<DatabaseStore> for StoreConfig {
    fn from(store: DatabaseStore) -> Self {
        Self::Database(store)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_defaults_define_every_built_in_store() {
        let workflow = Workflow::default();

        assert_eq!(workflow.default, "database");
        assert_eq!(workflow.stores.keys().collect::<Vec<_>>(), ["database", "memory"]);
        assert_eq!(workflow.stores["database"], DatabaseStore::new().into());
    }

    #[test]
    fn the_environment_selects_the_store_and_its_connection() {
        let env = Env::from_iter([("WORKFLOW_STORE", "memory"), ("DB_WORKFLOW_CONNECTION", "workflows")]);
        let workflow = Workflow::from_env(&env);

        assert_eq!(workflow.default, "memory");
        assert_eq!(
            workflow.stores["database"],
            DatabaseStore::new().connection("workflows").into()
        );
    }
}
