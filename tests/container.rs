use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use laravel::Application;
use laravel::config::session::Driver;
use laravel::config::{Config, Env};
use laravel::container::{Container, Inject, Registrar};
use laravel::crypt::{Cipher, Encrypter};
use laravel::foundation::ServiceProvider;
use laravel::http::{HeaderValue, Middleware, Next, Request, Response};
use laravel::testing::{MakesConsoleRequests, MakesHttpRequests};

#[derive(Debug, PartialEq)]
struct Database {
    url: String,
}

#[derive(Debug)]
struct Mailer {
    from: String,
    database: Arc<Database>,
}

struct DatabaseConfig {
    url: String,
}

struct MailerConfig {
    from: String,
}

#[derive(Default)]
struct BootOrder(Mutex<Vec<&'static str>>);

struct DatabaseProvider;

impl ServiceProvider for DatabaseProvider {
    fn config(&self, config: &mut Config, env: &Env) {
        config.set(DatabaseConfig {
            url: env
                .get("DATABASE_URL")
                .unwrap_or_else(|| "sqlite://default.sqlite".to_owned()),
        });
        config.set(MailerConfig {
            from: "hello@example.com".to_owned(),
        });
    }

    fn register(&self, app: &mut Registrar) {
        app.singleton(|app| async move {
            let database = app.resolve::<Database>().await?;

            Ok(Mailer {
                from: app.config().section::<MailerConfig>().from.clone(),
                database,
            })
        });

        app.singleton(|app| async move {
            Ok(Database {
                url: app.config().section::<DatabaseConfig>().url.clone(),
            })
        });

        app.routing().web(|route| {
            route.get("/mailer", mailer);
        });
    }
}

async fn mailer(mailer: Inject<Mailer>) -> String {
    format!("{} via {}", mailer.from, mailer.database.url)
}

fn testing(config: &mut Config, _: &Env) {
    config.app.debug = true;
    config.app.key = Some(Encrypter::generate_key(Cipher::Aes256Cbc));
    config.session.driver = Driver::Memory;
}

fn app(providers: impl FnOnce(&mut laravel::foundation::Providers)) -> Application {
    Application::configure()
        .replace_env(Env::default())
        .with_config(testing)
        .with_providers(providers)
        .create()
}

#[tokio::test]
async fn config_files_replace_a_providers_config_defaults() {
    Application::configure()
        .replace_env(Env::default())
        .with_config(testing)
        .with_providers(|providers| {
            providers.add(DatabaseProvider);
        })
        .with_config(|config, _| {
            config.set(DatabaseConfig {
                url: "postgres://production".to_owned(),
            });
        })
        .create()
        .get("/mailer")
        .await
        .assert_see("via postgres://production");
}

#[tokio::test]
async fn providers_read_their_config_defaults_from_the_environment() {
    Application::configure()
        .replace_env(Env::from_iter([("DATABASE_URL", "mysql://env")]))
        .with_config(testing)
        .with_providers(|providers| {
            providers.add(DatabaseProvider);
        })
        .create()
        .get("/mailer")
        .await
        .assert_see("via mysql://env");
}

struct ReportsConfig {
    enabled: bool,
}

struct Reports;

struct ReportsProvider;

impl ServiceProvider for ReportsProvider {
    fn config(&self, config: &mut Config, _: &Env) {
        config.set(ReportsConfig { enabled: false });
    }

    fn register(&self, app: &mut Registrar) {
        if app.config().section::<ReportsConfig>().enabled {
            app.instance(Reports);
            app.routing().routes(|route| {
                route.get("/reports", |_: Inject<Reports>| async { "reports" });
            });
        }
    }
}

fn reports_app(enabled: bool) -> Application {
    Application::configure()
        .replace_env(Env::default())
        .with_config(testing)
        .with_providers(|providers| {
            providers.add(ReportsProvider);
        })
        .with_config(move |config, _| {
            config.set(ReportsConfig { enabled });
        })
        .create()
}

#[tokio::test]
async fn providers_register_services_and_routes_from_the_final_config() {
    reports_app(true)
        .get("/reports")
        .await
        .assert_ok()
        .assert_see("reports");

    let disabled = reports_app(false);
    disabled.get("/reports").await.assert_not_found();
    assert!(disabled.boot().await.is_ok());
}

struct Counted(Arc<AtomicUsize>);

struct Counter;

impl ServiceProvider for Counted {
    fn register(&self, app: &mut Registrar) {
        let builds = Arc::clone(&self.0);
        app.singleton(move |_| {
            builds.fetch_add(1, Ordering::SeqCst);
            async { Ok(Counter) }
        });

        app.routing().routes(|route| {
            route.get("/counter", |_: Inject<Counter>| async { "counted" });
        });
    }
}

#[tokio::test]
async fn singletons_are_built_once() {
    let builds = Arc::new(AtomicUsize::new(0));
    let app = app(|providers| {
        providers.add(Counted(Arc::clone(&builds)));
    });

    app.get("/counter").await.assert_ok();
    app.get("/counter").await.assert_ok();
    app.clone().get("/counter").await.assert_ok();

    assert_eq!(builds.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn transient_bindings_are_fresh_per_resolution_but_keep_shared_dependencies() {
    struct Operation(usize, Arc<Counter>);
    struct Captured(Arc<Operation>);

    let builds = Arc::new(AtomicUsize::new(0));
    let app = Application::configure()
        .replace_env(Env::default())
        .with_services({
            let builds = Arc::clone(&builds);
            move |services| {
                services.instance(Counter);
                services.bind(move |container| {
                    let id = builds.fetch_add(1, Ordering::SeqCst) + 1;
                    async move {
                        tokio::task::yield_now().await;
                        Ok(Operation(id, container.resolve::<Counter>().await?))
                    }
                });
                services.singleton(|container| async move { Ok(Captured(container.resolve::<Operation>().await?)) });
            }
        })
        .with_routing(|routing, _| {
            routing.routes(|route| {
                route.get("/operation", |first: Inject<Operation>, second: Inject<Operation>| async move {
                    format!("{}:{}", first.0, second.0)
                });
            });
        })
        .create();

    app.boot().await.unwrap();
    assert_eq!(builds.load(Ordering::SeqCst), 0);
    let (first, second) = tokio::join!(app.resolve::<Operation>(), app.resolve::<Operation>());
    assert_eq!((first.0, second.0), (1, 2));
    let first: Arc<Operation> = first.into();
    let cloned = Arc::clone(&first);
    let second: Arc<Operation> = second.into();
    assert!(Arc::ptr_eq(&first, &cloned));
    assert!(!Arc::ptr_eq(&first, &second));
    assert!(Arc::ptr_eq(&first.1, &second.1));
    app.get("/operation").await.assert_see("3:4");
    app.get("/operation").await.assert_see("5:6");
    let captured = app.resolve::<Captured>().await;
    assert_eq!(captured.0.0, 7);
    assert_eq!(app.resolve::<Captured>().await.0.0, 7);
    assert_eq!(app.resolve::<Operation>().await.0, 8);
}

#[tokio::test]
async fn transient_factories_run_in_the_resolving_request_and_singletons_dont() {
    struct Tenant(Option<String>);
    struct SharedTenant(Option<String>);

    let app = Application::configure()
        .replace_env(Env::default())
        .with_services(|services| {
            services.bind(|_| async { Ok(Tenant(laravel::context::get("tenant"))) });
            services.singleton(|_| async { Ok(SharedTenant(laravel::context::get("tenant"))) });
        })
        .with_routing(|routing, _| {
            routing.routes(|route| {
                route.get("/tenant", || async {
                    laravel::context::add("tenant", "acme");
                    let tenant = laravel::resolve::<Tenant>().await?;
                    let shared = laravel::resolve::<SharedTenant>().await?;
                    Ok::<_, laravel::Error>(format!("{:?} {:?}", tenant.0, shared.0))
                });
            });
        })
        .create();

    app.get("/tenant").await.assert_see(r#"Some("acme") None"#);
}

#[tokio::test]
async fn transient_trait_factories_retry_failures_and_do_not_cache_successes() {
    trait Number: Send + Sync {
        fn value(&self) -> usize;
    }
    struct Value(usize);
    impl Number for Value {
        fn value(&self) -> usize {
            self.0
        }
    }

    let attempts = Arc::new(AtomicUsize::new(0));
    let app = Application::configure()
        .replace_env(Env::default())
        .with_services(move |services| {
            services.bind_as(move |_| {
                let attempt = attempts.fetch_add(1, Ordering::SeqCst);
                async move {
                    if attempt == 0 {
                        return Err(laravel::abort_with(500, "not ready"));
                    }
                    Ok(Arc::new(Value(attempt)) as Arc<dyn Number>)
                }
            });
        })
        .create();

    assert!(
        resolve_error::<dyn Number>(&app)
            .await
            .to_string()
            .contains("not ready")
    );
    assert_eq!(app.resolve::<dyn Number>().await.value(), 1);
    assert_eq!(app.resolve::<dyn Number>().await.value(), 2);
}

#[tokio::test]
async fn services_are_built_when_first_resolved_not_at_boot() {
    let builds = Arc::new(AtomicUsize::new(0));
    let app = app(|providers| {
        providers.add(Counted(Arc::clone(&builds)));
    });

    app.boot().await.unwrap();
    app.command("route:list").await.assert_successful();
    assert_eq!(builds.load(Ordering::SeqCst), 0);

    app.get("/counter").await.assert_ok();
    assert_eq!(builds.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn failed_builds_are_reported_and_tried_again() {
    use std::io;

    let (attempts, reports) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let app = Application::configure()
        .replace_env(Env::default())
        .with_config(testing)
        .with_services({
            let attempts = Arc::clone(&attempts);
            move |services| {
                services.singleton(move |_| {
                    let first = attempts.fetch_add(1, Ordering::SeqCst) == 0;
                    async move {
                        if first {
                            return Err(io::Error::new(io::ErrorKind::ConnectionRefused, "database refused").into());
                        }
                        Ok(Database {
                            url: "sqlite://retried.sqlite".to_owned(),
                        })
                    }
                });
            }
        })
        .with_errors({
            let reports = Arc::clone(&reports);
            move |errors, _| {
                errors.report::<io::Error>(move |_| {
                    reports.fetch_add(1, Ordering::SeqCst);
                });
            }
        })
        .with_routing(|routing, _| {
            routing.routes(|route| {
                route.get(
                    "/database",
                    |database: Inject<Database>| async move { database.url.clone() },
                );
            });
        })
        .create();

    app.get("/database")
        .header("accept", "application/json")
        .await
        .assert_internal_server_error()
        .assert_see("building `core::container::Database`, registered by the application, failed")
        .assert_see("database refused");
    assert_eq!(reports.load(Ordering::SeqCst), 1);

    app.get("/database")
        .await
        .assert_ok()
        .assert_see("sqlite://retried.sqlite");
    app.get("/database").await.assert_ok();
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn failed_builds_keep_the_errors_status_and_headers() {
    #[derive(Debug, thiserror::Error, laravel::errors::Status)]
    #[error("the payment provider is down")]
    #[status(503)]
    struct ProviderDown;

    #[derive(Debug, thiserror::Error)]
    #[error("the search cluster is down")]
    struct SearchDown;

    struct Payments;
    struct Search;
    struct Throttled;

    let app = Application::configure()
        .replace_env(Env::default())
        .with_services(|services| {
            services.singleton(|_| async { Err::<Payments, _>(ProviderDown.into()) });
            services.singleton(|_| async { Err::<Search, _>(SearchDown.into()) });
            services.singleton(|_| async { Err::<Throttled, _>(laravel::abort(503).with_header("retry-after", "30")) });
        })
        .with_errors(|errors, _| {
            errors.status::<SearchDown>(503);
        })
        .with_routing(|routing, _| {
            routing.routes(|route| {
                route.get("/payments", |_: Inject<Payments>| async { "paid" });
                route.get("/search", |_: Inject<Search>| async { "found" });
                route.get("/throttled", |_: Inject<Throttled>| async { "ok" });
                route.get("/resolved", || async {
                    laravel::resolve::<Search>().await?;
                    Ok::<_, laravel::Error>("found")
                });
            });
        })
        .create();

    app.get("/payments").await.assert_status(503);
    app.get("/search").await.assert_status(503);
    app.get("/resolved").await.assert_status(503);
    app.get("/throttled")
        .await
        .assert_status(503)
        .assert_header("retry-after", "30");
}

#[tokio::test]
async fn boot_failures_are_server_errors_whatever_the_errors_status() {
    let app = Application::configure()
        .replace_env(Env::default())
        .booted(|_| async { Err::<(), _>(laravel::abort(429).with_header("retry-after", "30")) })
        .create();

    assert_eq!(app.boot().await.unwrap_err().status(), 500);
    let request = http::Request::get("/")
        .header("host", "localhost")
        .body(laravel::axum::body::Body::empty())
        .unwrap();
    let response = tower::ServiceExt::oneshot(app.into_router(), request).await.unwrap();
    assert_eq!(response.status(), 500);
    assert!(response.headers().get("retry-after").is_none());
}

#[tokio::test]
async fn swapped_services_replace_registered_ones_from_then_on() {
    let app = app(|providers| {
        providers.add(DatabaseProvider);
    });

    let fake = app.swap(Database {
        url: "sqlite://fake.sqlite".to_owned(),
    });

    app.get("/mailer")
        .await
        .assert_see("hello@example.com via sqlite://fake.sqlite");
    let resolved = app.resolve::<Database>().await;
    assert!(std::ptr::eq(&*fake, &*resolved));
    assert!(Arc::ptr_eq(&fake, &app.resolve::<Mailer>().await.database));
}

#[tokio::test]
async fn services_built_before_a_swap_keep_what_they_were_built_with() {
    let app = app(|providers| {
        providers.add(DatabaseProvider);
    });
    app.get("/mailer").await.assert_see("via sqlite://default.sqlite");

    app.swap(Database {
        url: "sqlite://fake.sqlite".to_owned(),
    });

    app.get("/mailer").await.assert_see("via sqlite://default.sqlite");
    assert_eq!(app.resolve::<Database>().await.url, "sqlite://fake.sqlite");
}

#[tokio::test]
async fn trait_contracts_and_unregistered_services_can_be_swapped() {
    let app = Application::configure()
        .replace_env(Env::default())
        .with_config(testing)
        .with_services(|services| {
            services.singleton_as(|_| async {
                Err::<Arc<dyn SequenceStore>, _>(anyhow::anyhow!("the real store must not be built").into())
            });
        })
        .with_routing(|routing, _| {
            routing.routes(|route| {
                route.get(
                    "/next",
                    |store: Inject<dyn SequenceStore>, reports: Inject<Reports>| async move {
                        let _ = reports;
                        store.next().to_string()
                    },
                );
            });
        })
        .create();

    let fake = Arc::new(AtomicSequence(AtomicUsize::new(41)));
    app.swap_as(Arc::clone(&fake) as Arc<dyn SequenceStore>)
        .swap_as(Arc::new(Reports));

    app.get("/next").await.assert_ok().assert_see("41");
    assert_eq!(fake.0.load(Ordering::SeqCst), 42);
}

#[tokio::test]
async fn services_that_keep_their_resolver_let_go_of_the_other_services() {
    use std::sync::atomic::AtomicBool;

    struct KeepsContainer(
        #[expect(dead_code, reason = "kept, as a careless service might")] laravel::container::Container,
    );
    struct Tracked(Arc<AtomicBool>);
    impl Drop for Tracked {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    let dropped = Arc::new(AtomicBool::new(false));
    let app = Application::configure()
        .replace_env(Env::default())
        .with_services({
            let dropped = Arc::clone(&dropped);
            move |services| {
                services.instance(Tracked(dropped));
                services.singleton(|container| async move { Ok(KeepsContainer(container)) });
            }
        })
        .create();
    app.resolve::<KeepsContainer>().await;

    drop(app);

    assert!(dropped.load(Ordering::SeqCst));
}

#[tokio::test]
#[should_panic(expected = "there's no `core::container::Database` service")]
async fn the_application_names_a_missing_service() {
    app(|_| {}).resolve::<Database>().await;
}

#[tokio::test]
#[should_panic(expected = "the database can't be reached: connection refused")]
async fn the_application_names_why_a_service_failed_to_build() {
    use anyhow::Context;

    let app = Application::configure()
        .replace_env(Env::default())
        .with_services(|app| {
            app.singleton(|_| async {
                Err::<Database, _>(std::io::Error::other("connection refused"))
                    .context("the database can't be reached")
                    .map_err(laravel::Error::from)
            });
        })
        .create();

    app.resolve::<Database>().await;
}

#[tokio::test]
async fn every_resolution_path_shares_the_same_service() {
    struct Visits(AtomicUsize);
    struct DashboardVisits(Arc<Visits>);

    let app = Application::configure()
        .replace_env(Env::default())
        .with_config(testing)
        .with_services(|app| {
            app.singleton(|container| async move {
                let (first, second) = tokio::join!(container.resolve::<Visits>(), container.resolve::<Visits>());
                let first = first?;
                assert!(Arc::ptr_eq(&first, &second?));
                Ok(DashboardVisits(first))
            });
            app.instance(Visits(AtomicUsize::new(0)));
        })
        .booted(|app| async move {
            assert!(app.resolve::<Database>().await.is_err());
            let visits = app.resolve::<Visits>().await?;
            assert!(Arc::ptr_eq(&visits, &app.resolve::<Visits>().await?));
            assert!(Arc::ptr_eq(&visits, &app.resolve::<DashboardVisits>().await?.0));
            visits.0.store(10, Ordering::SeqCst);
            assert_eq!(app.resolve::<Visits>().await?.0.load(Ordering::SeqCst), 10);
            Ok(())
        })
        .with_routing(|routing, _| {
            routing.routes(|route| {
                route.get(
                    "/visits",
                    |visits: Inject<Visits>, dashboard: Inject<DashboardVisits>| async move {
                        assert!(std::ptr::eq(&*visits, dashboard.0.as_ref()));
                        let resolved = laravel::resolve::<Visits>().await.unwrap();
                        assert!(std::ptr::eq(&*visits, &*resolved));
                        visits.0.fetch_add(1, Ordering::SeqCst);
                        laravel::resolve::<Visits>()
                            .await
                            .unwrap()
                            .0
                            .load(Ordering::SeqCst)
                            .to_string()
                    },
                );
            });
        })
        .create();

    let visits = app.resolve::<Visits>().await;
    assert_eq!(visits.0.fetch_add(1, Ordering::SeqCst), 10);

    let cloned = visits.clone();
    tokio::spawn(async move { cloned.0.fetch_add(1, Ordering::SeqCst) })
        .await
        .unwrap();

    let scoped = app.scope(async || laravel::resolve::<Visits>().await.unwrap()).await;
    assert_eq!(scoped.0.fetch_add(1, Ordering::SeqCst), 12);

    app.get("/visits").await.assert_ok().assert_see("14");
    assert_eq!(visits.0.load(Ordering::SeqCst), 14);
}

#[tokio::test]
async fn factories_keep_the_same_non_clone_service_with_final_configuration() {
    struct Checkout(Arc<Mailer>);

    let app = Application::configure()
        .replace_env(Env::default())
        .with_config(testing)
        .with_providers(|providers| {
            providers.add(DatabaseProvider).add(AppProvider);
        })
        .with_config(|config, _| {
            config.set(MailerConfig {
                from: "receipts@example.com".to_owned(),
            });
        })
        .with_services(|services| {
            services.singleton(|container| async move { Ok(Checkout(container.resolve::<Mailer>().await?)) });
        })
        .booted(|services| async move {
            let mailer = services.resolve::<Mailer>().await?;
            assert!(Arc::ptr_eq(&mailer, &services.resolve::<Checkout>().await?.0));
            assert_eq!(mailer.from, "receipts@example.com");
            Ok(())
        })
        .create();

    let checkout = app.resolve::<Checkout>().await;
    let mailer = app.resolve::<Mailer>().await;
    assert!(std::ptr::eq(checkout.0.as_ref(), &*mailer));
    assert!(std::ptr::eq(
        mailer.database.as_ref(),
        &*app.resolve::<Database>().await
    ));
    let scoped = app.scope(async || laravel::resolve::<Checkout>().await.unwrap()).await;
    assert!(Arc::ptr_eq(&checkout.0, &scoped.0));
    app.get("/mailer")
        .await
        .assert_see("receipts@example.com via sqlite://app.sqlite");
}

struct AppProvider;

impl ServiceProvider for AppProvider {
    fn config(&self, config: &mut Config, _: &Env) {
        config.set(MailerConfig {
            from: "taylor@laravel.com".to_owned(),
        });
    }

    fn register(&self, app: &mut Registrar) {
        app.instance(Database {
            url: "sqlite://app.sqlite".to_owned(),
        });
        app.instance(BootOrder::default());
    }

    async fn boot(&self, app: &Container) -> laravel::Result<()> {
        app.resolve::<BootOrder>().await?.0.lock().unwrap().push("provider");
        Ok(())
    }
}

#[tokio::test]
async fn the_applications_services_replace_every_providers() {
    Application::configure()
        .replace_env(Env::default())
        .with_config(testing)
        .with_services(|app| {
            app.instance(Database {
                url: "sqlite://inline.sqlite".to_owned(),
            });
        })
        .with_providers(|providers| {
            providers.add(DatabaseProvider);
        })
        .create()
        .get("/mailer")
        .await
        .assert_see("via sqlite://inline.sqlite");
}

trait SequenceStore: Send + Sync {
    fn next(&self) -> usize;
}

#[derive(Default)]
struct AtomicSequence(AtomicUsize);

impl SequenceStore for AtomicSequence {
    fn next(&self) -> usize {
        self.0.fetch_add(1, Ordering::SeqCst)
    }
}

struct SequenceReader(Arc<dyn SequenceStore>);

#[tokio::test]
async fn trait_bindings_use_application_overrides_and_share_the_concrete_singleton() {
    struct SequenceProvider;
    impl ServiceProvider for SequenceProvider {
        fn register(&self, app: &mut Registrar) {
            app.singleton(|app| async move { Ok(SequenceReader(app.resolve::<dyn SequenceStore>().await?)) });
            app.singleton_as(|_| async {
                Err::<Arc<dyn SequenceStore>, _>(anyhow::anyhow!("the replaced factory must not run").into())
            });
        }
    }

    let builds = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&builds);
    let app = Application::configure()
        .replace_env(Env::default())
        .with_config(testing)
        .with_services(move |app| {
            app.singleton_as(|app| async move { Ok(app.resolve::<AtomicSequence>().await? as Arc<dyn SequenceStore>) });
            app.singleton(move |_| {
                counter.fetch_add(1, Ordering::SeqCst);
                async { Ok(AtomicSequence::default()) }
            });
        })
        .with_providers(|providers| {
            providers.add(SequenceProvider);
        })
        .booted(|app| async move {
            let store = app.resolve::<dyn SequenceStore>().await?;
            let concrete = app.resolve::<AtomicSequence>().await? as Arc<dyn SequenceStore>;
            assert!(Arc::ptr_eq(&store, &concrete));
            assert!(app.resolve::<Arc<dyn SequenceStore>>().await.is_err());
            assert!(app.resolve::<Box<dyn SequenceStore>>().await.is_err());
            Ok(())
        })
        .with_routing(|routing, _| {
            routing.routes(|route| {
                route.get(
                    "/sequence",
                    |store: Inject<dyn SequenceStore>, reader: Inject<SequenceReader>| async move {
                        let copy = store.clone();
                        assert!(std::ptr::addr_eq(&*store, &*copy));
                        assert!(std::ptr::addr_eq(&*store, &*reader.0));
                        format!(
                            "{}/{}/{}",
                            store.next(),
                            reader.0.next(),
                            laravel::resolve::<dyn SequenceStore>().await.unwrap().next()
                        )
                    },
                );
            });
        })
        .create();

    app.get("/sequence").await.assert_ok().assert_see("0/1/2");
    app.get("/sequence").await.assert_ok().assert_see("3/4/5");
    assert_eq!(app.resolve::<dyn SequenceStore>().await.next(), 6);
    assert_eq!(builds.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn shared_trait_instances_are_injected_into_commands_listeners_and_scheduled_callbacks() {
    use laravel::console::{Console, clap};
    use laravel::event::{self, Event};

    #[derive(clap::Parser)]
    #[command(name = "sequence:next")]
    struct NextSequence;

    #[laravel::console::command]
    impl NextSequence {
        async fn handle(self, store: Inject<dyn SequenceStore>, console: &mut Console) -> laravel::Result<()> {
            console.line(store.next().to_string());
            Ok(())
        }
    }

    struct Advanced;
    #[laravel::event::listener]
    async fn advance(_: Event<Advanced>, store: Inject<dyn SequenceStore>) {
        store.next();
    }

    let store = Arc::new(AtomicSequence::default());
    let registered = Arc::clone(&store);
    let app = Application::configure()
        .replace_env(Env::default())
        .with_services(move |app| {
            app.instance(Arc::clone(&registered));
            app.instance_as(registered as Arc<dyn SequenceStore>);
            app.instance(Box::new(AtomicSequence(AtomicUsize::new(100))) as Box<dyn SequenceStore>);
        })
        .with_commands(|commands, _| {
            commands.add::<NextSequence>();
        })
        .with_events(|events, _| {
            events.listen(advance);
        })
        .with_schedule(|schedule, _| {
            schedule
                .call(|store: Inject<dyn SequenceStore>| async move {
                    store.next();
                })
                .name("sequence:advance");
        })
        .create();

    app.command("sequence:next")
        .await
        .assert_successful()
        .assert_output_contains("0");
    app.scope(async || event::dispatch(Advanced).await).await.unwrap();
    app.command("schedule:run").await.assert_successful();
    app.command("sequence:next")
        .await
        .assert_successful()
        .assert_output_contains("3");
    assert_eq!(store.next(), 4);
    let resolved = app.resolve::<Arc<AtomicSequence>>().await;
    assert!(Arc::ptr_eq(&store, &resolved));
    assert_eq!(app.resolve::<Box<dyn SequenceStore>>().await.next(), 100);
}

#[tokio::test]
async fn trait_contracts_are_injected_into_middleware_functions() {
    #[laravel::http::middleware]
    async fn number(store: Inject<dyn SequenceStore>, request: Request, next: Next) -> Response {
        let number = store.next();
        let mut response = next.run(request).await;
        response.headers_mut().insert("x-sequence", HeaderValue::from(number));
        response
    }

    let app = Application::configure()
        .replace_env(Env::default())
        .with_services(|app| {
            app.instance_as(Arc::new(AtomicSequence(AtomicUsize::new(7))) as Arc<dyn SequenceStore>);
        })
        .with_routing(|routing, _| {
            routing.routes(|route| {
                route.get("/", || async { "ok" }).middleware(number);
            });
        })
        .create();

    app.get("/").await.assert_ok().assert_header("x-sequence", "7");
    app.get("/").await.assert_ok().assert_header("x-sequence", "8");
}

#[tokio::test]
async fn trait_factory_failures_preserve_their_error_type_and_contract_name() {
    let app = Application::configure()
        .replace_env(Env::default())
        .with_services(|app| {
            app.singleton_as(|_| async {
                Err::<Arc<dyn SequenceStore>, _>(std::io::Error::other("store unavailable").into())
            });
        })
        .create();

    for _ in 0..2 {
        let error = resolve_error::<dyn SequenceStore>(&app).await;
        assert!(error.is::<std::io::Error>());
        assert!(error.to_string().contains(std::any::type_name::<dyn SequenceStore>()));
        assert!(error.to_string().contains("store unavailable"));
    }
}

#[tokio::test]
async fn async_trait_contracts_are_injected_into_http_handlers() {
    #[async_trait::async_trait]
    trait CacheStore: Send + Sync {
        async fn get(&self, key: &str) -> Option<String>;
    }

    struct MemoryCache;

    #[async_trait::async_trait]
    impl CacheStore for MemoryCache {
        async fn get(&self, key: &str) -> Option<String> {
            tokio::task::yield_now().await;
            (key == "greeting").then(|| "Hello from the cache".to_owned())
        }
    }

    let app = Application::configure()
        .replace_env(Env::default())
        .with_config(testing)
        .with_services(|app| {
            app.singleton_as(|_| async { Ok(Arc::new(MemoryCache) as Arc<dyn CacheStore>) });
        })
        .with_routing(|routing, _| {
            routing.routes(|route| {
                route.get(
                    "/cache/{key}",
                    |cache: Inject<dyn CacheStore>, request: Request| async move {
                        let key = request.route("key").unwrap().to_owned();
                        cache.get(&key).await.unwrap_or_else(|| "Missing".to_owned())
                    },
                );
            });
        })
        .create();

    app.get("/cache/greeting")
        .await
        .assert_ok()
        .assert_see("Hello from the cache");
    app.get("/cache/unknown").await.assert_ok().assert_see("Missing");
}

#[tokio::test]
async fn the_application_boots_after_every_provider_in_order() {
    let app = Application::configure()
        .replace_env(Env::default())
        .with_config(testing)
        .booted(|app| async move {
            app.resolve::<BootOrder>().await?.0.lock().unwrap().push("first");
            Ok(())
        })
        .with_providers(|providers| {
            providers.add(DatabaseProvider).add(AppProvider);
        })
        .booted(|app| async move {
            app.resolve::<BootOrder>().await?.0.lock().unwrap().push("second");
            Ok(())
        })
        .create();
    app.get("/mailer").await.assert_see("taylor@laravel.com via");
    assert_eq!(
        *app.resolve::<BootOrder>().await.0.lock().unwrap(),
        ["provider", "first", "second"]
    );
}

#[tokio::test]
async fn the_applications_failing_boot_fails_the_boot() {
    let app = Application::configure()
        .replace_env(Env::default())
        .with_config(testing)
        .booted(|_| async move {
            let seats: u32 = "unlimited".parse()?;
            assert!(seats > 0);

            Ok(())
        })
        .create();

    let error = app.boot().await.expect_err("booting should fail").to_string();
    assert!(
        error.contains("booting the application failed: invalid digit found in string"),
        "{error}"
    );
}

struct NeedsDatabase;

impl ServiceProvider for NeedsDatabase {
    fn register(&self, app: &mut Registrar) {
        app.singleton(|app| async move {
            let database = app.resolve::<Database>().await?;
            Ok(Mailer {
                from: String::new(),
                database,
            })
        });
    }
}

async fn resolve_error<T: ?Sized + Send + Sync + 'static>(app: &Application) -> laravel::Error {
    app.scope(async || laravel::resolve::<T>().await.map(drop))
        .await
        .expect_err("resolving should fail")
}

#[tokio::test]
async fn missing_dependencies_fail_their_resolution() {
    let app = app(|providers| {
        providers.add(NeedsDatabase);
    });

    app.boot().await.unwrap();
    let error = resolve_error::<Mailer>(&app).await.to_string();

    assert!(
        error.contains("there's no `core::container::Database` service, which `core::container::Mailer` needs"),
        "{error}"
    );
    assert!(
        error.contains("registered by `core::container::NeedsDatabase`"),
        "{error}"
    );
}

struct A;
struct B;

#[tokio::test]
async fn transient_and_mixed_dependency_cycles_fail_without_hanging() {
    for (a_transient, b_transient) in [(true, true), (true, false), (false, true)] {
        let app = Application::configure()
            .replace_env(Env::default())
            .with_services(move |services| {
                let a = |container: laravel::container::Container| async move {
                    container.resolve::<B>().await?;
                    Ok(A)
                };
                let b = |container: laravel::container::Container| async move {
                    container.resolve::<A>().await?;
                    Ok(B)
                };
                if a_transient {
                    services.bind(a);
                } else {
                    services.singleton(a);
                }
                if b_transient {
                    services.bind(b);
                } else {
                    services.singleton(b);
                }
            })
            .create();

        let error = tokio::time::timeout(std::time::Duration::from_secs(5), resolve_error::<A>(&app))
            .await
            .expect("the cycle must fail rather than hang")
            .to_string();
        assert!(error.contains("depends on itself"), "{error}");
    }
}

#[tokio::test]
async fn independent_transient_builds_across_a_singleton_are_not_cycles() {
    let builds = Arc::new(AtomicUsize::new(0));
    let app = Application::configure()
        .replace_env(Env::default())
        .with_services({
            let builds = Arc::clone(&builds);
            move |services| {
                services.bind(move |container| {
                    let build = builds.fetch_add(1, Ordering::SeqCst);
                    async move {
                        if build == 0 {
                            container.resolve::<B>().await?;
                        }
                        Ok(A)
                    }
                });
                services.singleton(|container| async move {
                    let (first, second) = tokio::try_join!(container.resolve::<A>(), container.resolve::<A>())?;
                    assert!(!Arc::ptr_eq(&first, &second));
                    Ok(B)
                });
            }
        })
        .create();

    app.resolve::<A>().await;
    assert_eq!(builds.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn cancelled_transients_retire_their_resolvers_without_cancelling_shared_dependencies() {
    use laravel::container::Container;
    use tokio::sync::Notify;

    struct Pending;
    let (entered, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let escaped = Arc::new(Mutex::new(None::<Container>));
    let builds = Arc::new(AtomicUsize::new(0));
    let app = Application::configure()
        .replace_env(Env::default())
        .with_services({
            let (entered, release, builds, escaped) = (
                Arc::clone(&entered),
                Arc::clone(&release),
                Arc::clone(&builds),
                Arc::clone(&escaped),
            );
            move |services| {
                services.bind(move |container| {
                    *escaped.lock().unwrap() = Some(container.clone());
                    async move {
                        container.resolve::<Pending>().await?;
                        Ok(A)
                    }
                });
                services.singleton(move |_| {
                    builds.fetch_add(1, Ordering::SeqCst);
                    let (entered, release) = (Arc::clone(&entered), Arc::clone(&release));
                    async move {
                        entered.notify_one();
                        release.notified().await;
                        Ok(Pending)
                    }
                });
            }
        })
        .create();

    tokio::select! {
        _ = app.resolve::<A>() => panic!("the dependency is still waiting"),
        () = entered.notified() => {}
    }
    release.notify_one();
    let container = escaped.lock().unwrap().take().unwrap();
    container.resolve::<A>().await.unwrap();
    assert_eq!(builds.load(Ordering::SeqCst), 1);
    let another = escaped.lock().unwrap().take().unwrap();
    another.resolve::<A>().await.unwrap();
}

struct Cycle;

impl ServiceProvider for Cycle {
    fn register(&self, app: &mut Registrar) {
        app.singleton(|app| async move {
            app.resolve::<B>().await?;
            Ok(A)
        });
        app.singleton(|app| async move {
            app.resolve::<A>().await?;
            Ok(B)
        });
    }
}

#[tokio::test]
async fn cycles_fail_their_resolution() {
    let app = app(|providers| {
        providers.add(Cycle);
    });

    let error = resolve_error::<A>(&app).await.to_string();

    assert!(
        error.contains(
            "`core::container::A` depends on itself: core::container::A → core::container::B → core::container::A"
        ),
        "{error}"
    );
}

struct Pool;
struct Exports;
struct Notifier;
struct Dashboard;

struct Diamond(Arc<AtomicUsize>);

impl ServiceProvider for Diamond {
    fn register(&self, app: &mut Registrar) {
        let built = Arc::clone(&self.0);
        app.singleton(|app| async move {
            let (exports, notifier) = tokio::join!(app.resolve::<Exports>(), app.resolve::<Notifier>());
            exports?;
            notifier?;
            Ok(Dashboard)
        });
        app.singleton(|app| async move {
            app.resolve::<Pool>().await?;
            Ok(Exports)
        });
        app.singleton(|app| async move {
            app.resolve::<Pool>().await?;
            Ok(Notifier)
        });
        app.singleton(move |_| {
            built.fetch_add(1, Ordering::SeqCst);
            async {
                tokio::task::yield_now().await;
                Ok(Pool)
            }
        });
    }
}

#[tokio::test]
async fn services_resolved_at_once_share_their_dependencies() {
    let built = Arc::new(AtomicUsize::new(0));
    let provider = Diamond(Arc::clone(&built));

    app(|providers| {
        providers.add(provider);
    })
    .resolve::<Dashboard>()
    .await;

    assert_eq!(built.load(Ordering::SeqCst), 1);
}

struct ConcurrentCycle;

impl ServiceProvider for ConcurrentCycle {
    fn register(&self, app: &mut Registrar) {
        app.singleton(|app| async move {
            let (a, b) = tokio::join!(app.resolve::<A>(), app.resolve::<B>());
            a?;
            b?;
            Ok(Dashboard)
        });
        app.singleton(|app| async move {
            tokio::task::yield_now().await;
            app.resolve::<B>().await?;
            Ok(A)
        });
        app.singleton(|app| async move {
            tokio::task::yield_now().await;
            app.resolve::<A>().await?;
            Ok(B)
        });
    }
}

#[tokio::test]
async fn cycles_through_services_resolved_at_once_fail_their_resolution() {
    let app = app(|providers| {
        providers.add(ConcurrentCycle);
    });

    let error = tokio::time::timeout(std::time::Duration::from_secs(5), resolve_error::<Dashboard>(&app))
        .await
        .expect("the cycle is found, rather than waited on forever")
        .to_string();

    assert!(error.contains("depends on itself"), "{error}");
}

#[tokio::test]
async fn a_build_that_stops_being_awaited_still_finishes_once() {
    use tokio::sync::Notify;

    let (entered, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let builds = Arc::new(AtomicUsize::new(0));
    let app = Application::configure()
        .replace_env(Env::default())
        .with_services({
            let (entered, release, builds) = (Arc::clone(&entered), Arc::clone(&release), Arc::clone(&builds));
            move |services| {
                services.singleton(move |_| {
                    builds.fetch_add(1, Ordering::SeqCst);
                    let (entered, release) = (Arc::clone(&entered), Arc::clone(&release));
                    async move {
                        entered.notify_one();
                        release.notified().await;
                        Ok(Pool)
                    }
                });
            }
        })
        .create();

    tokio::select! {
        _ = app.resolve::<Pool>() => panic!("the factory is still waiting"),
        () = entered.notified() => {}
    }
    release.notify_one();

    app.resolve::<Pool>().await;
    assert_eq!(builds.load(Ordering::SeqCst), 1);
}

struct Flusher {
    flush: Arc<tokio::sync::Notify>,
    worker: Mutex<Option<tokio::task::JoinHandle<laravel::Result<()>>>>,
}

#[tokio::test]
async fn tasks_a_factory_spawns_resolve_services_after_the_build() {
    let app = Application::configure()
        .replace_env(Env::default())
        .with_services(|services| {
            services.singleton(|_| async { Ok(Pool) });
            services.singleton(|_| async {
                let flush = Arc::new(tokio::sync::Notify::new());
                let worker = laravel::task::spawn({
                    let flush = Arc::clone(&flush);
                    async move {
                        flush.notified().await;
                        laravel::resolve::<Pool>().await.map(drop)
                    }
                });
                Ok(Flusher {
                    flush,
                    worker: Mutex::new(Some(worker)),
                })
            });
        })
        .create();

    let flusher = app.resolve::<Flusher>().await;
    flusher.flush.notify_one();
    let worker = flusher.worker.lock().unwrap().take().expect("a worker");

    worker
        .await
        .unwrap()
        .expect("the worker resolves a service once the build is done");
}

#[tokio::test]
async fn tasks_a_factory_awaits_resolve_built_services() {
    let app = Application::configure()
        .replace_env(Env::default())
        .with_services(|services| {
            services.instance(Pool);
            services.singleton(|_| async {
                laravel::task::spawn(async { laravel::resolve::<Pool>().await.map(drop) })
                    .await
                    .unwrap()?;
                Ok(Exports)
            });
        })
        .create();

    let resolved = app.scope(async || laravel::resolve::<Exports>().await.map(drop)).await;

    resolved.expect("the factory's task resolves the instance");
}

#[tokio::test]
async fn factories_that_resolve_their_own_service_fail_without_hanging() {
    let app = Application::configure()
        .replace_env(Env::default())
        .with_services(|services| {
            services.singleton(|_| async {
                laravel::resolve::<Pool>().await?;
                Ok(Pool)
            });
        })
        .create();

    let resolved = tokio::time::timeout(Duration::from_secs(5), resolve_error::<Pool>(&app)).await;

    let error = resolved.expect("the cycle fails rather than hangs").to_string();
    assert!(error.contains("`core::container::Pool` depends on itself"), "{error}");
}

#[tokio::test]
#[should_panic(
    expected = "`laravel::resolve()` can only be used inside the application: while it handles a request or runs \
                a command, in `Application::scope`, or in a task spawned with `laravel::task::spawn` (called at \
                tests/container.rs:"
)]
async fn resolving_outside_the_application_panics_naming_the_caller() {
    _ = laravel::resolve::<Pool>().await;
}

struct Panics;

impl ServiceProvider for Panics {
    fn register(&self, app: &mut Registrar) {
        app.singleton(|_| async {
            if true {
                panic!("no connection");
            }
            Ok(Pool)
        });
        app.singleton(|_| {
            if true {
                panic!("no exports");
            }
            async { Ok(Exports) }
        });
    }
}

#[tokio::test]
async fn panicking_factories_fail_every_resolution() {
    let app = app(|providers| {
        providers.add(Panics);
    });

    for _ in 0..2 {
        let error = resolve_error::<Pool>(&app).await.to_string();
        assert!(
            error.starts_with(
                "building `core::container::Pool`, registered by `core::container::Panics`, failed: \
                 panic at tests/container.rs:"
            ),
            "{error}"
        );
        assert!(error.ends_with(": no connection"), "{error}");

        let error = resolve_error::<Exports>(&app).await.to_string();
        assert!(error.contains("panic at tests/container.rs:"), "{error}");
        assert!(error.ends_with(": no exports"), "{error}");
    }
}

struct Unreachable;

impl ServiceProvider for Unreachable {
    fn register(&self, app: &mut Registrar) {
        app.singleton(|_| async { Err::<Database, _>(laravel::abort_with(500, "connection refused")) });
    }
}

#[tokio::test]
async fn failing_factories_fail_their_resolution_but_not_the_boot() {
    let app = app(|providers| {
        providers.add(Unreachable);
    });

    app.boot().await.unwrap();
    let error = resolve_error::<Database>(&app).await.to_string();

    assert!(
        error.contains(
            "building `core::container::Database`, registered by `core::container::Unreachable`, failed: connection refused"
        ),
        "{error}"
    );
}

struct FailsToBoot;

impl ServiceProvider for FailsToBoot {
    async fn boot(&self, _app: &Container) -> laravel::Result<()> {
        Err(laravel::abort_with(500, "the license expired"))
    }
}

#[tokio::test]
async fn failing_boots_fail_every_time() {
    let app = app(|providers| {
        providers.add(FailsToBoot);
    });

    for _ in 0..2 {
        let error = app.boot().await.expect_err("booting should fail").to_string();
        assert!(
            error.contains("booting `core::container::FailsToBoot` failed: the license expired"),
            "{error}"
        );
    }
}

#[tokio::test]
async fn boot_failures_keep_their_causes_and_reach_typed_reporters() {
    use std::io;

    struct FailingProvider;
    impl ServiceProvider for FailingProvider {
        async fn boot(&self, _: &Container) -> laravel::Result<()> {
            Err(io::Error::new(io::ErrorKind::PermissionDenied, "provider denied").into())
        }
    }

    for phase in ["provider", "application"] {
        let reports = Arc::new(AtomicUsize::new(0));
        let reporter = Arc::clone(&reports);
        let mut builder = Application::configure()
            .replace_env(Env::default())
            .with_errors(move |errors, _| {
                errors.report::<io::Error>(move |_| {
                    reporter.fetch_add(1, Ordering::SeqCst);
                });
            });
        let (kind, message, context) = match phase {
            "provider" => {
                builder = builder.with_providers(|providers| {
                    providers.add(FailingProvider);
                });
                (io::ErrorKind::PermissionDenied, "provider denied", "booting `")
            }
            _ => {
                builder = builder.booted(|_| async move {
                    Err(laravel::Error::new(
                        403,
                        io::Error::new(io::ErrorKind::InvalidData, "application invalid"),
                    ))
                });
                (
                    io::ErrorKind::InvalidData,
                    "application invalid",
                    "booting the application failed",
                )
            }
        };
        let app = builder.create();
        for _ in 0..2 {
            let error = app.boot().await.unwrap_err();
            assert!(error.is::<io::Error>());
            assert_eq!(error.downcast_ref::<io::Error>().unwrap().kind(), kind);
            assert_eq!(error.type_name(), std::any::type_name::<io::Error>());
            assert_eq!(error.status(), laravel::http::StatusCode::INTERNAL_SERVER_ERROR);
            assert!(error.to_string().contains(context), "{error}");
            assert!(error.chain().any(|cause| cause.downcast_ref::<io::Error>().is_some()));
            assert_eq!(error.chain().last().unwrap().to_string(), message);
            assert_eq!(error.location().unwrap().file(), file!());
        }
        app.command("list")
            .await
            .assert_exit_code(1)
            .assert_error_output_contains(message);
        assert_eq!(reports.load(Ordering::SeqCst), 1, "{phase}");
    }
}

#[tokio::test]
async fn dependent_factory_failures_keep_startup_and_anyhow_context() {
    use anyhow::Context;
    use std::io;

    let app = Application::configure()
        .replace_env(Env::default())
        .with_services(|services| {
            services.singleton(|container| async move {
                container.resolve::<Database>().await?;
                Ok(Pool)
            });
            services.singleton(|_| async {
                Err::<Database, _>(
                    Err::<(), _>(io::Error::new(io::ErrorKind::ConnectionRefused, "connection refused"))
                        .context("Connecting to the primary database")
                        .unwrap_err()
                        .into(),
                )
            });
        })
        .create();

    let first = resolve_error::<Pool>(&app).await;
    let chain = first.chain().map(ToString::to_string).collect::<Vec<_>>();
    assert_eq!(
        chain,
        [
            "building `core::container::Pool`, registered by the application, failed",
            "building `core::container::Database`, registered by the application, failed",
            "Connecting to the primary database",
            "connection refused",
        ]
    );
    assert_eq!(
        first.to_string(),
        concat!(
            "building `core::container::Pool`, registered by the application, failed: ",
            "building `core::container::Database`, registered by the application, failed: ",
            "Connecting to the primary database",
        )
    );
}

#[tokio::test]
async fn a_failed_service_gives_its_error_to_everything_that_resolves_it() {
    use std::io;

    let started = Arc::new(tokio::sync::Notify::new());
    let concurrent = Application::configure()
        .replace_env(Env::default())
        .with_services(move |services| {
            services.singleton(|container| async move {
                let (exports, notifier) = tokio::join!(container.resolve::<Exports>(), container.resolve::<Notifier>());
                exports?;
                notifier?;
                Ok(Dashboard)
            });
            services.singleton({
                let started = Arc::clone(&started);
                move |container| {
                    let started = Arc::clone(&started);
                    async move {
                        started.notified().await;
                        container.resolve::<Pool>().await?;
                        Ok(Exports)
                    }
                }
            });
            services.singleton(|container| async move {
                container.resolve::<Pool>().await?;
                Ok(Notifier)
            });
            services.singleton(move |_| {
                started.notify_one();
                async {
                    tokio::task::yield_now().await;
                    Err::<Pool, _>(io::Error::other("connection refused").into())
                }
            });
        })
        .create();

    let error = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        resolve_error::<Dashboard>(&concurrent),
    )
    .await
    .expect("the build finishes");
    assert!(error.is::<io::Error>(), "{error}");
    assert!(error.to_string().ends_with("failed: connection refused"), "{error}");
}

#[tokio::test]
async fn factories_resolve_services_from_the_context() {
    let app = Application::configure()
        .replace_env(Env::default())
        .with_services(|services| {
            services.instance(Reports);
            services.singleton(|_| async {
                laravel::resolve::<Reports>().await?;
                Ok(Pool)
            });
        })
        .create();

    let resolved = app.scope(async || laravel::resolve::<Pool>().await.map(drop)).await;

    resolved.expect("the factory resolves the instance");
}

#[tokio::test]
async fn cycles_through_listeners_a_factory_dispatches_to_fail_their_resolution() {
    use laravel::event::{self, Event};

    struct Warmed;
    async fn warm(_: Event<Warmed>, _: Inject<Pool>) {}

    for transient in [false, true] {
        let app = Application::configure()
            .replace_env(Env::default())
            .with_services(move |services| {
                let factory = |_| async {
                    event::dispatch(Warmed).await?;
                    Ok(Pool)
                };
                if transient {
                    services.bind(factory);
                } else {
                    services.singleton(factory);
                }
            })
            .with_events(|events, _| {
                events.listen(warm);
            })
            .create();

        let error = tokio::time::timeout(std::time::Duration::from_secs(5), resolve_error::<Pool>(&app))
            .await
            .expect("the cycle is found, rather than waited on forever")
            .to_string();

        assert!(error.contains("`core::container::Pool` depends on itself"), "{error}");
    }
}

#[tokio::test]
async fn listeners_a_factory_dispatches_in_the_background_may_need_its_service() {
    use laravel::event::{self, Event};
    use tokio::sync::Notify;

    #[derive(Default)]
    struct Gate {
        entered: Notify,
        finished: Notify,
    }
    struct Warmed;
    async fn warm(_: Event<Warmed>, _: Inject<Exports>, gate: Inject<Gate>) {
        gate.finished.notify_one();
    }

    let app = Application::configure()
        .replace_env(Env::default())
        .with_services(|services| {
            services.instance(Gate::default());
            services.singleton(|app| async move {
                event::dispatch_background(Warmed)?;
                app.resolve::<Gate>().await?.entered.notified().await;
                Ok(Pool)
            });
            services.singleton(|app| async move {
                app.resolve::<Gate>().await?.entered.notify_one();
                app.resolve::<Pool>().await?;
                Ok(Exports)
            });
        })
        .with_events(|events, _| {
            events.listen(warm);
        })
        .create();

    app.resolve::<Pool>().await;
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        app.resolve::<Gate>().await.finished.notified(),
    )
    .await
    .expect("the listener gets the service once its factory finishes");
}

#[tokio::test]
async fn work_a_factory_spawns_may_inject_its_service_once_built() {
    use laravel::event::{self, Event};
    use tokio::sync::Notify;

    #[derive(Default)]
    struct Gate(Notify);
    struct Worker(Mutex<Option<tokio::task::JoinHandle<laravel::Result<()>>>>);
    struct Ticked;
    async fn tick(_: Event<Ticked>, _: Inject<Exports>, _: Inject<Pool>) {}

    let app = Application::configure()
        .replace_env(Env::default())
        .with_services(|services| {
            services.instance(Gate::default());
            services.instance(Worker(Mutex::new(None)));
            services.singleton(|app| async move {
                let gate = app.resolve::<Gate>().await?;
                let worker = laravel::task::spawn(async move {
                    gate.0.notified().await;
                    event::dispatch(Ticked).await
                });
                *app.resolve::<Worker>().await?.0.lock().unwrap() = Some(worker);
                Ok(Pool)
            });
            services.singleton(|app| async move {
                app.resolve::<Pool>().await?;
                Ok(Exports)
            });
        })
        .with_events(|events, _| {
            events.listen(tick);
        })
        .create();

    app.resolve::<Pool>().await;
    app.resolve::<Gate>().await.0.notify_one();
    let worker = app.resolve::<Worker>().await.0.lock().unwrap().take().unwrap();

    tokio::time::timeout(std::time::Duration::from_secs(5), worker)
        .await
        .expect("the listener doesn't hang")
        .unwrap()
        .expect("a built service isn't part of a cycle");
}

#[tokio::test]
async fn boot_hooks_may_resolve_from_the_context() {
    let app = Application::configure()
        .replace_env(Env::default())
        .with_services(|services| {
            services.instance(Reports);
        })
        .booted(|_| async move { laravel::resolve::<Reports>().await.map(drop) })
        .create();

    app.boot().await.unwrap();
}

#[tokio::test]
#[should_panic(expected = "booting `core::container::FailsToBoot` failed")]
async fn test_requests_panic_when_booting_fails() {
    app(|providers| {
        providers.add(FailsToBoot);
    })
    .get("/")
    .await;
}

#[tokio::test]
async fn missing_services_are_server_errors() {
    Application::configure()
        .replace_env(Env::default())
        .with_config(testing)
        .with_routing(|routing, _| {
            routing.routes(|route| {
                route.get("/", |_: Inject<Database>| async { "unreachable" });
            });
        })
        .create()
        .get("/")
        .header("accept", "application/json")
        .await
        .assert_internal_server_error()
        .assert_see("there's no `core::container::Database` service");
}

struct Signed;

impl Middleware for Signed {
    async fn handle(&self, request: Request, next: Next) -> laravel::Result<Response> {
        let mailer = laravel::resolve::<Mailer>().await.unwrap();
        let mut response = next.run(request).await;
        response.headers_mut().insert(
            "x-signed-by",
            HeaderValue::from_str(&mailer.from).expect("a valid header"),
        );

        Ok(response)
    }
}

struct SignedProvider;

impl ServiceProvider for SignedProvider {
    fn register(&self, app: &mut Registrar) {
        app.middleware().web(|web| {
            web.append(Signed);
        });
    }
}

#[tokio::test]
async fn providers_add_middleware_that_reads_services() {
    app(|providers| {
        providers.add(DatabaseProvider).add(SignedProvider);
    })
    .get("/mailer")
    .await
    .assert_header("x-signed-by", "hello@example.com");
}

#[tokio::test]
async fn the_application_removes_a_providers_middleware() {
    Application::configure()
        .replace_env(Env::default())
        .with_config(testing)
        .with_providers(|providers| {
            providers.add(DatabaseProvider).add(SignedProvider);
        })
        .with_middleware(|middleware, _| {
            middleware.web(|web| {
                web.remove::<Signed>();
            });
        })
        .create()
        .get("/mailer")
        .await
        .assert_ok()
        .assert_header_missing("x-signed-by");
}

fn reports_app_inline(enabled: bool) -> Application {
    Application::configure()
        .replace_env(Env::default())
        .with_config(testing)
        .with_config(move |config, _| {
            config.set(ReportsConfig { enabled });
        })
        .with_routing(|routing, config| {
            if config.section::<ReportsConfig>().enabled {
                routing.web(|route| {
                    route.get("/reports", || async { "reports" });
                });
            }
        })
        .with_middleware(|middleware, config| {
            if config.section::<ReportsConfig>().enabled {
                middleware.web(|web| {
                    web.append(Signed);
                });
            }
        })
        .with_services(|app| {
            app.instance(Mailer {
                from: "reports@example.com".to_owned(),
                database: Arc::new(Database { url: String::new() }),
            });
        })
        .create()
}

#[tokio::test]
async fn the_application_adds_routes_and_middleware_from_the_final_config() {
    reports_app_inline(true)
        .get("/reports")
        .await
        .assert_ok()
        .assert_header("x-signed-by", "reports@example.com");

    reports_app_inline(false).get("/reports").await.assert_not_found();
}

struct FallbackProvider;

impl ServiceProvider for FallbackProvider {
    fn register(&self, app: &mut Registrar) {
        app.routing().routes(|route| {
            route.fallback(|| async { "the package's fallback" });
        });
    }
}

#[tokio::test]
async fn the_applications_routes_are_added_after_every_providers() {
    Application::configure()
        .replace_env(Env::default())
        .with_config(testing)
        .with_routing(|routing, _| {
            routing.routes(|route| {
                route.fallback(|| async { "the application's fallback" });
            });
        })
        .with_providers(|providers| {
            providers.add(FallbackProvider);
        })
        .create()
        .get("/anywhere")
        .await
        .assert_see("the application's fallback");
}

#[tokio::test]
async fn an_abandoned_build_lets_go_of_the_application() {
    use std::sync::atomic::AtomicBool;

    use tokio::sync::Notify;

    struct Witness(Arc<AtomicBool>);

    impl Drop for Witness {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    let dropped = Arc::new(AtomicBool::new(false));
    let (entered, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let app = Application::configure()
        .replace_env(Env::default())
        .with_services({
            let (dropped, entered, release) = (Arc::clone(&dropped), Arc::clone(&entered), Arc::clone(&release));
            move |services| {
                services.instance(Witness(dropped));
                services.singleton(move |_| {
                    let (entered, release) = (Arc::clone(&entered), Arc::clone(&release));
                    async move {
                        entered.notify_one();
                        release.notified().await;
                        Ok(Pool)
                    }
                });
            }
        })
        .create();

    tokio::select! {
        _ = app.resolve::<Pool>() => panic!("the factory is still waiting"),
        () = entered.notified() => {}
    }
    release.notify_one();
    drop(app);

    for _ in 0..100 {
        if dropped.load(Ordering::SeqCst) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the application outlived the build nobody awaited");
}

#[test]
fn a_build_its_runtime_cancelled_is_tried_again_by_the_next_resolution() {
    use tokio::sync::Notify;

    let entered = Arc::new(Notify::new());
    let builds = Arc::new(AtomicUsize::new(0));
    let app = Application::configure()
        .replace_env(Env::default())
        .with_services({
            let (entered, builds) = (Arc::clone(&entered), Arc::clone(&builds));
            move |services| {
                services.singleton(move |_| {
                    let entered = Arc::clone(&entered);
                    let first = builds.fetch_add(1, Ordering::SeqCst) == 0;
                    async move {
                        if first {
                            entered.notify_one();
                            std::future::pending::<()>().await;
                        }
                        Ok(Pool)
                    }
                });
            }
        })
        .create();

    let first = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    first.block_on(async {
        tokio::select! {
            _ = app.resolve::<Pool>() => panic!("the first build never finishes"),
            () = entered.notified() => {}
        }
    });
    drop(first);

    let second = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    second.block_on(app.scope(async || {
        assert!(
            laravel::resolve::<Pool>().await.is_err(),
            "the cancelled build fails its waiter"
        );
        assert!(
            laravel::resolve::<Pool>().await.is_ok(),
            "the next resolution builds again"
        );
    }));
    assert_eq!(builds.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn package_builders_collect_registrations_from_providers_and_with_services() {
    #[derive(Default)]
    struct HealthChecks(Vec<&'static str>);

    trait RegistersHealthChecks {
        fn health_checks(&mut self) -> &mut HealthChecks;
    }

    impl RegistersHealthChecks for Registrar {
        fn health_checks(&mut self) -> &mut HealthChecks {
            self.builder()
        }
    }

    struct HealthServiceProvider;
    impl ServiceProvider for HealthServiceProvider {
        fn register(&self, app: &mut Registrar) {
            app.health_checks();
            app.routing().routes(|route| {
                route.get(
                    "/health",
                    |checks: Inject<HealthChecks>| async move { checks.0.join(",") },
                );
            });
        }
    }

    struct QueueServiceProvider;
    impl ServiceProvider for QueueServiceProvider {
        fn register(&self, app: &mut Registrar) {
            app.health_checks().0.push("queue");
        }
    }

    // Touching the builder in the owning provider binds an empty default when nothing adds to it...
    let empty = Application::configure()
        .replace_env(Env::default())
        .with_config(testing)
        .with_providers(|providers| {
            providers.add(HealthServiceProvider);
        })
        .create();
    assert_eq!(empty.get("/health").await.assert_ok().text(), "");

    // Providers and `with_services` append to the same builder, which handlers inject...
    let populated = Application::configure()
        .replace_env(Env::default())
        .with_config(testing)
        .with_providers(|providers| {
            providers.add(HealthServiceProvider);
            providers.add(QueueServiceProvider);
        })
        .with_services(|app| {
            app.health_checks().0.push("disk");
        })
        .create();
    assert_eq!(populated.get("/health").await.assert_ok().text(), "queue,disk");
}

#[tokio::test]
async fn explicit_service_bindings_in_with_services_replace_package_builders() {
    #[derive(Default)]
    struct Checks(Vec<&'static str>);

    struct Package;
    impl ServiceProvider for Package {
        fn register(&self, app: &mut Registrar) {
            app.builder::<Checks>().0.push("package");
        }
    }

    let replaced_with_instance = Application::configure()
        .replace_env(Env::default())
        .with_providers(|providers| {
            providers.add(Package);
        })
        .with_services(|app| {
            app.instance(Checks(vec!["instance"]));
        })
        .create();
    assert_eq!(replaced_with_instance.resolve::<Checks>().await.0, ["instance"]);

    let replaced_with_singleton = Application::configure()
        .replace_env(Env::default())
        .with_providers(|providers| {
            providers.add(Package);
        })
        .with_services(|app| {
            app.singleton(|_| async { Ok(Checks(vec!["singleton"])) });
        })
        .create();
    assert_eq!(replaced_with_singleton.resolve::<Checks>().await.0, ["singleton"]);
}

#[tokio::test]
async fn duplicate_and_cyclic_service_providers_are_deduplicated_during_expansion() {
    use laravel::foundation::Providers;

    struct Shared(Arc<AtomicUsize>);
    impl ServiceProvider for Shared {
        fn register(&self, app: &mut Registrar) {
            self.0.fetch_add(1, Ordering::SeqCst);
            app.routing().routes(|route| {
                route.get("/shared", || async { "ok" });
            });
        }
    }

    struct First(Arc<AtomicUsize>);
    impl ServiceProvider for First {
        fn providers(&self, providers: &mut Providers) {
            providers.add(Shared(Arc::clone(&self.0)));
        }
    }

    struct Second(Arc<AtomicUsize>);
    impl ServiceProvider for Second {
        fn providers(&self, providers: &mut Providers) {
            providers.add(Shared(Arc::clone(&self.0)));
        }
    }

    struct CycleA;
    struct CycleB;
    impl ServiceProvider for CycleA {
        fn providers(&self, providers: &mut Providers) {
            providers.add(CycleB);
        }
    }
    impl ServiceProvider for CycleB {
        fn providers(&self, providers: &mut Providers) {
            providers.add(CycleA);
        }
    }

    let registrations = Arc::new(AtomicUsize::new(0));
    let app = Application::configure()
        .replace_env(Env::default())
        .with_config(testing)
        .with_providers(|providers| {
            providers.add(First(Arc::clone(&registrations)));
            providers.add(Second(Arc::clone(&registrations)));
            providers.add(Shared(Arc::clone(&registrations)));
            providers.add(CycleA);
        })
        .create();

    assert_eq!(registrations.load(Ordering::SeqCst), 1);
    assert_eq!(app.providers().names().len(), 5);
    assert_eq!(app.get("/shared").await.assert_ok().text(), "ok");
}
