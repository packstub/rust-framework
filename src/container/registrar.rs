//! Service registration: the bindings that providers and the application declare, and the
//! discovery of a crate's services.

use std::any::{Any, TypeId};
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::future::Future;
use std::marker::PhantomData;
use std::sync::Arc;

use futures_util::FutureExt;

use super::binding::Lifetime;
use super::{Bindings, Container};
use crate::config::Config;
use crate::console::Commands;
use crate::error::Result;
use crate::errors::Errors;
use crate::event::Dispatcher;
use crate::foundation::LogLayers;
use crate::head::HeadConfig;
use crate::http::MiddlewareConfig;
use crate::routing::Routing;
use crate::schedule::{Schedule, ScheduleInternals as _};
use crate::session::Drivers;
use crate::task::Ticks;
use crate::type_map::TypeMap;
use crate::view::{ViewConfig, ViewConfigInternals as _};

/// Registers services and subsystem definitions, such as routes, commands, and drivers.
///
/// A provider receives a `Registrar` in
/// [`ServiceProvider::register`](crate::foundation::ServiceProvider::register), and so does
/// a callback given to [`with_services`](crate::foundation::ApplicationBuilder::with_services).
/// Registering a type again replaces its earlier registration. The configuration is final by
/// the time the registrar runs, so you can decide which services to register, or which
/// implementation to build:
///
/// ```
/// use std::sync::Arc;
/// use laravel::container::Registrar;
/// # pub struct Database;
/// # impl Database { async fn connect(url: &str) -> laravel::Result<Self> { Ok(Database) } }
/// # pub struct Orders;
/// # impl Orders { fn new(database: Arc<Database>) -> Self { Orders } }
/// # pub struct Telescope;
/// # pub struct DatabaseConfig { url: String }
/// # pub struct TelescopeConfig { enabled: bool }
///
/// fn register(app: &mut Registrar) {
///     if app.config().section::<TelescopeConfig>().enabled {
///         app.instance(Telescope);
///     }
///
///     app.singleton(|app| async move {
///         Database::connect(&app.config().section::<DatabaseConfig>().url).await
///     });
///
///     app.singleton(|app| async move {
///         let database = app.resolve::<Database>().await?;
///
///         Ok(Orders::new(database))
///     });
/// }
/// ```
pub struct Registrar {
    pub(crate) services: Bindings,
    pub(crate) events: Dispatcher,
    pub(crate) sessions: Drivers,
    pub(crate) features: crate::feature::Drivers,
    pub(crate) cache: crate::cache::Drivers,
    pub(crate) mail: crate::mail::Drivers,
    pub(crate) queue: crate::queue::Drivers,
    pub(crate) workflow: crate::workflow::Drivers,
    pub(crate) social: crate::auth::social::Drivers,
    #[cfg(feature = "search")]
    pub(crate) search: crate::search::Drivers,
    #[cfg(feature = "ai")]
    pub(crate) ai: crate::ai::Drivers,
    pub(crate) routing: Routing,
    pub(crate) middleware: MiddlewareConfig,
    #[cfg(feature = "reverb")]
    pub(crate) reverb: crate::reverb::ReverbConfig,
    pub(crate) views: ViewConfig,
    pub(crate) translations: Vec<crate::embed::Embedded>,
    pub(crate) logging: LogLayers,
    pub(crate) errors: Errors,
    pub(crate) head: HeadConfig,
    pub(crate) auth: crate::auth::AuthConfig,
    pub(crate) commands: Commands,
    pub(crate) schedule: Schedule,
    pub(crate) ticks: Ticks,
    #[cfg(feature = "database")]
    pub(crate) migrations: crate::db::Migrations,
    #[cfg(feature = "database")]
    pub(crate) seeders: crate::db::seeders::Seeders,
    /// Runtime application parts registered by framework providers, inserted into `App::parts` during assembly.
    pub(crate) parts: TypeMap,
    /// The builders that packages add, which become services once everything has registered.
    builders: HashMap<TypeId, Builder>,
    /// The crates whose services have been discovered.
    discovered_crates: HashSet<String>,
}

impl Registrar {
    pub(crate) fn new(config: Arc<Config>) -> Self {
        Self {
            views: ViewConfig::new(&config),
            translations: Vec::new(),
            services: Bindings::new(config),
            events: Dispatcher::default(),
            sessions: Drivers::default(),
            features: crate::feature::Drivers::default(),
            cache: crate::cache::Drivers::default(),
            mail: crate::mail::Drivers::default(),
            queue: crate::queue::Drivers::default(),
            workflow: crate::workflow::Drivers::default(),
            social: crate::auth::social::Drivers::default(),
            #[cfg(feature = "search")]
            search: crate::search::Drivers::default(),
            #[cfg(feature = "ai")]
            ai: crate::ai::Drivers::default(),
            routing: Routing::default(),
            middleware: MiddlewareConfig::default(),
            #[cfg(feature = "reverb")]
            reverb: crate::reverb::ReverbConfig::default(),
            logging: LogLayers::default(),
            errors: Errors::default(),
            head: HeadConfig::default(),
            auth: crate::auth::AuthConfig::default(),
            commands: Commands::default(),
            schedule: Schedule::default(),
            ticks: Ticks::default(),
            #[cfg(feature = "database")]
            migrations: crate::db::Migrations::default(),
            #[cfg(feature = "database")]
            seeders: crate::db::seeders::Seeders::default(),
            parts: TypeMap::default(),
            builders: HashMap::new(),
            discovered_crates: HashSet::new(),
        }
    }

    /// Returns the mutable builder of type `T`, creating it with `T::default()` on the first call.
    ///
    /// Packages that other packages or applications extend can use this to collect registrations
    /// during `register` and `with_services`. After all providers and `with_services` callbacks
    /// have run, each builder is bound in the container as a singleton service of type `T`.
    ///
    /// To expose a named method such as `app.health_checks()`, define an extension trait and
    /// implement it for `Registrar`. Call this method from your own provider's `register` hook if
    /// the service must be bound even when nothing registers into it. Registering `T` explicitly
    /// with [`instance`](Self::instance), [`singleton`](Self::singleton), or [`bind`](Self::bind)
    /// replaces the builder.
    ///
    /// ```
    /// #[derive(Default)]
    /// struct HealthChecks(Vec<&'static str>);
    ///
    /// let app = laravel::Application::configure()
    ///     .replace_env(laravel::config::Env::default())
    ///     .with_services(|app| {
    ///         app.builder::<HealthChecks>().0.push("database");
    ///     })
    ///     .create();
    ///
    /// laravel::testing::__run(async {
    ///     assert_eq!(app.resolve::<HealthChecks>().await.0, ["database"]);
    /// });
    /// ```
    pub fn builder<T: Default + Send + Sync + 'static>(&mut self) -> &mut T {
        self.builders
            .entry(TypeId::of::<T>())
            .or_insert_with(|| Builder {
                value: Box::new(T::default()),
                bind: |value, app| {
                    if !app.is_bound::<T>()
                        && let Ok(value) = value.downcast::<T>()
                    {
                        app.instance(*value);
                    }
                },
            })
            .value
            .downcast_mut()
            .unwrap_or_else(|| unreachable!("each builder is stored under its own type's ID"))
    }

    /// Registers each package builder as a service.
    pub(crate) fn bind_builders(&mut self) {
        for (_, builder) in std::mem::take(&mut self.builders) {
            (builder.bind)(builder.value, self);
        }
    }

    /// Register a runtime part to be stored in `App::parts` when the application is assembled.
    pub(crate) fn part<T: Send + Sync + 'static>(&mut self, value: T) -> &mut Self {
        self.parts.insert(value);
        self
    }

    pub(crate) const fn provider(&mut self, provider: Option<&'static str>) {
        self.services.provider = provider;
    }

    pub(crate) fn is_bound<T: ?Sized + 'static>(&self) -> bool {
        self.services.is_bound::<T>()
    }

    /// Returns the application's final configuration, after every config file has run.
    #[must_use]
    pub fn config(&self) -> &Config {
        self.services.config()
    }

    /// Returns the event dispatcher, to register listeners. These listeners register before the
    /// application's discovered listeners and its `with_events` callbacks.
    pub const fn events(&mut self) -> &mut Dispatcher {
        &mut self.events
    }

    /// Returns the session drivers, to register a named session factory. Only the configured
    /// driver's factory runs, when a request first uses the session.
    pub const fn sessions(&mut self) -> &mut Drivers {
        &mut self.sessions
    }

    /// Returns the feature store drivers, to register a named driver. Only the configured driver's
    /// factory runs, when the application boots.
    pub const fn features(&mut self) -> &mut crate::feature::Drivers {
        &mut self.features
    }

    /// Returns the cache drivers, to register a named driver. The driver's factory creates each
    /// store that uses the driver when the store is first used.
    ///
    /// ```
    /// use laravel::{cache::MemoryStore, container::Registrar, foundation::ServiceProvider};
    ///
    /// struct Package;
    ///
    /// impl ServiceProvider for Package {
    ///     fn register(&self, app: &mut Registrar) {
    ///         app.cache().extend("package", |_app, _definition| async { Ok(MemoryStore::default()) });
    ///     }
    /// }
    /// ```
    pub const fn cache(&mut self) -> &mut crate::cache::Drivers {
        &mut self.cache
    }

    /// Returns the search engine drivers, to register a named engine. `SEARCH_ENGINE` set to the
    /// driver's name chooses it, and its factory creates the engine on the first search or sync.
    ///
    /// ```
    /// use laravel::{container::Registrar, foundation::ServiceProvider};
    /// # use laravel::search::{Document, Engine, Hits, Index, Search};
    /// # struct Algolia;
    /// # impl Engine for Algolia {
    /// #   async fn upsert(&self, _: &Index, _: &[Document]) -> laravel::Result<()> { Ok(()) }
    /// #   async fn delete(&self, _: &Index, _: &[serde_json::Value]) -> laravel::Result<()> { Ok(()) }
    /// #   async fn search(&self, _: &Index, _: &Search) -> laravel::Result<Hits> { Ok(Hits::new(Vec::new(), 0)) }
    /// #   async fn flush(&self, _: &Index) -> laravel::Result<()> { Ok(()) }
    /// #   async fn sync_index(&self, _: &Index) -> laravel::Result<()> { Ok(()) }
    /// #   async fn delete_index(&self, _: &str) -> laravel::Result<bool> { Ok(false) }
    /// # }
    ///
    /// struct Package;
    ///
    /// impl ServiceProvider for Package {
    ///     fn register(&self, app: &mut Registrar) {
    ///         app.search().extend("algolia", |_app, _definition| async { Ok(Algolia) });
    ///     }
    /// }
    /// ```
    #[cfg(feature = "search")]
    pub const fn search(&mut self) -> &mut crate::search::Drivers {
        &mut self.search
    }

    /// Returns the AI provider drivers, to register a custom text generation provider.
    #[cfg(feature = "ai")]
    pub const fn ai(&mut self) -> &mut crate::ai::Drivers {
        &mut self.ai
    }

    /// Returns the workflow store drivers, to register a named store that keeps workflow runs. The
    /// driver's factory creates the store when a run first needs it.
    ///
    /// ```
    /// use laravel::container::Registrar;
    /// use laravel::foundation::ServiceProvider;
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
    /// struct DynamoWorkflows;
    ///
    /// impl ServiceProvider for DynamoWorkflows {
    ///     fn register(&self, app: &mut Registrar) {
    ///         app.workflow().extend("dynamodb", |_app, _definition| async { Ok(DynamoStore::default()) });
    ///     }
    /// }
    /// ```
    pub const fn workflow(&mut self) -> &mut crate::workflow::Drivers {
        &mut self.workflow
    }

    /// Returns the mail drivers, to register a named transport. The driver's factory creates the
    /// transport of each mailer that uses the driver on the mailer's first send.
    ///
    /// ```
    /// use laravel::container::Registrar;
    /// use laravel::foundation::ServiceProvider;
    /// use laravel::mail::{Email, SentMessage, Transport};
    ///
    /// struct Postmark;
    ///
    /// impl Transport for Postmark {
    ///     async fn send(&self, _email: &Email) -> laravel::Result<SentMessage> {
    ///         Ok(SentMessage::default())
    ///     }
    /// }
    ///
    /// struct PostmarkProvider;
    ///
    /// impl ServiceProvider for PostmarkProvider {
    ///     fn register(&self, app: &mut Registrar) {
    ///         app.mail().extend("postmark", |_app, _definition| async { Ok(Postmark) });
    ///     }
    /// }
    /// ```
    pub const fn mail(&mut self) -> &mut crate::mail::Drivers {
        &mut self.mail
    }

    /// Returns the social login providers, to register a provider under a name, such as `gitlab`.
    /// Each provider's factory runs once, while the application starts. See
    /// [`Driver`](crate::auth::social::Driver) for writing a provider.
    ///
    /// ```
    /// use laravel::auth::social::{self, Driver, Profile, Tokens};
    /// use laravel::{container::Registrar, foundation::ServiceProvider};
    ///
    /// struct GitLab;
    ///
    /// impl Driver for GitLab {
    ///     fn authorize_url(&self) -> String { "https://gitlab.com/oauth/authorize".into() }
    ///     fn token_url(&self) -> String { "https://gitlab.com/oauth/token".into() }
    ///     fn scopes(&self) -> &[&str] { &["openid", "profile", "email"] }
    ///
    ///     async fn user(&self, tokens: &Tokens<'_>) -> Result<Profile, social::Error> {
    ///         tokens.user_info("https://gitlab.com/oauth/userinfo").await
    ///     }
    /// }
    ///
    /// struct GitLabProvider;
    ///
    /// impl ServiceProvider for GitLabProvider {
    ///     fn register(&self, app: &mut Registrar) {
    ///         app.social().extend("gitlab", |_config| GitLab);
    ///     }
    /// }
    /// ```
    pub const fn social(&mut self) -> &mut crate::auth::social::Drivers {
        &mut self.social
    }

    /// Returns the queue drivers, to register a named driver. The driver's factory creates the
    /// driver of each connection that uses it, when a job is first pushed to the connection or a
    /// worker first works it. See [`Drivers`](crate::queue::Drivers) for writing a driver.
    pub const fn queue(&mut self) -> &mut crate::queue::Drivers {
        &mut self.queue
    }

    /// Returns the routing definition, to register routes and package assets. These register
    /// before the application's routing callbacks.
    pub const fn routing(&mut self) -> &mut Routing {
        &mut self.routing
    }

    /// Returns the middleware configuration. Changes made here apply before the application's
    /// middleware callbacks.
    pub const fn middleware(&mut self) -> &mut MiddlewareConfig {
        &mut self.middleware
    }

    /// Returns the view configuration, to register view engines, namespaces, and shared data.
    /// These register before the application's view callbacks.
    pub const fn views(&mut self) -> &mut ViewConfig {
        &mut self.views
    }

    /// Adds a package's translations: the JSON files, such as `es.json`, of a directory embedded
    /// with [`embed!`](crate::embed!), as in `app.translations(laravel::embed!("lang"))`. The
    /// application's own files in `lang` replace a package's translation of the same text.
    pub fn translations(&mut self, translations: crate::embed::Embedded) -> &mut Self {
        self.translations.push(translations);
        self
    }

    /// Returns the log layers, to register `tracing` layers. These register before the
    /// application's logging callbacks.
    pub const fn logging(&mut self) -> &mut LogLayers {
        &mut self.logging
    }

    /// Returns the error configuration, to register how errors are reported and rendered.
    /// These register before the application's error callbacks.
    pub const fn errors(&mut self) -> &mut Errors {
        &mut self.errors
    }

    /// Returns the head configuration, to set head defaults and error page metadata. The
    /// application's head callbacks run later, so their settings win.
    pub const fn head(&mut self) -> &mut HeadConfig {
        &mut self.head
    }

    /// Returns the console commands, to register commands. These register before the
    /// application's command callbacks.
    ///
    /// ```
    /// use laravel::{console::clap, container::Registrar, foundation::ServiceProvider};
    ///
    /// #[derive(clap::Parser)]
    /// #[command(name = "package:run")]
    /// struct Run;
    ///
    /// #[laravel::console::command]
    /// impl Run {
    ///     async fn handle(self) {}
    /// }
    ///
    /// struct Package;
    ///
    /// impl ServiceProvider for Package {
    ///     fn register(&self, app: &mut Registrar) {
    ///         app.commands().add::<Run>();
    ///     }
    /// }
    /// ```
    pub const fn commands(&mut self) -> &mut Commands {
        &mut self.commands
    }

    /// Returns the schedule, to add scheduled tasks. These come before the application's schedule
    /// callbacks.
    ///
    /// ```
    /// use laravel::{container::Registrar, foundation::ServiceProvider};
    ///
    /// struct Package;
    ///
    /// impl ServiceProvider for Package {
    ///     fn register(&self, app: &mut Registrar) {
    ///         app.schedule().call(|| async {}).name("package:prune").daily();
    ///     }
    /// }
    /// ```
    pub const fn schedule(&mut self) -> &mut Schedule {
        &mut self.schedule
    }

    /// Returns the ticks, to add work that repeats in the server and queue workers. These come before
    /// the application's ticks.
    ///
    /// ```
    /// use laravel::time::ToSpan;
    /// use laravel::{container::Registrar, foundation::ServiceProvider};
    ///
    /// struct Package;
    ///
    /// impl ServiceProvider for Package {
    ///     fn register(&self, app: &mut Registrar) {
    ///         app.ticks().every(30.seconds(), || async {}).name("package:refresh");
    ///     }
    /// }
    /// ```
    pub const fn ticks(&mut self) -> &mut Ticks {
        &mut self.ticks
    }

    /// Returns the migrations, to register a package's migrations. They run with the application's
    /// migrations, in name order. Build them with [`migrations!`](crate::db::migrations!), which embeds them in
    /// the binary:
    ///
    /// ```ignore
    /// laravel::db::migrations!(fn migrations = "database/migrations");
    ///
    /// impl ServiceProvider for BillingServiceProvider {
    ///     fn register(&self, app: &mut Registrar) {
    ///         app.migrations().add(migrations());
    ///     }
    /// }
    /// ```
    #[cfg(feature = "database")]
    pub const fn migrations(&mut self) -> &mut crate::db::Migrations {
        &mut self.migrations
    }

    /// Registers a service that's already built. Everything that resolves `T` shares it.
    ///
    /// ```
    /// use laravel::container::Registrar;
    /// # pub struct Stripe;
    /// # impl Stripe { fn new(key: &str) -> Self { Stripe } }
    ///
    /// fn register(app: &mut Registrar) {
    ///     app.instance(Stripe::new("sk_test_..."));
    /// }
    /// ```
    pub fn instance<T: Send + Sync + 'static>(&mut self, service: T) -> &mut Self {
        self.instance_as(Arc::new(service))
    }

    /// Registers a shared service that's already built under `T`, which may be a trait object.
    ///
    /// The service registers as `T`, not `Arc<T>`, so code resolves `T` or takes `Inject<T>`.
    ///
    /// ```
    /// use std::sync::Arc;
    /// use laravel::{Application, config::Env};
    ///
    /// trait Greeting: Send + Sync {
    ///     fn text(&self) -> &str;
    /// }
    ///
    /// struct Hello;
    ///
    /// impl Greeting for Hello {
    ///     fn text(&self) -> &str {
    ///         "Hello"
    ///     }
    /// }
    ///
    /// let app = Application::configure()
    ///     .replace_env(Env::default())
    ///     .with_services(|app| {
    ///         app.instance_as(Arc::new(Hello) as Arc<dyn Greeting>);
    ///     })
    ///     .create();
    ///
    /// laravel::testing::__run(async {
    ///     assert_eq!(app.resolve::<dyn Greeting>().await.text(), "Hello");
    /// });
    /// ```
    pub fn instance_as<T: ?Sized + Send + Sync + 'static>(&mut self, service: Arc<T>) -> &mut Self {
        self.services.instance_as(service);
        self
    }

    /// Registers a transient service, which an async factory builds anew on every resolution.
    ///
    /// Each resolution runs the factory, even when several run at the same time. The factory runs
    /// in the context that resolves the service, so in a request it sees the request's
    /// [context values](crate::context) and URL. A singleton that depends on a transient service
    /// keeps the instance it received when it was built.
    ///
    /// ```
    /// use std::sync::Arc;
    /// use laravel::{Application, config::Env};
    ///
    /// struct Report;
    ///
    /// let app = Application::configure()
    ///     .replace_env(Env::default())
    ///     .with_services(|services| {
    ///         services.bind(|_| async { Ok(Report) });
    ///     })
    ///     .create();
    ///
    /// laravel::testing::__run(async {
    ///     let first: Arc<Report> = app.resolve::<Report>().await.into();
    ///     let second: Arc<Report> = app.resolve::<Report>().await.into();
    ///
    ///     assert!(!Arc::ptr_eq(&first, &second));
    /// });
    /// ```
    pub fn bind<T, F, Fut>(&mut self, factory: F) -> &mut Self
    where
        T: Send + Sync + 'static,
        F: Fn(Container) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<T>> + Send + 'static,
    {
        self.bind_as(move |app| factory(app).map(|built| built.map(Arc::new)))
    }

    /// Registers a transient service under `T`, which may be a trait object, built by a factory
    /// that returns `Arc<T>`.
    ///
    /// The factory runs on every resolution. It may return an existing handle to share it instead
    /// of building a new instance.
    ///
    /// ```
    /// use std::sync::Arc;
    /// use laravel::container::Registrar;
    ///
    /// trait Reports: Send + Sync {}
    ///
    /// struct Report;
    ///
    /// impl Reports for Report {}
    ///
    /// fn register(app: &mut Registrar) {
    ///     app.bind_as(|_| async { Ok(Arc::new(Report) as Arc<dyn Reports>) });
    /// }
    /// ```
    pub fn bind_as<T, F, Fut>(&mut self, factory: F) -> &mut Self
    where
        T: ?Sized + Send + Sync + 'static,
        F: Fn(Container) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Arc<T>>> + Send + 'static,
    {
        self.factory(factory, Lifetime::Transient)
    }

    /// Registers a singleton, which an async factory builds the first time it's resolved, then
    /// shares.
    ///
    /// The factory resolves the services it depends on from the [`Container`] it receives, in
    /// whatever order they were registered. It runs in a context of its own, not in the request
    /// that first resolves the service. If the factory fails, the next resolution runs it again. A
    /// later registration of the same type, such as the application's own, replaces a package's
    /// service.
    ///
    /// ```
    /// use laravel::container::Registrar;
    /// # pub struct StripeConfig { key: String }
    /// # pub struct Stripe;
    /// # impl Stripe { fn new(key: &str) -> Self { Stripe } }
    ///
    /// fn register(app: &mut Registrar) {
    ///     app.singleton(async |app| {
    ///         let key = &app.config().section::<StripeConfig>().key;
    ///
    ///         Ok(Stripe::new(key))
    ///     });
    /// }
    /// ```
    pub fn singleton<T, F, Fut>(&mut self, factory: F) -> &mut Self
    where
        T: Send + Sync + 'static,
        F: Fn(Container) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<T>> + Send + 'static,
    {
        self.singleton_as(move |app| factory(app).map(|built| built.map(Arc::new)))
    }

    /// Registers a singleton under `T`, which may be a trait object, built by a factory that
    /// returns `Arc<T>`.
    ///
    /// The factory may resolve a concrete singleton and return its handle as a trait object, so
    /// both share one instance. A trait object must be `Send + Sync + 'static`.
    ///
    /// ```
    /// use std::sync::Arc;
    /// use laravel::testing::MakesHttpRequests;
    /// use laravel::{Application, config::Env, container::Inject};
    ///
    /// trait Greeting: Send + Sync {
    ///     fn text(&self) -> &str;
    /// }
    ///
    /// struct Hello;
    ///
    /// impl Greeting for Hello {
    ///     fn text(&self) -> &str {
    ///         "Hello"
    ///     }
    /// }
    ///
    /// let app = Application::configure()
    ///     .replace_env(Env::default())
    ///     .with_services(|app| {
    ///         app.singleton(|_| async { Ok(Hello) });
    ///         app.singleton_as(|app| async move { Ok(app.resolve::<Hello>().await? as Arc<dyn Greeting>) });
    ///     })
    ///     .with_routing(|routing, _| {
    ///         routing.routes(|route| {
    ///             route.get("/", |greeting: Inject<dyn Greeting>| async move { greeting.text().to_owned() });
    ///         });
    ///     })
    ///     .create();
    ///
    /// laravel::testing::__run(async {
    ///     app.get("/").await.assert_see("Hello");
    /// });
    /// ```
    pub fn singleton_as<T, F, Fut>(&mut self, factory: F) -> &mut Self
    where
        T: ?Sized + Send + Sync + 'static,
        F: Fn(Container) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Arc<T>>> + Send + 'static,
    {
        self.factory(factory, Lifetime::Singleton)
    }

    fn factory<T, F, Fut>(&mut self, factory: F, lifetime: Lifetime) -> &mut Self
    where
        T: ?Sized + Send + Sync + 'static,
        F: Fn(Container) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Arc<T>>> + Send + 'static,
    {
        self.services.factory(factory, lifetime);
        self
    }

    /// Discovers and registers a crate's [`#[singleton]`](macro@super::singleton) and
    /// [`#[bind]`](macro@super::bind) services, [`#[listener]`](crate::event::listener) functions,
    /// [command functions](macro@crate::console::command), and
    /// [`#[schedule::tasks]`](macro@crate::schedule::tasks) functions.
    ///
    /// It leaves out the crate's [`#[seeder]`](macro@crate::db::seeder) functions. Only the
    /// application discovers seeders, with
    /// [`with_seeders`](crate::foundation::ApplicationBuilder::with_seeders).
    ///
    /// Applications discover the `app` crate automatically. They register its services after
    /// providers register theirs and before `with_services` callbacks, and register its listeners
    /// as [`Dispatcher::discover`] describes. To opt in another crate, pass
    /// `env!("CARGO_CRATE_NAME")` from a package's provider, or from an application with a custom
    /// library name. Discovering a crate again does nothing. If two of a crate's services register
    /// under the same type, the application doesn't start, and the startup error names both.
    ///
    /// ```
    /// use laravel::{container::Registrar, foundation::ServiceProvider};
    ///
    /// struct BillingServiceProvider;
    ///
    /// impl ServiceProvider for BillingServiceProvider {
    ///     fn register(&self, app: &mut Registrar) {
    ///         app.discover(env!("CARGO_CRATE_NAME"));
    ///     }
    /// }
    /// ```
    pub fn discover(&mut self, crate_name: &str) -> &mut Self {
        self.discover_services(crate_name);
        self.events.discover(crate_name);
        self.commands.discover(crate_name);
        self.schedule.discover(crate_name, self.services.config());

        self
    }

    fn discover_services(&mut self, crate_name: &str) {
        if !self.discovered_crates.insert(crate_name.to_owned()) {
            return;
        }

        let mut services: Vec<_> = inventory::iter::<__Registration>
            .into_iter()
            .filter(|service| service.crate_name == crate_name)
            .collect();
        services.sort_unstable_by_key(|service| (service.name)());

        let provider = self.services.provider;
        self.services.discovering = Some(HashMap::new());
        for service in services {
            self.services.provider = Some((service.name)());
            (service.register)(self);
        }
        self.services.discovering = None;
        self.services.provider = provider;
    }

    /// Register a discovered service's factory, returning a handle to add its contracts.
    #[doc(hidden)]
    pub fn __service<T, F, Fut>(&mut self, factory: F, transient: bool) -> __Service<'_, T>
    where
        T: Send + Sync + 'static,
        F: Fn(Container) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<T>> + Send + 'static,
    {
        let lifetime = if transient {
            Lifetime::Transient
        } else {
            Lifetime::Singleton
        };
        self.factory(move |app| factory(app).map(|built| built.map(Arc::new)), lifetime);

        __Service {
            registrar: self,
            lifetime,
            service: PhantomData,
        }
    }
}

/// A package's builder, with how to register it as a service.
struct Builder {
    value: Box<dyn Any + Send + Sync>,
    bind: fn(Box<dyn Any + Send + Sync>, &mut Registrar),
}

impl fmt::Debug for Registrar {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Registrar")
            .field("services", &self.services)
            .finish_non_exhaustive()
    }
}

/// A discovered service's registration, for adding the trait contracts it's also registered under.
#[doc(hidden)]
pub struct __Service<'a, T> {
    registrar: &'a mut Registrar,
    lifetime: Lifetime,
    service: PhantomData<fn() -> T>,
}

impl<T> fmt::Debug for __Service<'_, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("__Service")
            .field("service", &std::any::type_name::<T>())
            .field("lifetime", &self.lifetime)
            .finish_non_exhaustive()
    }
}

impl<T: Send + Sync + 'static> __Service<'_, T> {
    /// Resolve `C` through the service, using the same lifetime.
    #[doc(hidden)]
    pub fn __contract<C: ?Sized + Send + Sync + 'static>(&mut self, coerce: fn(Arc<T>) -> Arc<C>) -> &mut Self {
        self.registrar.factory(
            move |app| async move { Ok(coerce(app.resolve::<T>().await?)) },
            self.lifetime,
        );

        self
    }
}

/// A discovered service: what [`Registrar::discover`] registers for its crate.
#[doc(hidden)]
#[derive(Debug)]
pub struct __Registration {
    pub crate_name: &'static str,
    pub name: fn() -> &'static str,
    pub register: fn(&mut Registrar),
}
inventory::collect!(__Registration);
