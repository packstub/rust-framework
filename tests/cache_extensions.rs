use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use laravel::Application;
use laravel::cache::{self, MemoryStore, Store};
use laravel::config::Env;
use laravel::config::cache::{CustomStore, StoreConfig};
use laravel::container::Registrar;
use laravel::foundation::{ApplicationBuilder, ServiceProvider, StartupError};
use laravel::testing::MakesHttpRequests;

use crate::support::Lines;

const MINUTE: Duration = Duration::from_secs(60);

#[derive(Clone, Default)]
struct StubStore {
    values: MemoryStore,
    reads: Arc<Mutex<Vec<String>>>,
}

impl StubStore {
    fn reads(&self) -> Vec<String> {
        self.reads.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    fn record(&self, keys: &[String]) {
        self.reads
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend(keys.iter().cloned());
    }
}

impl Store for StubStore {
    async fn get(&self, key: &str) -> laravel::Result<Option<String>> {
        self.record(&[key.to_owned()]);
        self.values.get(key).await
    }
    async fn many(&self, keys: &[String]) -> laravel::Result<Vec<Option<String>>> {
        self.record(keys);
        self.values.many(keys).await
    }
    async fn put(&self, key: &str, value: String, ttl: Duration) -> laravel::Result<()> {
        self.values.put(key, value, ttl).await
    }
    async fn add(&self, key: &str, value: String, ttl: Duration) -> laravel::Result<bool> {
        self.values.add(key, value, ttl).await
    }
    async fn increment(&self, key: &str, by: i64) -> laravel::Result<Option<i64>> {
        self.values.increment(key, by).await
    }
    async fn forget(&self, key: &str) -> laravel::Result<bool> {
        self.values.forget(key).await
    }
    async fn flush(&self) -> laravel::Result<()> {
        self.values.flush().await
    }
}

#[derive(Debug)]
struct StubSettings {
    label: &'static str,
}

#[tokio::test]
async fn stores_use_drivers_registered_by_name() -> laravel::Result<()> {
    let created = Arc::new(Mutex::new(Vec::new()));
    let app = Application::configure()
        .replace_env(Env::from_iter([("CACHE_STORE", "stub")]))
        .with_config(|config, _| {
            config
                .cache
                .add_store(
                    "stub",
                    StoreConfig::custom("stub").settings(StubSettings { label: "first" }),
                )
                .add_store(
                    "other",
                    StoreConfig::custom("Stub").settings(StubSettings { label: "second" }),
                );
        })
        .with_services({
            let created = Arc::clone(&created);
            move |app| {
                app.cache().extend("STUB", move |_app, definition| {
                    let created = Arc::clone(&created);
                    async move {
                        let label = definition.settings::<StubSettings>()?.label;
                        created
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .push((definition.name().to_owned(), label));
                        Ok(StubStore::default())
                    }
                });
            }
        })
        .create();

    app.scope(async || {
        cache::put("user", "Taylor", MINUTE).await?;
        assert_eq!(cache::get::<String>("user").await?.as_deref(), Some("Taylor"));
        assert_eq!(
            cache::store("other")?.get::<String>("user").await?,
            None,
            "each store is its own"
        );
        Ok::<_, laravel::Error>(())
    })
    .await?;

    let mut created = created.lock().unwrap_or_else(PoisonError::into_inner).clone();
    created.sort();
    assert_eq!(
        created,
        [("other".to_owned(), "second"), ("stub".to_owned(), "first")],
        "each store is created once, on first use, with its own settings, whatever the driver name's case"
    );
    Ok(())
}

#[test]
fn stores_with_unregistered_drivers_stop_the_application_from_starting() {
    let error = Application::configure()
        .replace_env(Env::default())
        .with_config(|config, _| {
            config.cache.add_store("dynamodb", StoreConfig::custom("dynamodb"));
        })
        .try_create()
        .unwrap_err();

    assert!(matches!(error, StartupError::Cache(_)));
    assert!(
        error
            .to_string()
            .contains("cache store `dynamodb` uses driver `dynamodb`, which isn't registered")
    );
}

async fn first_use_error(store: CustomStore) -> String {
    let app = Application::configure()
        .replace_env(Env::default())
        .with_config(move |config, _| {
            config.cache.add_store("stub", store);
        })
        .with_services(|app| {
            app.cache().extend("stub", |_app, definition| async move {
                definition.settings::<StubSettings>()?;
                Ok(StubStore::default())
            });
        })
        .create();

    app.boot().await.unwrap();
    app.scope(async || cache::store("stub")?.get::<i64>("key").await)
        .await
        .unwrap_err()
        .to_string()
}

#[tokio::test]
async fn missing_settings_or_settings_of_another_type_fail_the_first_operation() {
    let wrong = first_use_error(StoreConfig::custom("stub").settings("not the settings")).await;
    assert!(wrong.contains("failed to create cache store `stub`"), "{wrong}");
    assert!(wrong.contains("has settings of type `&str`"), "{wrong}");

    let missing = first_use_error(StoreConfig::custom("stub")).await;
    assert!(missing.contains("cache store `stub` has no settings"), "{missing}");
}

#[tokio::test]
async fn a_driver_that_fails_to_build_keeps_its_status_and_headers() {
    let app = Application::configure()
        .replace_env(Env::from_iter([("CACHE_STORE", "unavailable")]))
        .with_config(|config, _| {
            config
                .cache
                .add_store("unavailable", StoreConfig::custom("unavailable"));
        })
        .with_services(|app| {
            app.cache().extend("unavailable", |_app, _definition| async {
                Err::<MemoryStore, _>(laravel::abort(503).with_header("retry-after", "30"))
            });
        })
        .with_routing(|routing, _| {
            routing.api(|route| {
                route.get("/visits", async || {
                    cache::get::<i64>("visits")
                        .await
                        .map(|visits| visits.unwrap_or(0).to_string())
                });
            });
        })
        .create();

    app.get("/api/visits")
        .await
        .assert_status(503)
        .assert_header("retry-after", "30");
}

fn with_stub_store() -> ApplicationBuilder {
    Application::configure()
        .replace_env(Env::from_iter([("CACHE_STORE", "stub")]))
        .with_config(|config, _| {
            config.cache.add_store("stub", StoreConfig::custom("stub"));
        })
}

#[tokio::test]
async fn failing_or_panicking_drivers_fail_their_operations_and_are_tried_again() -> laravel::Result<()> {
    let attempts = Arc::new(AtomicUsize::new(0));
    let app = with_stub_store()
        .with_services({
            let attempts = Arc::clone(&attempts);
            move |app| {
                app.cache().extend("stub", move |_app, _definition| {
                    let attempt = attempts.fetch_add(1, Ordering::SeqCst);
                    async move {
                        match attempt {
                            0 => Err(std::io::Error::other("the cache server is unreachable").into()),
                            1 => panic!("the cache server is unreachable"),
                            _ => Ok(MemoryStore::default()),
                        }
                    }
                });
            }
        })
        .create();

    app.boot().await?;
    assert_eq!(attempts.load(Ordering::SeqCst), 0, "booting creates no store");

    app.scope(async || {
        let store = cache::store("stub")?;
        let error = store.put("key", 1, MINUTE).await.unwrap_err();
        assert!(error.is::<std::io::Error>(), "{error}");
        assert!(
            error.to_string().contains("failed to create cache store `stub`"),
            "{error}"
        );

        let error = store.put("key", 1, MINUTE).await.unwrap_err().to_string();
        assert!(error.contains("failed to create cache store `stub`"), "{error}");
        assert!(error.contains("panic at tests/cache_extensions.rs:"), "{error}");
        assert!(error.ends_with(": the cache server is unreachable"), "{error}");

        store.put("key", 1, MINUTE).await?;
        assert_eq!(cache::get::<i64>("key").await?, Some(1));
        assert!(
            cache::lock("report", MINUTE)?.acquire().await?,
            "locks reach the created store"
        );
        Ok::<_, laravel::Error>(())
    })
    .await?;

    assert_eq!(attempts.load(Ordering::SeqCst), 3, "created once it succeeds");
    Ok(())
}

#[tokio::test]
async fn an_operation_that_stops_waiting_doesnt_cancel_its_stores_creation() -> laravel::Result<()> {
    let attempts = Arc::new(AtomicUsize::new(0));
    let app = with_stub_store()
        .with_services({
            let attempts = Arc::clone(&attempts);
            move |app| {
                app.cache().extend("stub", move |_app, _definition| {
                    attempts.fetch_add(1, Ordering::SeqCst);
                    async {
                        tokio::time::sleep(Duration::from_millis(200)).await;
                        Ok(MemoryStore::default())
                    }
                });
            }
        })
        .create();

    app.scope(async || {
        let abandoned = tokio::time::timeout(Duration::from_millis(20), cache::put("key", 1, MINUTE)).await;
        assert!(
            abandoned.is_err(),
            "the first operation stopped waiting while its store was created"
        );

        cache::put("key", 1, MINUTE).await?;
        Ok::<_, laravel::Error>(())
    })
    .await?;

    assert_eq!(
        attempts.load(Ordering::SeqCst),
        1,
        "the next operation finished the creation rather than starting another"
    );
    Ok(())
}

struct Warmed;

#[tokio::test]
async fn a_driver_and_transient_service_cycle_fails_rather_than_hangs() {
    let app = with_stub_store()
        .with_services(|services| {
            services.bind(|_| async {
                cache::get::<i64>("warm").await?;
                Ok(Warmed)
            });
        })
        .with_services(|app| {
            app.cache().extend("stub", |app, _definition| async move {
                app.resolve::<Warmed>().await?;
                Ok(MemoryStore::default())
            });
        })
        .create();

    let error = tokio::time::timeout(
        Duration::from_secs(5),
        app.scope(async || laravel::resolve::<Warmed>().await.map(drop)),
    )
    .await
    .expect("the cycle through the shared store must fail rather than hang")
    .unwrap_err()
    .to_string();
    assert!(error.contains("the cache store `stub` depends on itself"), "{error}");
}

#[tokio::test]
async fn a_driver_needing_a_service_that_uses_its_store_fails_rather_than_hangs() {
    let app = with_stub_store()
        .with_services(|services| {
            services.singleton(|_| async {
                cache::get::<i64>("warm").await?;
                Ok(Warmed)
            });
        })
        .with_services(|app| {
            app.cache().extend("stub", |app, _definition| async move {
                app.resolve::<Warmed>().await?;
                Ok(MemoryStore::default())
            });
        })
        .create();
    let cycle = "`core::cache_extensions::Warmed` depends on itself: core::cache_extensions::Warmed \
                 → the cache store `stub` → core::cache_extensions::Warmed";

    let from_the_service = app.scope(async || laravel::resolve::<Warmed>().await.map(drop));
    let error = tokio::time::timeout(Duration::from_secs(5), from_the_service)
        .await
        .expect("the cycle is found when the service's factory creates the store")
        .unwrap_err()
        .to_string();
    assert!(error.contains(cycle), "{error}");

    let from_the_store = app.scope(async || cache::get::<i64>("key").await);
    let error = tokio::time::timeout(Duration::from_secs(5), from_the_store)
        .await
        .expect("the cycle is found when the store's creation builds the service")
        .unwrap_err()
        .to_string();
    assert!(error.contains(cycle), "{error}");
}

struct StubPackage;

impl ServiceProvider for StubPackage {
    fn register(&self, app: &mut Registrar) {
        app.singleton(|_| async { Ok(StubStore::default()) });
        app.cache().extend(
            "memory",
            |app, _definition| async move { app.resolve::<StubStore>().await },
        );
    }
}

#[tokio::test]
async fn packages_register_drivers_and_the_application_replaces_them() -> laravel::Result<()> {
    let packaged = Application::configure()
        .replace_env(Env::default())
        .with_providers(|providers| {
            providers.add(StubPackage);
        })
        .create();
    let store = packaged.resolve::<StubStore>().await;
    packaged.scope(async || cache::get::<i64>("key").await).await?;
    assert_eq!(
        store.reads(),
        ["laravel_cache_key"],
        "the package's factory replaced the built-in memory driver"
    );

    let replaced = Application::configure()
        .replace_env(Env::default())
        .with_providers(|providers| {
            providers.add(StubPackage);
        })
        .with_services(|app| {
            app.cache().extend("memory", |_app, definition| async move {
                assert_eq!(definition.config(), &StoreConfig::Memory);
                Ok(MemoryStore::default())
            });
        })
        .create();
    let store = replaced.resolve::<StubStore>().await;
    replaced.scope(async || cache::get::<i64>("key").await).await?;
    assert!(store.reads().is_empty(), "the application's registration won");
    Ok(())
}

fn memo_app() -> (Application, StubStore) {
    let stub = StubStore::default();
    let app = with_stub_store()
        .with_services({
            let stub = stub.clone();
            move |app| {
                app.cache().extend("stub", move |_app, _definition| {
                    let stub = stub.clone();
                    async move { Ok(stub) }
                });
            }
        })
        .create();

    (app, stub)
}

#[tokio::test]
async fn memoized_reads_reach_the_store_once_per_scope() -> laravel::Result<()> {
    let (app, stub) = memo_app();
    app.scope(async || cache::put("user", "Taylor", MINUTE).await).await?;

    app.scope(async || {
        let memo = cache::memo()?;
        assert_eq!(memo.get::<String>("user").await?.as_deref(), Some("Taylor"));
        assert_eq!(memo.get::<String>("user").await?.as_deref(), Some("Taylor"));
        assert!(memo.has("user").await?);
        assert_eq!(memo.get::<String>("missing").await?, None);
        assert_eq!(memo.get::<String>("missing").await?, None, "misses are remembered too");
        Ok::<_, laravel::Error>(())
    })
    .await?;
    assert_eq!(stub.reads(), ["laravel_cache_user", "laravel_cache_missing"]);

    app.scope(async || cache::memo()?.get::<String>("user").await).await?;
    assert_eq!(stub.reads().len(), 3, "another scope reads the store again");
    Ok(())
}

#[tokio::test]
async fn writes_through_any_repository_forget_memoized_values() -> laravel::Result<()> {
    let (app, stub) = memo_app();

    app.scope(async || {
        let memo = cache::memo()?;
        assert_eq!(memo.get::<i64>("count").await?, None);

        cache::put("count", 1, MINUTE).await?;
        assert_eq!(memo.get::<i64>("count").await?, Some(1), "a write elsewhere is seen");

        cache::increment("count", 1).await?;
        assert_eq!(memo.get::<i64>("count").await?, Some(2));

        memo.forget("count").await?;
        assert_eq!(memo.get::<i64>("count").await?, None);

        cache::put("count", 3, MINUTE).await?;
        memo.get::<i64>("count").await?;
        cache::flush().await?;
        assert_eq!(memo.get::<i64>("count").await?, None, "flushing forgets everything");
        Ok::<_, laravel::Error>(())
    })
    .await?;

    assert_eq!(stub.reads().len(), 6, "every read after a write went to the store");
    Ok(())
}

#[tokio::test]
async fn memoized_many_reads_only_what_it_hasnt_seen() -> laravel::Result<()> {
    let (app, stub) = memo_app();

    app.scope(async || {
        cache::put_many([("a", 1), ("b", 2)], MINUTE).await?;
        let memo = cache::memo()?;
        memo.get::<i64>("a").await?;

        assert_eq!(memo.many::<i64>(["a", "b", "c"]).await?, [Some(1), Some(2), None]);
        assert_eq!(memo.many::<i64>(["a", "b", "c"]).await?, [Some(1), Some(2), None]);
        Ok::<_, laravel::Error>(())
    })
    .await?;

    assert_eq!(stub.reads(), ["laravel_cache_a", "laravel_cache_b", "laravel_cache_c"]);
    Ok(())
}

#[tokio::test]
async fn memoized_values_are_logged_when_read_from_the_store() -> laravel::Result<()> {
    let (app, _stub) = memo_app();
    let (lines, _guard) = Lines::capture();

    app.scope(async || {
        cache::put("user", "Taylor", MINUTE).await?;
        let memo = cache::memo()?;

        memo.get::<String>("user").await?;
        memo.get::<String>("user").await?;
        Ok::<_, laravel::Error>(())
    })
    .await?;

    assert_eq!(crate::cache_logging::logged(&lines, "Cache hit").len(), 1);
    Ok(())
}

#[tokio::test]
async fn an_abandoned_store_build_lets_go_of_the_application() {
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
        .replace_env(Env::from_iter([("CACHE_STORE", "slow")]))
        .with_config(|config, _| {
            config.cache.add_store("slow", StoreConfig::custom("slow"));
        })
        .with_services({
            let dropped = Arc::clone(&dropped);
            move |services| {
                services.instance(Witness(dropped));
            }
        })
        .with_services({
            let (entered, release) = (Arc::clone(&entered), Arc::clone(&release));
            move |app| {
                app.cache().extend("slow", move |_app, _definition| {
                    let (entered, release) = (Arc::clone(&entered), Arc::clone(&release));
                    async move {
                        entered.notify_one();
                        release.notified().await;
                        Ok(MemoryStore::default())
                    }
                });
            }
        })
        .create();

    tokio::select! {
        _ = app.scope(async || cache::has("key").await) => panic!("the store's driver is still waiting"),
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
    panic!("the application outlived the store build nobody awaited");
}
