//! The Redis cache driver, against the server in `LARAVEL_TEST_REDIS_URL`.

use std::time::Duration;

use laravel::Application;
use laravel::cache::{CacheManager, Repository};
use laravel::config::Env;
use laravel::config::cache::StoreConfig;
use laravel::config::redis::ConnectionConfig;
use laravel::redis::{Commands, Connection, RedisManager, client};

use crate::redis::{key, server};
use crate::support::Lines;

const MINUTE: Duration = Duration::from_secs(60);
const HOUR: Duration = Duration::from_secs(60 * 60);

/// An application whose default store is `store`, with its own cache prefix. Its `cache` connection is
/// database 13, which only these tests flush, and its `default` connection, for locks, is database 14. Its
/// `failover` store tries the `redis` store, then the `memory` store.
fn application(store: &str, prefix: &str) -> Application {
    let (url, prefix) = (server(), prefix.to_owned());

    Application::configure()
        .replace_env(Env::from_iter([("CACHE_STORE", store)]))
        .with_config(move |config, _| {
            config.cache.prefix = prefix;
            config
                .redis
                .add_connection("default", ConnectionConfig::new(url.clone()).database(14));
            config
                .redis
                .add_connection("cache", ConnectionConfig::new(url).database(13));
            config
                .cache
                .add_store("failover", StoreConfig::failover(["redis", "memory"]));
        })
        .create()
}

async fn stores(app: &Application) -> laravel::Result<(Repository, Connection, Connection)> {
    let redis = app.resolve::<RedisManager>().await;

    Ok((
        app.resolve::<CacheManager>().await.default_store()?,
        redis.connection("cache")?,
        redis.connection("default")?,
    ))
}

async fn expires_in(connection: &mut Connection, key: &str) -> i64 {
    client::cmd("PTTL").arg(key).query_async(connection).await.unwrap()
}

#[tokio::test]
#[ignore = "requires LARAVEL_TEST_REDIS_URL pointing to a disposable Redis server"]
async fn values_are_kept_on_the_cache_connection_under_the_prefix() -> laravel::Result<()> {
    let prefix = key("cache");
    let app = application("redis", &prefix);

    app.scope(async || values_contract(&app, &prefix).await).await
}

async fn values_contract(app: &Application, prefix: &str) -> laravel::Result<()> {
    let (cache, mut values, mut locks) = stores(app).await?;
    let raw = |key: &str| format!("{prefix}{key}");

    cache.put("user", vec!["Taylor"], MINUTE).await?;
    assert_eq!(cache.get::<Vec<String>>("user").await?, Some(vec!["Taylor".to_owned()]));
    assert!(cache.get::<i64>("user").await.is_err());
    assert_eq!(values.get(raw("user")).await?.as_deref(), Some(r#"["Taylor"]"#));
    assert!((59_000..=60_000).contains(&expires_in(&mut values, &raw("user")).await));
    assert!(
        !locks.exists(raw("user")).await?,
        "values aren't on the lock connection"
    );

    assert!(cache.add("claim", "first", MINUTE).await?);
    assert!(!cache.add("claim", "second", MINUTE).await?);
    assert_eq!(cache.get::<String>("claim").await?.as_deref(), Some("first"));

    assert_eq!(cache.increment("missing", 1).await?, None);
    assert!(
        !values.exists(raw("missing")).await?,
        "incrementing never creates a key"
    );
    assert_eq!(cache.increment_or_add("visits", 3, MINUTE).await?, 3);
    assert_eq!(cache.increment_or_add("visits", 2, HOUR).await?, 5);
    assert_eq!(cache.decrement("visits", 1).await?, Some(4));
    assert!(
        (59_000..=60_000).contains(&expires_in(&mut values, &raw("visits")).await),
        "counters keep the expiry they were added with"
    );
    assert!(cache.increment("user", 1).await.is_err());
    cache.put("big", i64::MAX, MINUTE).await?;
    assert!(cache.increment("big", 1).await.is_err());

    cache.put_many([("a", 1), ("b", 2)], MINUTE).await?;
    assert_eq!(
        cache.many::<i64>(["b", "missing", "a"]).await?,
        [Some(2), None, Some(1)]
    );

    assert!(cache.touch("a", HOUR).await?);
    assert!((59 * 60 * 1000..=60 * 60 * 1000).contains(&expires_in(&mut values, &raw("a")).await));
    assert!(!cache.touch("missing", HOUR).await?);

    cache.put("forever", 1, Duration::MAX).await?;
    cache.put_many([("eternal", 1)], Duration::MAX).await?;
    assert!(cache.add("claimed forever", 1, Duration::MAX).await?);
    assert_eq!(cache.increment_or_add("counted forever", 1, Duration::MAX).await?, 1);
    assert!(cache.touch("a", Duration::MAX).await?);
    for key in ["forever", "eternal", "claimed forever", "counted forever", "a"] {
        assert!(expires_in(&mut values, &raw(key)).await > 1_000_000_000_000_000);
    }

    cache.put("brief", true, Duration::from_millis(50)).await?;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(cache.get::<bool>("brief").await?, None);

    assert!(cache.forget("a").await?);
    assert!(!cache.forget("a").await?);

    let lock = cache.lock("reports", MINUTE);
    assert!(lock.acquire().await?);
    cache.flush().await?;
    assert_eq!(cache.get::<i64>("b").await?, None);
    assert!(lock.is_owned().await?, "flushing keeps locks on the lock connection");
    lock.release().await?;

    crate::cache::concurrency_contract().await
}

#[tokio::test]
#[ignore = "requires LARAVEL_TEST_REDIS_URL pointing to a disposable Redis server"]
async fn locks_are_kept_on_the_lock_connection_under_the_prefix() -> laravel::Result<()> {
    let prefix = key("cache");
    let app = application("redis", &prefix);

    app.scope(async || locks_contract(&app, &prefix).await).await
}

async fn locks_contract(app: &Application, prefix: &str) -> laravel::Result<()> {
    let (cache, mut values, mut locks) = stores(app).await?;
    let raw = format!("{prefix}reports");

    let first = cache.lock("reports", MINUTE);
    let second = cache.lock("reports", MINUTE);
    assert!(first.acquire().await?);
    assert!(!second.acquire().await?);
    assert!(!first.acquire().await?, "an owner can't acquire a lock it holds");
    assert_eq!(locks.get(raw.as_str()).await?.as_deref(), Some(first.owner()));
    assert!(
        !values.exists(raw.as_str()).await?,
        "locks aren't on the cache connection"
    );
    assert!((59_000..=60_000).contains(&expires_in(&mut locks, &raw).await));

    assert!(!second.release().await?);
    assert!(!second.refresh().await?);
    assert!(first.is_owned().await? && !second.is_owned().await?);

    let restored = cache.restore_lock("reports", first.owner());
    assert!(restored.refresh_for(HOUR).await?);
    assert!((59 * 60 * 1000..=60 * 60 * 1000).contains(&expires_in(&mut locks, &raw).await));

    assert!(restored.release().await?);
    assert!(!first.is_locked().await?);

    assert!(second.acquire().await?);
    first.force_release().await?;
    assert!(!second.is_locked().await?);

    let forever = cache.lock("forever", Duration::MAX);
    assert!(forever.acquire().await?);
    assert!(forever.refresh_for(Duration::MAX).await?);
    assert!(forever.release().await?);

    Ok(())
}

#[tokio::test]
#[ignore = "requires LARAVEL_TEST_REDIS_CLUSTER_URL pointing to a node of a disposable Redis Cluster"]
async fn values_spread_across_the_nodes_of_a_cluster() -> laravel::Result<()> {
    let node = std::env::var("LARAVEL_TEST_REDIS_CLUSTER_URL")
        .expect("LARAVEL_TEST_REDIS_CLUSTER_URL points to a cluster node");
    let prefix = key("cache");
    let app = Application::configure()
        .replace_env(Env::from_iter([("CACHE_STORE", "redis")]))
        .with_config(move |config, _| {
            config.cache.prefix = prefix;
            config
                .redis
                .add_connection("cache", ConnectionConfig::cluster([node.clone()]));
            config
                .redis
                .add_connection("default", ConnectionConfig::cluster([node]));
        })
        .create();

    app.scope(async || {
        let cache = app.resolve::<CacheManager>().await.default_store()?;
        let keys: Vec<String> = (0..20).map(|i| format!("key:{i}")).collect();

        cache.put_many(keys.iter().zip(0..), MINUTE).await?;
        assert_eq!(cache.many::<i64>(&keys).await?, (0..20).map(Some).collect::<Vec<_>>());
        assert_eq!(cache.increment_or_add("visits", 2, MINUTE).await?, 2);
        assert!(cache.lock("reports", MINUTE).get(|| async { Ok(()) }).await?.is_some());

        for key in keys.iter().chain([&"visits".to_owned()]) {
            cache.forget(key).await?;
        }

        Ok(())
    })
    .await
}

#[tokio::test]
#[ignore = "requires LARAVEL_TEST_REDIS_URL pointing to a disposable Redis server"]
async fn counters_that_arent_integers_are_errors_a_failover_store_returns() -> laravel::Result<()> {
    let app = application("failover", &key("cache"));

    app.scope(async || {
        laravel::cache::put("visits", "many", MINUTE).await?;
        let error = laravel::cache::increment("visits", 1).await.unwrap_err();
        assert!(error.to_string().contains("isn't an integer"), "{error}");
        let error = laravel::cache::increment_or_add("visits", 1, MINUTE).await.unwrap_err();
        assert!(error.to_string().contains("isn't an integer"), "{error}");

        laravel::cache::put("visits", i64::MAX, MINUTE).await?;
        let error = laravel::cache::increment("visits", 1).await.unwrap_err();
        assert!(error.to_string().contains("overflows"), "{error}");

        assert!(
            !laravel::cache::store("memory")?.has("visits").await?,
            "the memory store wasn't used"
        );
        Ok(())
    })
    .await
}

#[tokio::test]
async fn failures_name_the_redis_connection_that_failed() -> laravel::Result<()> {
    let app = Application::configure()
        .replace_env(Env::from_iter([("CACHE_STORE", "redis")]))
        .with_config(|config, _| {
            config
                .redis
                .add_connection("cache", ConnectionConfig::new("redis://127.0.0.1:1"))
                .add_connection("default", ConnectionConfig::new("redis://127.0.0.1:1"));
        })
        .create();

    app.scope(async || {
        let lock = laravel::cache::lock("reports", MINUTE)?;
        let (read, locked) = tokio::join!(laravel::cache::get::<String>("name"), lock.acquire());

        let read = read.unwrap_err().to_string();
        assert!(read.starts_with("Redis connection `cache` failed: "), "{read}");
        let locked = locked.unwrap_err().to_string();
        assert!(locked.starts_with("Redis connection `default` failed: "), "{locked}");
        Ok(())
    })
    .await
}

#[tokio::test]
#[ignore = "requires LARAVEL_TEST_REDIS_URL pointing to a disposable Redis server"]
async fn the_schedulers_locks_are_untraced_but_its_filters_are_not() {
    use std::sync::{Arc, Mutex};

    use laravel::testing::MakesConsoleRequests;
    use tracing_subscriber::layer::{Context, SubscriberExt};
    use tracing_subscriber::registry::LookupSpan;

    /// Each Redis command's span, its command, and whether it runs inside an untraced span.
    #[derive(Clone, Default)]
    struct Commands(Arc<Mutex<Vec<(tracing::span::Id, String, bool)>>>);

    impl<S: tracing::Subscriber + for<'a> LookupSpan<'a>> tracing_subscriber::Layer<S> for Commands {
        fn on_new_span(&self, attrs: &tracing::span::Attributes<'_>, id: &tracing::span::Id, ctx: Context<'_, S>) {
            if attrs.metadata().target() == "laravel::redis" {
                let span = ctx.span(id).unwrap();
                let untraced = span.scope().skip(1).any(|ancestor| ancestor.name() == "untraced");
                self.0.lock().unwrap().push((id.clone(), String::new(), untraced));
            }
        }

        fn on_record(&self, id: &tracing::span::Id, values: &tracing::span::Record<'_>, _: Context<'_, S>) {
            let mut commands = self.0.lock().unwrap();
            if let Some((_, name, _)) = commands.iter_mut().find(|(span, ..)| span == id) {
                values.record(&mut |field: &tracing::field::Field, value: &dyn std::fmt::Debug| {
                    if field.name() == "db.operation.name" {
                        *name = format!("{value:?}").trim_matches('"').to_owned();
                    }
                });
            }
        }
    }

    let (url, prefix) = (server(), key("schedule"));
    let flag = format!("{prefix}:flag");
    let app = Application::configure()
        .replace_env(Env::from_iter([("CACHE_STORE", "redis")]))
        .with_config(move |config, _| {
            config.cache.prefix = prefix;
            config
                .redis
                .add_connection("default", ConnectionConfig::new(url.clone()).database(14));
            config
                .redis
                .add_connection("cache", ConnectionConfig::new(url).database(13));
        })
        .with_schedule(move |schedule, _| {
            schedule
                .call(|| async {})
                .name("locked")
                .without_overlapping()
                .on_one_runner()
                .when(move || {
                    let flag = flag.clone();
                    async move {
                        let flagged: Option<String> = laravel::redis::get(flag).await?;
                        Ok(flagged.is_none())
                    }
                });
        })
        .create();

    // `Lines` registers a second subscriber, so other tests' threads don't cache Redis's spans as disabled...
    let (_lines, _capture) = Lines::capture();
    let commands = Commands::default();
    let _guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(commands.clone()));
    app.command("schedule:run").await.assert_successful();

    let commands: Vec<_> = commands
        .0
        .lock()
        .unwrap()
        .iter()
        .map(|(_, name, untraced)| (name.clone(), *untraced))
        .collect();
    let traced: Vec<_> = commands
        .iter()
        .filter(|(_, untraced)| !untraced)
        .map(|(name, _)| name)
        .collect();
    assert_eq!(traced, ["GET"], "only the filter's command is traced: {commands:?}");
    assert!(
        commands.iter().filter(|(_, untraced)| *untraced).count() >= 3,
        "the claim, the lock, and its release ran: {commands:?}"
    );
}
