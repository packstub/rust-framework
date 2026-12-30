//! The `features` configuration section, which says where feature flag values are stored.

use std::str::FromStr;

use super::{Section, UnknownValue};

/// Where feature flag values are stored.
///
/// [`Features::from_env`] reads the section from the environment. Read it as
/// `laravel::config().features`.
#[derive(Debug, Clone, PartialEq, Eq, Section)]
pub struct Features {
    /// Where feature values are stored, read from `FEATURE_STORE`. The default is `database`, or
    /// `memory` when the `database` Cargo feature is off.
    #[env("FEATURE_STORE", default = Store::default())]
    pub store: Store,
    /// The database connection the `database` store uses. `None` uses the default connection.
    #[env("DB_FEATURE_CONNECTION")]
    pub connection: Option<String>,
    /// The table the `database` store uses, optionally qualified by its schema, such as
    /// `app.features`.
    #[env("DB_FEATURE_TABLE", default = "features")]
    pub table: String,
}

/// Where feature values are stored.
///
/// Store names are case-insensitive. Any name other than `memory` and `database` selects a store
/// registered through [`Drivers`](crate::feature::Drivers). An empty name fails to parse.
///
/// ```
/// use laravel::config::features::Store;
///
/// assert_eq!("Redis".parse::<Store>()?, Store::Custom("redis".to_owned()));
/// # Ok::<(), laravel::config::UnknownValue>(())
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Store {
    /// Stores values in the application's memory. Values are lost when the application stops, so
    /// use it for tests and local development. It's the default when the `database` Cargo
    /// feature is off, so an application without a database still starts.
    #[cfg_attr(not(feature = "database"), default)]
    Memory,
    /// Stores values in the [`Features::table`] table, on the [`Features::connection`] database
    /// connection. It's the default when the `database` Cargo feature is on.
    #[cfg_attr(feature = "database", default)]
    Database,
    /// Stores values in a store that the application or a package registers.
    Custom(String),
}

impl FromStr for Store {
    type Err = UnknownValue;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.to_ascii_lowercase().as_str() {
            "memory" => Ok(Self::Memory),
            "database" => Ok(Self::Database),
            "" => Err(UnknownValue::new(value, "a feature store name")),
            name => Ok(Self::Custom(name.to_owned())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Env;

    #[test]
    fn the_database_store_reads_its_connection_and_table() {
        let features = Features::from_env(&Env::from_iter([
            ("FEATURE_STORE", "Database"),
            ("DB_FEATURE_CONNECTION", "flags"),
            ("DB_FEATURE_TABLE", "app.features"),
        ]));

        assert_eq!(features.store, Store::Database);
        assert_eq!(features.connection.as_deref(), Some("flags"));
        assert_eq!(features.table, "app.features");
        assert_eq!(Features::from_env(&Env::default()), Features::default());
        assert_eq!(Features::default().table, "features");
    }

    #[test]
    fn the_default_store_is_the_database_unless_there_is_no_database_driver() {
        let expected = if cfg!(feature = "database") {
            Store::Database
        } else {
            Store::Memory
        };

        assert_eq!(Features::from_env(&Env::default()).store, expected);
    }

    #[test]
    fn an_empty_store_name_fails_to_parse() {
        assert!("".parse::<Store>().is_err());
    }
}
