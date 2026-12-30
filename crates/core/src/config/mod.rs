//! `laravel::config`, which the `laravel-rust` package documents.

use std::any::{Any, TypeId};
use std::sync::Arc;

use indexmap::IndexMap;

pub mod app;
pub mod broadcasting;
pub mod cache;
pub mod cloud;
pub mod cors;
#[cfg(feature = "database")]
pub mod database;
#[doc(hidden)]
pub mod dotenv;
mod driver_settings;
mod env;
pub mod features;
pub mod filesystems;
pub mod hashing;
#[cfg(feature = "inertia")]
pub mod inertia;
pub mod logging;
pub mod mail;
#[cfg(feature = "opentelemetry")]
pub mod opentelemetry;
pub mod queue;
pub mod redis;
pub mod reverb;
mod section;
pub mod server;
pub mod session;
pub mod slack;
pub mod sms;
pub mod social;
mod unknown_value;
pub mod workflow;

pub use self::driver_settings::{DriverSettings, driver_settings};
use self::env::Problems;
pub use self::env::{Env, EnvInternals, InvalidEnv};
use self::section::Sections;
#[doc(hidden)]
pub use self::section::{__Builtin, __Minutes, __Registration, __Seconds, __configure, __split};
pub use self::section::{Section, config_of};
use crate::context::Internals;

pub use self::unknown_value::UnknownValue;

/// Marks a config file: a function whose return value replaces one of the framework's sections,
/// such as [`Cache`](cache::Cache).
///
/// The function takes either `&Env` or no arguments, and returns the section:
///
/// ```
/// use laravel::config::cache::{Cache, StoreConfig};
/// use laravel::config::{self, Env};
///
/// #[config::section]
/// fn cache(env: &Env) -> Cache {
///     let mut cache = Cache::from_env(env);
///     cache.add_store("memory", StoreConfig::Memory);
///
///     cache
/// }
/// ```
///
/// The application finds these functions in its `app` library crate, along with its
/// [derived sections](derive@Section), so you don't register them. You still need to declare the
/// function's module, because Rust doesn't compile a module that nothing declares. The functions
/// run after service providers apply their config defaults and before `with_config` callbacks.
/// A package opts in to the same discovery with [`Config::discover`].
///
/// For a section that belongs to your application, derive [`Section`](derive@Section) instead. A
/// function that returns a type other than one of the framework's sections doesn't compile:
///
/// ```compile_fail
/// #[laravel::config::section]
/// fn services() -> String {
///     String::new()
/// }
/// ```
pub use laravel_rust_macros::config_section as section;

/// Derives a config section whose fields read environment variables and fall back to declared
/// defaults.
///
/// Name each field's variable with `#[env(..)]`, and give its default with `default = ..`. The
/// derive implements the section's [`Default`] and writes a `from_env` constructor, whose
/// documentation lists every variable the section reads:
///
/// ```
/// use laravel::config::{Env, Section};
/// use laravel::time::{ExactDuration, ToSpan};
///
/// #[derive(Clone, Section)]
/// pub struct Services {
///     /// Stripe's secret key. The application won't start without it.
///     #[env("STRIPE_KEY", required)]
///     pub stripe_key: String,
///     /// The domain Mailgun sends from, if any.
///     #[env("MAILGUN_DOMAIN")]
///     pub mailgun_domain: Option<String>,
///     /// How long to wait for a third-party API.
///     #[env("SERVICES_TIMEOUT", seconds, default = 10)]
///     pub timeout: ExactDuration,
///     /// Webhook sources to accept.
///     #[env("WEBHOOK_SOURCES", separator = ",", default = vec!["stripe".to_owned()])]
///     pub webhook_sources: Vec<String>,
/// }
///
/// let env = Env::from_iter([("STRIPE_KEY", "sk_test"), ("SERVICES_TIMEOUT", "30")]);
/// let services = Services::from_env(&env);
/// assert_eq!(services.timeout, 30.seconds());
/// assert_eq!(services.webhook_sources, ["stripe"]);
/// ```
///
/// | `#[env(..)]` option | Reads |
/// | --- | --- |
/// | `"NAME"`, `"NAME", "FALLBACK"` | The first of the named variables that is set, parsed as the field's type. An `Option<T>` field parses it as `T` |
/// | `required` | A single variable that must be set. The application won't start without it |
/// | `seconds`, `minutes` | A whole number of seconds or minutes, as an [`ExactDuration`](crate::time::ExactDuration) or a [`Duration`](std::time::Duration) |
/// | `separator = ","` | A list of strings. Each item is trimmed, and empty items are left out |
/// | `with = function` | The value a `fn(&Env) -> Option<T>` returns, for a value computed from several variables. `None` keeps the default |
/// | `default = ..` | The field's default, such as `8000`. A string literal converts into the field's type, as `"127.0.0.1"` does for a `String` |
///
/// A field without `#[env(..)]` isn't read from the environment. Give it a default with
/// `#[section(default = ..)]`. A field with no default of either kind uses its type's
/// [`Default`]. When `from_env` reads an invalid value or finds a required variable missing, it
/// records the problem in the `Env`, and the application lists every problem when it refuses to
/// start.
///
/// The application finds the derived sections in its `app` library crate, so you don't register
/// them. It reads them from the environment after service providers apply their config defaults
/// and before the application's config files run. A package opts in with [`Config::discover`].
/// Don't derive or implement `Default` for the section, because the derive already implements
/// it. A misspelled option doesn't compile:
///
/// ```compile_fail
/// #[derive(laravel::config::Section)]
/// struct Invalid {
///     #[env("PORT", requird)]
///     port: u16,
/// }
/// ```
pub use laravel_rust_macros::Section;

/// Returns the application's configuration, from anywhere in the application.
///
/// ```no_run
/// let name = &laravel::config().app.name;
/// let lifetime = laravel::config().session.lifetime;
/// ```
///
/// Read your application's own sections with [`section`](Config::section), as in
/// `laravel::config().section::<Services>()`. The `section` method returns the framework's
/// sections too, so `section::<App>()` returns the same value as `.app`. Every caller shares one
/// configuration, so `config` only clones an `Arc`.
///
/// # Panics
///
/// Panics when called outside the application's context. While the application is being
/// configured, service providers read the configuration with `app.config()` instead.
#[track_caller]
#[must_use]
pub fn config() -> std::sync::Arc<Config> {
    std::sync::Arc::clone(crate::context::Context::expect("laravel::config()").config())
}

// Declares `Config`'s field for each framework section, with `Config::from_env`, the `__Builtin`...
// impls, and the lookups that find a framework section by type, so the sections are listed once...
macro_rules! sections {
    ($($(#[doc = $doc:literal])* $(#[cfg($cfg:meta)])? $field:ident: $section:ty $(= $read:expr)?,)*) => {
        /// The application's configuration.
        ///
        /// `Config` has a field for each of the framework's sections, and stores the application's
        /// own sections by type.
        #[derive(Debug, Clone, Default)]
        pub struct Config {
            $($(#[doc = $doc])* $(#[cfg($cfg)])? pub $field: $section,)*
            /// The application's own sections, by type.
            sections: Sections,
            /// The environment problems of each derived section, until the section is replaced.
            section_problems: IndexMap<TypeId, Problems>,
        }

        $(
            $(#[cfg($cfg)])?
            impl __Builtin for $section {
                fn __assign(self, config: &mut Config) {
                    config.$field = self;
                }
            }
        )*

        impl Config {
            /// Reads every framework section from the environment, starting from each section's
            /// defaults.
            ///
            /// A field whose variable has an invalid value keeps its default, and `env` records
            /// the problem for [`Env::validate`]. `from_env` doesn't read the application's own
            /// sections. [`Config::discover`] reads those.
            pub fn from_env(env: &Env) -> Self {
                Self {
                    $($(#[cfg($cfg)])? $field: sections!(@read env, $section $(, $read)?),)*
                    sections: Sections::default(),
                    section_problems: IndexMap::new(),
                }
            }

            /// The framework section of type `T`, or `None` when `T` is an application's own.
            fn builtin<T: 'static>(&self) -> Option<&T> {
                $(
                    $(#[cfg($cfg)])?
                    if let Some(section) = (&self.$field as &dyn Any).downcast_ref() {
                        return Some(section);
                    }
                )*

                None
            }

            fn builtin_mut<T: 'static>(&mut self) -> Option<&mut T> {
                $(
                    $(#[cfg($cfg)])?
                    if let Some(section) = (&mut self.$field as &mut dyn Any).downcast_mut() {
                        return Some(section);
                    }
                )*

                None
            }

            /// A copy of the framework section of type `T`, for a `Section` argument.
            fn shared_builtin<T: Send + Sync + 'static>(&self) -> Option<Arc<T>> {
                $(
                    $(#[cfg($cfg)])?
                    if TypeId::of::<T>() == TypeId::of::<$section>() {
                        let section: Arc<dyn Any + Send + Sync> = Arc::new(self.$field.clone());

                        return section.downcast().ok();
                    }
                )*

                None
            }
        }
    };
    (@read $env:ident, $section:ty) => {
        <$section>::from_env($env)
    };
    (@read $env:ident, $section:ty, $read:expr) => {
        $read
    };
}

sections! {
    /// The application's name, environment, URL, and encryption key.
    app: app::App,
    /// The named broadcast connections, and the queue that delivers broadcast events.
    broadcasting: broadcasting::Broadcasting,
    /// Where sessions are stored, how long they last, and the session cookie's attributes.
    session: session::Session,
    /// The named cache stores.
    cache: cache::Cache,
    /// Where the application sends Laravel Cloud its log lines and errors.
    cloud: cloud::Cloud,
    /// The named local, S3, and read-through disks.
    filesystems: filesystems::Filesystems,
    /// The named database connections.
    #[cfg(feature = "database")]
    database: database::Database,
    /// Cross-origin resource sharing (CORS) for the paths that allow it.
    cors: cors::Cors = cors::Cors::default(),
    /// Where feature flag values are stored.
    features: features::Features,
    /// The cost of password hashing.
    hashing: hashing::Hashing,
    /// Inertia server-side rendering.
    #[cfg(feature = "inertia")]
    inertia: inertia::Inertia,
    /// The default log level and format, and the channels that receive each line.
    logging: logging::Logging,
    /// The named mailers and the default sender.
    mail: mail::Mail,
    /// Where and how the application exports traces to OpenTelemetry.
    #[cfg(feature = "opentelemetry")]
    opentelemetry: opentelemetry::OpenTelemetry,
    /// The named queue connections.
    queue: queue::Queue,
    /// The named Redis connections.
    redis: redis::Redis,
    /// The address the `reverb:start` server listens on, and the applications it serves.
    reverb: reverb::Reverb,
    /// The address the server listens on, its request limits, and how it shuts down.
    server: server::Server,
    /// The Slack bot token and signing secret.
    slack: slack::Slack,
    /// The named SMS senders and the default `from` number.
    sms: sms::Sms,
    /// The OAuth clients for social login.
    social: social::Social,
    /// The stores that keep workflow runs.
    workflow: workflow::Workflow,
}

impl Config {
    /// Sets a section, replacing any section of the same type, and returns `self` so you can
    /// chain more calls.
    ///
    /// `set` adds or replaces one of the application's own sections, or replaces one of the
    /// framework's. The application already sets sections that
    /// [derive `Section`](derive@Section), so use `set` for a section you build in code, such as
    /// in a service provider's [`config`](crate::foundation::ServiceProvider::config) method:
    ///
    /// ```
    /// use laravel::config::{Config, Env};
    /// use laravel::foundation::ServiceProvider;
    ///
    /// pub struct Services {
    ///     pub stripe_key: String,
    ///     pub mailgun_domain: Option<String>,
    /// }
    ///
    /// pub struct ServicesProvider;
    ///
    /// impl ServiceProvider for ServicesProvider {
    ///     fn config(&self, config: &mut Config, env: &Env) {
    ///         config.set(Services {
    ///             stripe_key: env.require("STRIPE_KEY"),
    ///             mailgun_domain: env.get("MAILGUN_DOMAIN"),
    ///         });
    ///     }
    /// }
    /// ```
    ///
    /// When `set` replaces a derived section, it also drops the invalid and missing variables
    /// that were recorded while reading that section, so they no longer stop the application
    /// from starting.
    pub fn set<T: Send + Sync + 'static>(&mut self, section: T) -> &mut Self {
        if let Some(builtin) = self.builtin_mut() {
            *builtin = section;
        } else {
            self.sections.insert(section);
            self.section_problems.shift_remove(&TypeId::of::<T>());
        }

        self
    }

    /// Reads every [derived](derive@Section) section in the named crate from the environment,
    /// and sets them.
    ///
    /// The application discovers its own `app` crate after every service provider's `config`
    /// method has run. A package calls `discover` from its provider's
    /// [`config`](crate::foundation::ServiceProvider::config) method instead. Because the
    /// application's config files run later, they can still change the sections the package
    /// sets:
    ///
    /// ```
    /// use laravel::config::{Config, Env};
    /// use laravel::foundation::ServiceProvider;
    ///
    /// struct InspireServiceProvider;
    ///
    /// impl ServiceProvider for InspireServiceProvider {
    ///     fn config(&self, config: &mut Config, env: &Env) {
    ///         config.discover(env!("CARGO_CRATE_NAME"), env);
    ///     }
    /// }
    /// ```
    pub fn discover(&mut self, crate_name: &str, env: &Env) -> &mut Self {
        section::discover(self, env, crate_name);

        self
    }

    /// Returns the section of type `T`, or `None` when no such section is set.
    ///
    /// `T` may be one of the application's own sections or one of the framework's. For a
    /// framework section, `get` returns the same value as the matching field.
    #[must_use]
    pub fn get<T: Send + Sync + 'static>(&self) -> Option<&T> {
        self.builtin().or_else(|| self.sections.get())
    }

    /// Returns the section of type `T`, which may be one of the application's own sections or
    /// one of the framework's.
    ///
    /// ```
    /// # use laravel::config::Config;
    /// # struct Services { stripe_key: String }
    /// # fn charge() {
    /// let key = &laravel::config().section::<Services>().stripe_key;
    /// # }
    /// ```
    ///
    /// # Panics
    ///
    /// Panics when the section isn't [set](Config::set). Use [`get`](Config::get) for a section
    /// that may be missing.
    #[track_caller]
    #[must_use]
    pub fn section<T: Send + Sync + 'static>(&self) -> &T {
        let Some(section) = self.get() else {
            panic!("{}", section::missing::<T>())
        };

        section
    }

    /// Returns a mutable reference to the section of type `T`, or `None` when no such section is
    /// set.
    ///
    /// `T` may be one of the application's own sections or one of the framework's. For a
    /// framework section, `get_mut` returns the matching field.
    pub fn get_mut<T: Clone + Send + Sync + 'static>(&mut self) -> Option<&mut T> {
        if self.builtin::<T>().is_some() {
            return self.builtin_mut();
        }

        self.sections.make_mut()
    }

    /// Returns a mutable reference to the section of type `T`.
    ///
    /// Use it to change one setting of a section, such as a package's, and leave the other
    /// settings as the package set them:
    ///
    /// ```
    /// # use laravel::Application;
    /// # #[derive(Clone, laravel::config::Section)]
    /// # struct InspireConfig { #[env("INSPIRE_HEADER", default = true)] header: bool }
    /// Application::configure().with_config(|config, _env| {
    ///     config.section_mut::<InspireConfig>().header = false;
    /// });
    /// ```
    ///
    /// Clones of a `Config` share their sections. If another clone shares the section,
    /// `section_mut` copies it first, so the other clones don't see the change. While the
    /// application is being configured, nothing else holds its configuration, so the section
    /// changes in place.
    ///
    /// # Panics
    ///
    /// Panics when the section isn't [set](Config::set).
    #[track_caller]
    pub fn section_mut<T: Clone + Send + Sync + 'static>(&mut self) -> &mut T {
        let Some(section) = self.get_mut() else {
            panic!("{}", section::missing::<T>())
        };

        section
    }
}

/// Framework-only operations on [`Config`], kept out of the public `laravel::config` API.
pub trait ConfigInternals {
    /// Collects any parse errors recorded by custom config sections and validates `env`.
    ///
    /// # Errors
    ///
    /// Returns [`InvalidEnv`] when one or more environment variables failed to parse.
    fn validate_env(&self, env: &Env) -> Result<(), InvalidEnv>;
}

impl ConfigInternals for Config {
    fn validate_env(&self, env: &Env) -> Result<(), InvalidEnv> {
        for problems in self.section_problems.values() {
            env.record_all(problems);
        }

        env.validate()
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[derive(Clone)]
    struct Services {
        stripe_key: &'static str,
    }

    #[test]
    #[should_panic(expected = "isn't set: derive `laravel::config::Section` for it, or set it with `config.set(..)`")]
    fn reading_a_missing_section_panics() {
        let _ = Config::default().section::<Services>();
    }

    #[test]
    fn changing_a_shared_section_leaves_other_clones_alone() {
        let mut config = Config::default();
        config.set(Services { stripe_key: "sk_test" });
        let original = config.clone();

        config.section_mut::<Services>().stripe_key = "sk_live";

        assert_eq!(config.section::<Services>().stripe_key, "sk_live");
        assert_eq!(original.section::<Services>().stripe_key, "sk_test");
    }

    #[test]
    fn laravel_cloud_says_so_in_the_environment() {
        assert!(!Config::default().app.laravel_cloud);
        assert!(
            Config::from_env(&Env::from_iter([("LARAVEL_CLOUD", "1")]))
                .app
                .laravel_cloud
        );
    }

    #[cfg(feature = "database")]
    #[test]
    fn database_url_interprets_cloud_credential_spaces_only_on_cloud() {
        use database::{Host, Source};

        let url = "postgresql://app+user:two+words%2Bliteral@db.test/app+name?application_name=test+app@other";
        let normalized =
            "postgresql://app%20user:two%20words%2Bliteral@db.test/app+name?application_name=test+app@other";
        let sqlite = "sqlite://storage/data+set@old.sqlite";
        let no_credentials = "mysql://db.test/app+name?test=hi+there@other";

        for (cloud, input, expected) in [
            ("1", url, normalized),
            ("0", url, url),
            ("1", sqlite, sqlite),
            ("1", no_credentials, no_credentials),
        ] {
            let env = Env::from_iter([("LARAVEL_CLOUD", cloud), ("DATABASE_URL", input), ("DB_WRITE_URL", url)]);
            let config = Config::from_env(&env);
            let connection = &config.database.connections[&config.database.default];

            assert!(matches!(&connection.source, Source::Url(actual) if actual == expected));
            assert!(matches!(&connection.write.as_ref().unwrap().hosts[..], [Host::Url(actual)] if actual == url));
        }
    }

    #[test]
    fn lifetimes_too_long_to_hold_are_invalid() {
        let env = Env::from_iter([("SESSION_LIFETIME", u64::MAX.to_string())]);

        assert_eq!(Config::from_env(&env).session.lifetime, Duration::from_mins(120));
        assert!(env.validate().unwrap_err().to_string().contains("too many minutes"));
    }

    #[test]
    fn lengths_of_time_that_arent_whole_numbers_name_their_unit() {
        let env = Env::from_iter([("SESSION_LIFETIME", "2h"), ("SERVER_SHUTDOWN_TIMEOUT", "30s")]);
        Config::from_env(&env);

        assert_eq!(
            env.validate().unwrap_err().to_string(),
            "the environment is invalid:\n  \
             - `SESSION_LIFETIME` is set to `2h`, which is invalid: it isn't a whole number of minutes\n  \
             - `SERVER_SHUTDOWN_TIMEOUT` is set to `30s`, which is invalid: it isn't a whole number of seconds"
        );
    }
}
