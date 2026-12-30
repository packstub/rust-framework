//! Tests of `event` that need an application.

use crate::container::Inject;
use crate::context::Context;
use futures_util::FutureExt;
use std::sync::Arc;

use crate::event::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::sync::Notify;

struct DependencyEvent;
struct Counter {
    calls: AtomicUsize,
}
async fn dependency_listener(_: Event<DependencyEvent>, counter: Inject<Counter>) {
    counter.calls.fetch_add(1, Ordering::SeqCst);
}
inventory::submit! {
    __Registration {
        crate_name: "example_package",
        name: || "example_package::dependency_listener",
        register: |events| { events.listen(dependency_listener); },
    }
}

struct ApplicationEvent;
#[derive(Default)]
struct Registrations(std::sync::Mutex<Vec<&'static str>>);

async fn application_listener(_: Event<ApplicationEvent>, registrations: Inject<Registrations>) {
    registrations.0.lock().unwrap().push("discovered app");
}
inventory::submit! {
    __Registration {
        crate_name: "app",
        name: || "app::application_listener",
        register: |events| { events.listen(application_listener); },
    }
}

#[tokio::test]
async fn app_discovery_runs_between_providers_and_builder_hooks_once_per_application() {
    struct PackageProvider;
    impl crate::foundation::ServiceProvider for PackageProvider {
        fn register(&self, app: &mut crate::container::Registrar) {
            app.events().listen(
                |_: Event<ApplicationEvent>, registrations: Inject<Registrations>| async move {
                    registrations.0.lock().unwrap().push("provider");
                },
            );
        }
    }
    for _ in 0..2 {
        let app = crate::Application::configure()
            .replace_env(crate::config::Env::default())
            .with_services(|services| {
                services.instance(Registrations::default());
            })
            .with_providers(|providers| {
                providers.add(PackageProvider);
            })
            .with_events(|events, _| {
                events.listen(
                    |_: Event<ApplicationEvent>, registrations: Inject<Registrations>| async move {
                        registrations.0.lock().unwrap().push("builder hook");
                    },
                );
                events.discover("app").discover("app");
            })
            .create();
        app.scope(async || dispatch(ApplicationEvent).await).await.unwrap();
        assert_eq!(
            *app.resolve::<Registrations>().await.0.lock().unwrap(),
            ["provider", "discovered app", "builder hook"]
        );
    }
}

#[tokio::test]
async fn dependency_records_only_activate_when_their_provider_discovers_them() {
    struct PackageProvider;
    impl crate::foundation::ServiceProvider for PackageProvider {
        fn register(&self, app: &mut crate::container::Registrar) {
            app.events().discover("example_package");
        }
    }
    for enabled in [false, true] {
        let app = crate::Application::configure()
            .replace_env(crate::config::Env::default())
            .with_services(|services| {
                services.instance(Counter {
                    calls: AtomicUsize::new(0),
                });
            })
            .with_providers(|providers| {
                if enabled {
                    providers.add(PackageProvider);
                }
            })
            .create();
        app.scope(async || dispatch(DependencyEvent).await).await.unwrap();
        assert_eq!(
            app.resolve::<Counter>().await.calls.load(Ordering::SeqCst),
            usize::from(enabled)
        );
    }
}

#[tokio::test]
async fn shutdown_allows_admitted_events_to_finish_and_rejects_new_work() {
    let finished = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let app = crate::Application::configure()
        .replace_env(crate::config::Env::default())
        .with_events({
            let finished = Arc::clone(&finished);
            let release = Arc::clone(&release);
            move |events, _| {
                events.listen(move |_: Event<()>| {
                    let finished = Arc::clone(&finished);
                    let release = Arc::clone(&release);
                    async move {
                        release.notified().await;
                        finished.notify_one();
                    }
                });
            }
        })
        .create();
    app.scope(async || {
        dispatch_background(()).unwrap();
    })
    .await;
    app.begin_shutdown();
    let error = app.scope(async || dispatch_background(())).await.unwrap_err();
    assert!(error.to_string().contains("shutting down"));
    release.notify_one();
    tokio::time::timeout(Duration::from_secs(5), finished.notified())
        .await
        .unwrap();
}

#[cfg(feature = "database-sqlite")]
#[tokio::test]
async fn background_events_run_when_their_transaction_commits_during_shutdown() {
    struct Committed;

    let ran = Arc::new(Notify::new());
    let app = crate::Application::configure()
        .replace_env(crate::config::Env::default())
        .with_config(|config, _| {
            let mut connection = crate::config::database::ConnectionConfig::new("sqlite::memory:");
            connection.max_connections = 1;
            config.database.default = "primary".into();
            config.database.connections.insert("primary".into(), connection);
        })
        .with_events({
            let ran = Arc::clone(&ran);
            move |events, _| {
                events.listen(move |_: Event<Committed>| {
                    let ran = Arc::clone(&ran);
                    async move { ran.notify_one() }
                });
            }
        })
        .create();
    app.scope(async || {
        crate::db::default_connection()?
            .transaction(async |tx| {
                tx.query("SELECT 1").statement().await?;
                dispatch_background(Committed)?;
                app.begin_shutdown();
                Ok(())
            })
            .await
    })
    .await
    .expect("the commit succeeds while shutdown waits for requests in progress");
    tokio::time::timeout(Duration::from_secs(5), ran.notified())
        .await
        .expect("the committed event's listener runs");
}

#[tokio::test]
async fn shutdown_deadline_cancels_background_work_and_releases_its_event() {
    struct Payload(Arc<AtomicUsize>, Arc<Notify>);
    impl Drop for Payload {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
            self.1.notify_one();
        }
    }
    let entered = Arc::new(Notify::new());
    let dropped = Arc::new(Notify::new());
    let count = Arc::new(AtomicUsize::new(0));
    let app = crate::Application::configure()
        .replace_env(crate::config::Env::default())
        .with_events({
            let entered = Arc::clone(&entered);
            move |events, _| {
                events.listen(move |event: Event<Payload>| {
                    let entered = Arc::clone(&entered);
                    async move {
                        entered.notify_one();
                        std::future::pending::<()>().await;
                        drop(event);
                    }
                });
            }
        })
        .create();
    app.scope(async || {
        dispatch_background(Payload(Arc::clone(&count), Arc::clone(&dropped))).unwrap();
    })
    .await;
    tokio::time::timeout(Duration::from_secs(5), entered.notified())
        .await
        .unwrap();
    app.begin_shutdown();
    assert_eq!(count.load(Ordering::SeqCst), 0);
    app.cut_off_requests();
    tokio::time::timeout(Duration::from_secs(5), dropped.notified())
        .await
        .unwrap();
    assert_eq!(count.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn background_fakes_record_only_after_runtime_and_shutdown_admission_succeed() {
    let app = crate::Application::configure()
        .replace_env(crate::config::Env::default())
        .create();
    app.scope(async || {
        let context = Context::current().unwrap();
        std::thread::spawn(move || {
            context
                .scope(async {
                    let events = fake();
                    let error = dispatch_background(()).unwrap_err();
                    assert!(error.to_string().contains("Tokio runtime"));
                    let _ = events.assert_nothing_dispatched();
                })
                .now_or_never()
                .unwrap();
        })
        .join()
        .unwrap();

        let events = fake();
        app.begin_shutdown();
        let error = dispatch_background(()).unwrap_err();
        assert!(error.to_string().contains("shutting down"));
        let _ = events.assert_nothing_dispatched();
    })
    .await;
}
