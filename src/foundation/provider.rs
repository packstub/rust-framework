use std::any::{TypeId, type_name};
use std::collections::HashSet;
use std::fmt;
use std::future::Future;
use std::sync::Arc;

use futures_util::future::BoxFuture;

use crate::config::{Config, Env};
use crate::container::{Container, Registrar};
use crate::error::Result;

/// Adds services, config, routes, and middleware to an application.
///
/// A service provider is a package's entry point. An application needs no provider of its own,
/// because its builder has callbacks for the same registrations, such as
/// [`with_services`](super::ApplicationBuilder::with_services) and
/// [`booted`](super::ApplicationBuilder::booted). Those callbacks run after every provider's
/// hooks.
///
/// Every method is optional. Each method runs for every provider, in the order the providers
/// were added, after the framework's internal providers. When the application is created:
///
/// 1. `providers` registers additional service providers, which run right after this provider in
///    every phase.
/// 2. `config` sets the provider's config defaults.
/// 3. The application's config files replace the values they need.
/// 4. `register` declares services, routes, views, and other definitions with the final
///    config, before the application's registration callbacks run.
///
/// When the application boots, `boot` runs. Services are built the first time something
/// resolves them.
///
/// ```
/// use laravel::config::{Config, Env};
/// use laravel::container::{Container, Inject, Registrar};
/// use laravel::foundation::ServiceProvider;
///
/// pub struct StripeConfig { key: String, webhooks: bool }
/// pub struct Stripe { key: String }
///
/// pub struct StripeServiceProvider;
///
/// impl ServiceProvider for StripeServiceProvider {
///     fn config(&self, config: &mut Config, env: &Env) {
///         config.set(StripeConfig {
///             key: env.get("STRIPE_KEY").unwrap_or_default(),
///             webhooks: env.get("STRIPE_WEBHOOKS").unwrap_or(true),
///         });
///     }
///
///     fn register(&self, app: &mut Registrar) {
///         app.singleton(|app| async move {
///             Ok(Stripe { key: app.config().section::<StripeConfig>().key.clone() })
///         });
///
///         if app.config().section::<StripeConfig>().webhooks {
///             app.routing().web(|route| {
///                 route.post("/stripe/webhook", webhook);
///             });
///         }
///     }
/// }
///
/// async fn webhook(stripe: Inject<Stripe>) -> &'static str {
///     "Received"
/// }
/// ```
pub trait ServiceProvider: Send + Sync + 'static {
    /// Register additional service providers bundled with this provider.
    ///
    /// Added providers run right after this provider in every phase (`config`, `register`, and
    /// `boot`), in the order they are added, and may register additional providers themselves.
    /// An added provider is skipped when a provider of the same type is already registered.
    /// All registered providers appear in [`Application::providers`](super::Application::providers).
    ///
    /// ```
    /// use laravel::foundation::{Providers, ServiceProvider};
    ///
    /// pub struct MonitoringServiceProvider;
    /// pub struct HealthServiceProvider;
    /// pub struct UptimeServiceProvider;
    ///
    /// impl ServiceProvider for HealthServiceProvider {}
    /// impl ServiceProvider for UptimeServiceProvider {}
    ///
    /// impl ServiceProvider for MonitoringServiceProvider {
    ///     fn providers(&self, providers: &mut Providers) {
    ///         providers.add(HealthServiceProvider);
    ///         providers.add(UptimeServiceProvider);
    ///     }
    /// }
    ///
    /// let app = laravel::Application::configure()
    ///     .with_providers(|providers| {
    ///         providers.add(MonitoringServiceProvider);
    ///     })
    ///     .create();
    ///
    /// assert_eq!(app.providers().names().len(), 3);
    /// ```
    fn providers(&self, providers: &mut Providers) {
        let _ = providers;
    }

    /// Set the defaults of the provider's config sections, usually read from the environment.
    ///
    /// The application's config files run after every provider's `config` hook, so they can replace
    /// these defaults.
    fn config(&self, config: &mut Config, env: &Env) {
        let _ = (config, env);
    }

    /// Declare services and configure the application's subsystem builders through [`Registrar`].
    ///
    /// The configuration is final, but services aren't built yet, so resolve dependencies in
    /// factories rather than in this hook. The application's callbacks run after every provider's
    /// `register` hook and can override its registrations.
    fn register(&self, app: &mut Registrar) {
        let _ = app;
    }

    /// Validate services and initialize integrations when the application boots.
    ///
    /// The hook runs once every provider has registered. Resolving a service here builds the
    /// service if it isn't built yet. Services are shared, so configure them in their factories
    /// rather than by mutating them here. The application's `booted` callbacks run after every
    /// provider's `boot` hook.
    ///
    /// ```
    /// use laravel::container::Container;
    /// use laravel::foundation::ServiceProvider;
    /// # pub struct Search;
    /// # impl Search { fn validate(&self) -> laravel::Result<()> { Ok(()) } }
    ///
    /// pub struct SearchServiceProvider;
    ///
    /// impl ServiceProvider for SearchServiceProvider {
    ///     async fn boot(&self, app: &Container) -> laravel::Result<()> {
    ///         app.resolve::<Search>().await?.validate()
    ///     }
    /// }
    /// ```
    ///
    /// # Errors
    ///
    /// An error stops the application from booting.
    fn boot(&self, app: &Container) -> impl Future<Output = Result<()>> + Send {
        let _ = app;
        async { Ok(()) }
    }
}

pub(crate) trait AnyProvider: Send + Sync + 'static {
    fn providers(&self, providers: &mut Providers);

    fn config(&self, config: &mut Config, env: &Env);

    fn register(&self, app: &mut Registrar);

    fn boot<'a>(&'a self, app: &'a Container) -> BoxFuture<'a, Result<()>>;
}

impl<P: ServiceProvider> AnyProvider for P {
    fn providers(&self, providers: &mut Providers) {
        ServiceProvider::providers(self, providers);
    }

    fn config(&self, config: &mut Config, env: &Env) {
        ServiceProvider::config(self, config, env);
    }

    fn register(&self, app: &mut Registrar) {
        ServiceProvider::register(self, app);
    }

    fn boot<'a>(&'a self, app: &'a Container) -> BoxFuture<'a, Result<()>> {
        Box::pin(ServiceProvider::boot(self, app))
    }
}

/// A provider, with its type ID and name for deduplication and error messages.
#[derive(Clone)]
pub struct Provider {
    pub(crate) type_id: TypeId,
    pub(crate) name: &'static str,
    pub(crate) provider: Arc<dyn AnyProvider>,
}

/// The application's service providers, in the order they run.
///
/// Package providers usually come first, followed by any providers of the application's own.
///
/// ```
/// use laravel::foundation::ServiceProvider;
///
/// pub struct StripeServiceProvider;
///
/// impl ServiceProvider for StripeServiceProvider {}
///
/// let app = laravel::Application::configure()
///     .with_providers(|providers| {
///         providers.add(StripeServiceProvider);
///     })
///     .create();
///
/// assert_eq!(app.providers().names().len(), 1);
/// ```
#[derive(Default, Clone)]
pub struct Providers(Vec<Provider>);

pub(super) fn framework() -> Providers {
    let mut providers = Providers::default();
    providers.add(super::commands::ConsoleServiceProvider);
    providers.add(super::providers::ViewServiceProvider);
    #[cfg(feature = "database")]
    providers.add(crate::db::DatabaseServiceProvider);
    #[cfg(feature = "database")]
    providers.add(crate::session::database::DatabaseSessionServiceProvider);
    #[cfg(feature = "redis")]
    providers.add(RedisServiceProvider);
    providers.add(crate::cache::CacheServiceProvider);
    providers.add(crate::lang::commands::LangServiceProvider);
    providers.add(crate::feature::FeatureServiceProvider);
    #[cfg(feature = "search")]
    providers.add(crate::search::SearchServiceProvider);
    #[cfg(feature = "ai")]
    providers.add(crate::ai::AiServiceProvider);
    providers.add(super::providers::StorageServiceProvider);
    providers.add(super::providers::ClientServiceProvider);
    providers.add(super::providers::AuthServiceProvider);
    providers.add(super::providers::EventsServiceProvider);
    providers.add(super::providers::NotificationsServiceProvider);
    providers.add(super::providers::WorkflowServiceProvider);
    providers.add(super::providers::ScheduleServiceProvider);
    providers
}

impl Providers {
    /// Add a provider after the providers already added.
    pub fn add<P: ServiceProvider>(&mut self, provider: P) -> &mut Self {
        self.0.push(Provider {
            type_id: TypeId::of::<P>(),
            name: type_name::<P>(),
            provider: Arc::new(provider),
        });
        self
    }

    /// The providers' names, in order.
    pub fn names(&self) -> impl ExactSizeIterator<Item = &'static str> {
        self.0.iter().map(|provider| provider.name)
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = &Provider> {
        self.0.iter()
    }

    pub(super) fn extend(&mut self, providers: Self) {
        self.0.extend(providers.0);
    }

    /// The providers with the providers that each one adds right after it. Every provider the
    /// application adds is kept, and an added provider is skipped when its type is already present.
    pub(super) fn expand(self) -> Self {
        let mut expanded = Self::default();
        let mut seen: HashSet<TypeId> = self.0.iter().map(|provider| provider.type_id).collect();
        for provider in self.0 {
            provider.expand_into(&mut expanded, &mut seen);
        }
        expanded
    }
}

impl Provider {
    fn expand_into(self, expanded: &mut Providers, seen: &mut HashSet<TypeId>) {
        let mut added = Providers::default();
        self.provider.providers(&mut added);
        expanded.0.push(self);
        for provider in added.0 {
            if seen.insert(provider.type_id) {
                provider.expand_into(expanded, seen);
            }
        }
    }
}

impl fmt::Debug for Providers {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.names()).finish()
    }
}

#[cfg(feature = "redis")]
struct RedisServiceProvider;

#[cfg(feature = "redis")]
impl ServiceProvider for RedisServiceProvider {
    fn register(&self, app: &mut Registrar) {
        app.instance(crate::redis::RedisManager::new(&app.config().redis));
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::Application;
    use crate::console::{Console, ConsoleInternals as _, clap};
    use crate::container::Inject;
    use crate::testing::MakesConsoleRequests;

    struct Origin(Mutex<Vec<&'static str>>);

    struct RecordingProvider {
        name: &'static str,
        events: Arc<Mutex<Vec<String>>>,
    }

    impl RecordingProvider {
        fn record(&self, phase: &str) {
            self.events.lock().unwrap().push(format!("{}:{phase}", self.name));
        }

        fn configured(&self, phase: &str, config: &Config) {
            assert_eq!(config.app.name, "final");
            self.record(phase);
        }
    }

    impl ServiceProvider for RecordingProvider {
        fn config(&self, config: &mut Config, _: &Env) {
            self.record("config");
            config.app.name = self.name.to_owned();
        }

        fn register(&self, services: &mut Registrar) {
            self.configured("register", services.config());
            services.instance(Origin(Mutex::new(vec![self.name])));
            let name = self.name;
            services.routing().api(move |route| {
                route.get(&format!("/{name}"), || async { "hello" });
            });
            services.commands().add::<Inspect>();
        }

        async fn boot(&self, services: &Container) -> Result<()> {
            self.configured("boot", services.config());
            services.resolve::<Origin>().await?.0.lock().unwrap().push(self.name);
            Ok(())
        }
    }

    #[derive(clap::Parser)]
    #[command(name = "inspect")]
    struct Inspect;

    #[crate::console::command]
    impl Inspect {
        async fn handle(self, app: &Application, origin: Inject<Origin>, console: &mut Console) -> Result<()> {
            assert_eq!(
                *origin.0.lock().unwrap(),
                ["application", "first", "second", "package", "booted"]
            );
            assert_eq!(
                app.routes().len(),
                5,
                "each provider's route, the API fallback, and the workflow resume route"
            );
            console.line("booted");
            Ok(())
        }
    }

    #[tokio::test]
    async fn multiple_framework_providers_share_every_phase_and_boot_before_application_callbacks() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let mut builder = Application::configure().replace_env(Env::default());
        for name in ["first", "second"] {
            builder.framework_providers.add(RecordingProvider {
                name,
                events: Arc::clone(&events),
            });
        }
        let configuring = Arc::clone(&events);
        let registering_listeners = Arc::clone(&events);
        let registering = Arc::clone(&events);
        let booting = Arc::clone(&events);
        let app = builder
            .with_providers(|providers| {
                providers.add(RecordingProvider {
                    name: "package",
                    events: Arc::clone(&events),
                });
            })
            .with_config(move |config, _| {
                configuring.lock().unwrap().push("application:config".to_owned());
                config.app.name = "final".to_owned();
            })
            .with_services(move |services| {
                registering.lock().unwrap().push("application:register".to_owned());
                services.instance(Origin(Mutex::new(vec!["application"])));
            })
            .with_events(move |_, config| {
                assert_eq!(config.app.name, "final");
                registering_listeners
                    .lock()
                    .unwrap()
                    .push("application:events".to_owned());
            })
            .booted(move |services| async move {
                booting.lock().unwrap().push("application:boot".to_owned());
                services.resolve::<Origin>().await?.0.lock().unwrap().push("booted");
                Ok(())
            })
            .create();
        assert_eq!(app.providers().names().count(), 1);
        let _ = app
            .command("inspect")
            .await
            .assert_successful()
            .assert_output_contains("booted");
        let _ = app
            .command("list")
            .await
            .assert_successful()
            .assert_output_contains("route:list");
        let expected = ["config", "register", "events", "boot"]
            .into_iter()
            .flat_map(|phase| {
                ["first", "second", "package"]
                    .into_iter()
                    .filter(move |_| phase != "events")
                    .chain(std::iter::once("application"))
                    .map(move |provider| format!("{provider}:{phase}"))
            })
            .collect::<Vec<_>>();
        assert_eq!(*events.lock().unwrap(), expected);
    }

    /// A package's builder, which the providers it adds register into.
    #[derive(Default)]
    struct Added(Vec<&'static str>);

    struct Package<const ID: u8> {
        name: &'static str,
        events: Arc<Mutex<Vec<String>>>,
    }

    impl<const ID: u8> ServiceProvider for Package<ID> {
        fn providers(&self, providers: &mut Providers) {
            match ID {
                0 => {
                    providers.add(Package::<1> {
                        name: "first",
                        events: Arc::clone(&self.events),
                    });
                    providers.add(Package::<3> {
                        name: "second",
                        events: Arc::clone(&self.events),
                    });
                }
                1 => {
                    providers.add(Package::<2> {
                        name: "nested",
                        events: Arc::clone(&self.events),
                    });
                }
                _ => {}
            }
        }

        fn config(&self, _: &mut Config, _: &Env) {
            self.events.lock().unwrap().push(format!("{}:config", self.name));
        }

        fn register(&self, app: &mut Registrar) {
            self.events.lock().unwrap().push(format!("{}:register", self.name));
            if ID != 0 {
                app.builder::<Added>().0.push(self.name);
            }
        }

        async fn boot(&self, app: &Container) -> Result<()> {
            self.events.lock().unwrap().push(format!("{}:boot", self.name));
            if ID == 0 {
                assert_eq!(app.resolve::<Added>().await?.0, ["first", "nested", "second", "other"]);
            }
            Ok(())
        }
    }

    #[tokio::test]
    async fn added_providers_run_right_after_the_provider_that_adds_them_and_fill_its_builders() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let app = Application::configure()
            .replace_env(Env::default())
            .with_providers(|providers| {
                providers.add(Package::<0> {
                    name: "package",
                    events: Arc::clone(&events),
                });
                providers.add(Package::<4> {
                    name: "other",
                    events: Arc::clone(&events),
                });
            })
            .create();
        app.boot().await.unwrap();

        let order = ["package", "first", "nested", "second", "other"];
        assert_eq!(app.providers().names().count(), order.len());
        let expected = ["config", "register", "boot"]
            .into_iter()
            .flat_map(|phase| order.map(|name| format!("{name}:{phase}")))
            .collect::<Vec<_>>();
        assert_eq!(*events.lock().unwrap(), expected);
    }

    #[derive(clap::Parser)]
    #[command(name = "binary:name")]
    struct BinaryName;

    #[crate::console::command]
    impl BinaryName {
        async fn handle(self, console: &mut Console) -> Result<()> {
            tokio::task::yield_now().await;
            console.line(crate::console::commands().get_bin_name().unwrap());
            Ok(())
        }
    }

    #[tokio::test]
    async fn command_metadata_retains_the_executable_name_per_invocation() {
        let app = Application::configure()
            .replace_env(Env::default())
            .with_commands(|commands, _| {
                commands.add::<BinaryName>();
            })
            .create();
        let first = async {
            let mut console = Console::captured();
            let code = app
                .run_command("first".into(), vec!["binary:name".into()], &mut console)
                .await;
            assert_eq!(code, 0);
            assert_eq!(console.into_output().0.trim(), "first");
        };
        let second = async {
            let mut console = Console::captured();
            let code = app
                .run_command("second".into(), vec!["binary:name".into()], &mut console)
                .await;
            assert_eq!(code, 0);
            assert_eq!(console.into_output().0.trim(), "second");
        };
        tokio::join!(first, second);
    }

    #[tokio::test]
    async fn framework_provider_boot_failures_prevent_command_execution_and_help() {
        struct FailingProvider;

        impl ServiceProvider for FailingProvider {
            async fn boot(&self, _: &Container) -> Result<()> {
                Err(anyhow::anyhow!("internal boot failed").into())
            }
        }

        let mut builder = Application::configure().replace_env(Env::default());
        builder.framework_providers.add(FailingProvider);
        let app = builder.create();
        for invocation in ["list", "serve --help"] {
            let _ = app
                .command(invocation)
                .await
                .assert_exit_code(1)
                .assert_error_output_contains("FailingProvider")
                .assert_error_output_contains("internal boot failed");
        }
    }

    #[derive(Clone)]
    struct DiscoveredSection(&'static str);

    inventory::submit! {
        crate::config::__Registration {
            crate_name: "app",
            name: || "app::Discovered",
            configure: |config, _env| { config.set(DiscoveredSection("discovered")); },
        }
    }

    #[test]
    fn app_sections_are_set_after_providers_and_before_config_files() {
        struct Package;
        impl ServiceProvider for Package {
            fn config(&self, config: &mut Config, _env: &Env) {
                config.set(DiscoveredSection("provider"));
            }
        }
        let app = Application::configure()
            .replace_env(Env::default())
            .with_providers(|providers| {
                providers.add(Package);
            })
            .with_config(|config, _| {
                assert_eq!(config.section::<DiscoveredSection>().0, "discovered");
                config.section_mut::<DiscoveredSection>().0 = "config file";
            })
            .create();

        assert_eq!(app.config().section::<DiscoveredSection>().0, "config file");
    }
}
