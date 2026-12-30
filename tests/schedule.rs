use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use laravel::Application;
use laravel::config::{Config, Env, Section};
use laravel::console::{Console, clap};
use laravel::container::{Inject, Registrar};
use laravel::event::Event;
use laravel::foundation::{ApplicationBuilder, ServiceProvider, StartupError};
use laravel::schedule::events::{
    ScheduledTaskFailed, ScheduledTaskFinished, ScheduledTaskSkipped, ScheduledTaskStarting,
};
use laravel::schedule::{self, Schedule, TaskResult, Weekday};
use laravel::testing::MakesConsoleRequests;
use laravel::time::Timestamp;

use crate::queue::Records;

fn configure() -> ApplicationBuilder {
    Application::configure()
        .replace_env(Env::default())
        .with_services(|app| {
            app.instance(Records::default());
        })
}

fn at(app: &Application, time: &str) {
    app.travel_to(time.parse::<Timestamp>().unwrap());
}

async fn records(app: &Application) -> Vec<String> {
    app.resolve::<Records>().await.all()
}

fn coordinated(store: laravel::cache::MemoryStore) -> ApplicationBuilder {
    configure()
        .with_config(|config, _| {
            config.cache.default = "shared".to_owned();
            config
                .cache
                .add_store("shared", laravel::config::cache::StoreConfig::custom("shared"));
        })
        .with_services(move |app| {
            app.cache().extend("shared", move |_, _| {
                let store = store.clone();
                async move { Ok(store) }
            });
        })
}

#[tokio::test]
async fn each_task_runs_in_a_span_inside_the_commands() {
    let (lines, _guard) = crate::support::Lines::capture();
    let app = configure()
        .with_schedule(|schedule, _| {
            schedule
                .call(|| async { tracing::info!("heartbeat") })
                .every_minute()
                .name("heartbeat");
        })
        .create();

    app.command("schedule:run").await.assert_successful();

    assert_eq!(
        lines.find("heartbeat")["spans"],
        serde_json::json!([
            {
                "name": "command",
                "command": "schedule:run",
                "otel.name": "schedule:run",
                "sentry.name": "schedule:run",
                "sentry.op": "console.command",
            },
            {
                "name": "scheduled_task",
                "task": "heartbeat",
                "otel.name": "heartbeat",
                "sentry.name": "heartbeat",
                "sentry.op": "schedule.task",
            },
        ])
    );
}

#[tokio::test]
async fn overlap_locks_cover_completion_hooks_across_minutes_and_release_after_panics() {
    use std::time::Duration;
    use tokio::sync::Notify;

    async fn panic_completion() {
        panic!("completion failed");
    }

    let store = laravel::cache::MemoryStore::default();
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let owner = coordinated(store.clone())
        .with_schedule({
            let entered = Arc::clone(&entered);
            let release = Arc::clone(&release);
            move |schedule, _| {
                schedule
                    .call(|records: Inject<Records>| async move { records.push("body") })
                    .name("sync")
                    .without_overlapping()
                    .after(move |_: Event<TaskResult>| {
                        let entered = Arc::clone(&entered);
                        let release = Arc::clone(&release);
                        async move {
                            entered.notify_one();
                            release.notified().await;
                            panic_completion().await;
                        }
                    });
            }
        })
        .create();
    let contender = coordinated(store)
        .with_schedule(|schedule, _| {
            schedule
                .call(|records: Inject<Records>| async move { records.push("body") })
                .name("sync")
                .without_overlapping()
                .before(|records: Inject<Records>| async move { records.push("before") })
                .after(|_: Event<TaskResult>, records: Inject<Records>| async move { records.push("after") });
        })
        .with_events(|events, _| {
            events.listen(|_: Event<ScheduledTaskSkipped>, records: Inject<Records>| async move {
                records.push("skip");
            });
        })
        .create();
    at(&owner, "2026-10-05T12:00:00Z");
    at(&contender, "2026-10-05T12:01:00Z");
    let run = tokio::spawn({
        let owner = owner.clone();
        async move { owner.command("schedule:run").await }
    });
    tokio::time::timeout(Duration::from_secs(5), entered.notified())
        .await
        .unwrap();
    let listing = contender.command("schedule:list --json").await;
    listing.assert_successful();
    let listing: serde_json::Value = serde_json::from_str(listing.output()).unwrap();
    assert_eq!(listing[0]["has_mutex"], true);
    let text = contender.command("schedule:list").await;
    text.assert_successful().assert_output_contains("sync [locked]");
    assert!(!text.output().contains("Mutex"));
    contender.command("schedule:run").await.assert_successful();
    assert_eq!(records(&contender).await, ["skip"]);
    release.notify_one();
    tokio::time::timeout(Duration::from_secs(5), run)
        .await
        .unwrap()
        .unwrap()
        .assert_exit_code(1);
    contender.command("schedule:run").await.assert_successful();
    assert_eq!(records(&contender).await, ["skip", "before", "body", "after"]);
    let listing = contender.command("schedule:list --json").await;
    let listing: serde_json::Value = serde_json::from_str(listing.output()).unwrap();
    assert_eq!(listing[0]["has_mutex"], false);
    let text = contender.command("schedule:list").await;
    text.assert_successful();
    assert!(!text.output().contains("[locked]"));
}

#[tokio::test]
async fn clear_cache_is_targeted_and_old_owners_cannot_release_replacement_locks() -> laravel::Result<()> {
    use laravel::cache::{self, CacheManager};
    use std::time::Duration;
    use tokio::sync::Notify;

    let store = laravel::cache::MemoryStore::default();
    let mut apps = Vec::new();
    let mut signals = Vec::new();
    for _ in 0..2 {
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        signals.push((Arc::clone(&entered), Arc::clone(&release)));
        apps.push(
            coordinated(store.clone())
                .with_schedule(move |schedule, _| {
                    schedule
                        .call(|records: Inject<Records>| async move { records.push("body") })
                        .name("sync")
                        .without_overlapping()
                        .on_one_runner()
                        .after(move |_: Event<TaskResult>| {
                            let entered = Arc::clone(&entered);
                            let release = Arc::clone(&release);
                            async move {
                                entered.notify_one();
                                release.notified().await;
                            }
                        });
                })
                .create(),
        );
    }
    at(&apps[0], "2026-10-05T12:00:00Z");
    at(&apps[1], "2026-10-05T12:01:00Z");
    let repository = apps[0].resolve::<CacheManager>().await.default_store()?;
    apps[0]
        .scope(async || cache::put("user", "Taylor", Duration::from_secs(86_400)).await)
        .await?;
    let unrelated = repository.lock("unrelated", Duration::from_secs(86_400));
    assert!(apps[0].scope(async || unrelated.acquire().await).await?);
    let first = tokio::spawn({
        let app = apps[0].clone();
        async move { app.command("schedule:run").await }
    });
    tokio::time::timeout(Duration::from_secs(5), signals[0].0.notified())
        .await
        .unwrap();
    apps[1].command("schedule:run").await.assert_successful();
    assert!(records(&apps[1]).await.is_empty());
    let cleared = apps[1].command("schedule:clear-cache").await;
    cleared.assert_successful();
    assert_eq!(cleared.output(), "");
    assert_eq!(cleared.error_output(), "Overlap lock cleared for `sync`.\n");
    let second = tokio::spawn({
        let app = apps[1].clone();
        async move { app.command("schedule:run").await }
    });
    tokio::time::timeout(Duration::from_secs(5), signals[1].0.notified())
        .await
        .unwrap();
    signals[0].1.notify_one();
    tokio::time::timeout(Duration::from_secs(5), first)
        .await
        .unwrap()
        .unwrap()
        .assert_successful();
    let listing = apps[1].command("schedule:list --json").await;
    let listing: serde_json::Value = serde_json::from_str(listing.output()).unwrap();
    assert_eq!(
        listing[0]["has_mutex"], true,
        "old owners must not release replacement locks"
    );
    signals[1].1.notify_one();
    tokio::time::timeout(Duration::from_secs(5), second)
        .await
        .unwrap()
        .unwrap()
        .assert_successful();
    apps[1]
        .command("schedule:clear-cache")
        .await
        .assert_successful()
        .assert_error_output_contains("No overlap locks found.");
    apps[1].command("schedule:run").await.assert_successful();
    assert_eq!(
        records(&apps[1]).await,
        ["body"],
        "clearing overlap locks must retain election claims"
    );
    let user = apps[0].scope(async || repository.get::<String>("user").await).await?;
    assert_eq!(user.as_deref(), Some("Taylor"));
    assert!(apps[0].scope(async || unrelated.is_owned().await).await?);
    Ok(())
}

#[tokio::test]
async fn overlap_leases_expire_at_the_default_or_explicit_duration() {
    use std::time::Duration;
    use tokio::sync::Notify;

    for duration in [None, Some(Duration::from_secs(120))] {
        let store = laravel::cache::MemoryStore::default();
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let owner = coordinated(store.clone())
            .with_schedule({
                let entered = Arc::clone(&entered);
                let release = Arc::clone(&release);
                move |schedule, _| {
                    let task = schedule.call(move || {
                        let entered = Arc::clone(&entered);
                        let release = Arc::clone(&release);
                        async move {
                            entered.notify_one();
                            release.notified().await;
                        }
                    });
                    task.name("sync").without_overlapping();
                    if let Some(duration) = duration {
                        task.without_overlapping_for(duration);
                    }
                }
            })
            .create();
        let contender = coordinated(store)
            .with_schedule(move |schedule, _| {
                let task = schedule.call(|records: Inject<Records>| async move { records.push("body") });
                task.name("sync").without_overlapping();
                if let Some(duration) = duration {
                    task.without_overlapping_for(duration);
                }
            })
            .create();
        at(&owner, "2026-10-05T12:00:00Z");
        at(&contender, "2026-10-05T12:00:00Z");
        let run = tokio::spawn({
            let owner = owner.clone();
            async move { owner.command("schedule:run").await }
        });
        tokio::time::timeout(Duration::from_secs(5), entered.notified())
            .await
            .unwrap();
        let duration = duration.unwrap_or(Duration::from_secs(86_400));
        contender.travel(duration - Duration::from_secs(1));
        contender.command("schedule:run").await.assert_successful();
        assert!(records(&contender).await.is_empty());
        contender.travel(Duration::from_secs(1));
        contender.command("schedule:run").await.assert_successful();
        assert_eq!(records(&contender).await, ["body"]);
        release.notify_one();
        tokio::time::timeout(Duration::from_secs(5), run)
            .await
            .unwrap()
            .unwrap()
            .assert_successful();
    }
}

#[tokio::test]
async fn one_server_elects_one_invocation_per_minute_and_keeps_claims_after_failure() {
    let store = laravel::cache::MemoryStore::default();
    let first = coordinated(store.clone())
        .with_schedule(|schedule, _| {
            schedule
                .call(|records: Inject<Records>| async move {
                    records.push("first");
                    Err(laravel::abort_with(500, "task failed"))
                })
                .name("report")
                .on_one_runner();
        })
        .create();
    let second = coordinated(store)
        .with_schedule(|schedule, _| {
            schedule
                .call(|records: Inject<Records>| async move { records.push("second") })
                .on_one_runner()
                .name("report");
        })
        .with_events(|events, _| {
            events.listen(|_: Event<ScheduledTaskSkipped>, records: Inject<Records>| async move {
                records.push("skipped");
            });
        })
        .create();
    at(&first, "2026-10-05T12:00:03Z");
    at(&second, "2026-10-05T12:00:47Z");
    first.command("schedule:run").await.assert_exit_code(1);
    second.command("schedule:run").await.assert_successful();
    first.command("schedule:run").await.assert_successful();
    assert_eq!(records(&first).await, ["first"]);
    assert_eq!(records(&second).await, ["skipped"]);

    at(&second, "2026-10-05T12:01:00Z");
    second.command("schedule:run").await.assert_successful();
    assert_eq!(records(&second).await, ["skipped", "second"]);
    let listing = second.command("schedule:list --json").await;
    listing.assert_successful();
    let listing: serde_json::Value = serde_json::from_str(listing.output()).unwrap();
    assert_eq!(listing[0]["on_one_server"], true);
    assert_eq!(listing[0]["has_mutex"], false);
}

#[tokio::test(start_paused = true)]
async fn one_server_concurrent_invocations_keep_all_repeats_on_the_winner() {
    let store = laravel::cache::MemoryStore::default();
    let mut apps = Vec::new();
    for _ in 0..4 {
        apps.push(
            coordinated(store.clone())
                .with_schedule(|schedule, _| {
                    schedule
                        .call(|records: Inject<Records>| async move { records.push("tick") })
                        .name("heartbeat")
                        .every_second()
                        .on_one_runner();
                })
                .create(),
        );
    }
    for app in &apps {
        at(app, "2026-10-05T12:00:57.250Z");
    }
    futures_util::future::join_all(apps.iter().map(|app| async {
        app.command("schedule:run").await.assert_successful();
    }))
    .await;
    let mut counts = Vec::new();
    for app in &apps {
        counts.push(records(app).await.len());
        app.command("schedule:run").await.assert_successful();
        assert_eq!(records(app).await.len(), *counts.last().unwrap());
    }
    counts.sort();
    assert_eq!(counts, [0, 0, 0, 3]);
}

#[tokio::test]
async fn one_server_filters_do_not_claim_a_minute_and_cache_failures_fail_closed() {
    let store = laravel::cache::MemoryStore::default();
    let skipped = coordinated(store.clone())
        .with_schedule(|schedule, _| {
            schedule
                .call(|| async {})
                .name("report")
                .on_one_runner()
                .when(|| async { false });
        })
        .create();
    let winner = coordinated(store)
        .with_schedule(|schedule, _| {
            schedule
                .call(|records: Inject<Records>| async move { records.push("winner") })
                .name("report")
                .on_one_runner();
        })
        .create();
    at(&skipped, "2026-10-05T12:00:00Z");
    at(&winner, "2026-10-05T12:00:00Z");
    skipped.command("schedule:run").await.assert_successful();
    winner.command("schedule:run").await.assert_successful();
    assert_eq!(records(&winner).await, ["winner"]);

    let failed = configure()
        .with_schedule(|schedule, _| {
            schedule.use_cache("missing");
            schedule
                .call(|records: Inject<Records>| async move { records.push("must-not-run") })
                .name("report")
                .on_one_runner();
            schedule.call(|records: Inject<Records>| async move { records.push("unprotected") });
        })
        .with_events(|events, _| {
            events.listen(|_: Event<ScheduledTaskFailed>, records: Inject<Records>| async move {
                records.push("failed");
            });
        })
        .create();
    at(&failed, "2026-10-05T12:00:00Z");
    failed.command("schedule:list --json").await.assert_successful();
    failed.command("schedule:run").await.assert_exit_code(1);
    let mut log = records(&failed).await;
    log.sort();
    assert_eq!(log, ["failed", "unprotected"]);
}

#[test]
fn one_server_callbacks_require_nonempty_explicit_names() {
    for name in [None, Some("")] {
        let error = configure()
            .with_schedule(move |schedule, _| {
                let task = schedule.call(|| async {}).on_one_runner();
                if let Some(name) = name {
                    task.name(name);
                }
            })
            .try_create()
            .unwrap_err();
        assert!(matches!(error, StartupError::Schedule(_)));
        assert!(error.to_string().contains("nonempty explicit name"));
    }
}

#[test]
fn callbacks_that_inject_an_unregistered_service_fail_startup() {
    struct Reports;
    let schedules: [fn(&mut laravel::schedule::Schedule); 4] = [
        |schedule| {
            schedule.call(|_: Inject<Reports>| async {}).name("nightly");
        },
        |schedule| {
            schedule
                .call(|| async {})
                .before(|_: Inject<Reports>| async {})
                .name("nightly");
        },
        |schedule| {
            schedule
                .call(|| async {})
                .when(|_: Inject<Reports>| async { true })
                .name("nightly");
        },
        |schedule| {
            schedule
                .call(|| async {})
                .skip(|_: Inject<Reports>| async { false })
                .name("nightly");
        },
    ];
    for define in schedules {
        let error = configure()
            .with_schedule(move |schedule, _| define(schedule))
            .try_create()
            .unwrap_err();
        assert!(matches!(error, StartupError::Schedule(_)));
        assert!(
            error
                .to_string()
                .contains("::Reports` service, which the scheduled task `nightly` needs"),
            "{error}"
        );
    }

    configure()
        .with_schedule(|schedule, _| {
            schedule.call(|_: Inject<Reports>| async {}).name("nightly");
        })
        .with_services(|app| {
            app.instance(Reports);
        })
        .try_create()
        .expect("a registered service satisfies the task");
}

#[cfg(feature = "database-sqlite")]
#[tokio::test]
async fn one_server_uses_shared_database_locks_and_distinguishes_process_definitions() -> laravel::Result<()> {
    use laravel::config::database::ConnectionConfig;
    use laravel::db::DatabaseManager;

    let directory = tempfile::tempdir()?;
    let url = format!("sqlite://{}?mode=rwc", directory.path().join("cache.sqlite").display());
    let mut apps = Vec::new();
    for _ in 0..2 {
        let url = url.clone();
        apps.push(
            configure()
                .with_config(move |config, _| {
                    config.database.add_connection("elections", ConnectionConfig::new(url));
                    config.cache.default = "discard".to_owned();
                    config.cache.add_store(
                        "elections",
                        laravel::config::cache::DatabaseStore::new()
                            .connection("elections")
                            .without_pruning(),
                    );
                })
                .with_commands(|commands, _| {
                    commands.add::<Greet>();
                })
                .with_schedule(|schedule, _| {
                    schedule.use_cache("elections");
                    for label in ["Taylor", "Jess", "named", "hourly"] {
                        let task = schedule.command("greet");
                        task.args([if label == "Jess" { "Jess" } else { "Taylor" }]);
                        if label == "named" {
                            task.name("another-greeting");
                        } else if label == "hourly" {
                            task.hourly();
                        }
                        task.on_one_runner()
                            .after(move |_: Event<TaskResult>, records: Inject<Records>| async move {
                                records.push(label);
                            });
                    }
                    schedule.shell("echo done").on_one_runner().after(
                        |_: Event<TaskResult>, records: Inject<Records>| async move {
                            records.push("shell");
                        },
                    );
                })
                .create(),
        );
    }
    let connection = apps[0].resolve::<DatabaseManager>().await.connection("elections")?;
    connection
        .query("CREATE TABLE cache_locks (key TEXT PRIMARY KEY, owner TEXT NOT NULL, expiration TIMESTAMP(6) NOT NULL)")
        .statement()
        .await?;
    for app in &apps {
        at(app, "2026-10-05T12:00:00Z");
    }
    let (first, second) = tokio::join!(apps[0].command("schedule:run"), apps[1].command("schedule:run"));
    first.assert_successful();
    second.assert_successful();
    let mut log = records(&apps[0]).await;
    log.extend(records(&apps[1]).await);
    log.sort();
    assert_eq!(log, ["Jess", "Taylor", "hourly", "named", "shell"]);

    connection.query("DROP TABLE cache_locks").statement().await?;
    for app in &apps {
        at(app, "2026-10-05T13:00:00Z");
        app.command("schedule:list --json").await.assert_successful();
        app.command("schedule:run").await.assert_exit_code(1);
    }
    let mut after = records(&apps[0]).await;
    after.extend(records(&apps[1]).await);
    after.sort();
    assert_eq!(
        after, log,
        "a cache backend failure must not run actions or completion hooks"
    );
    Ok(())
}

#[cfg(feature = "database-sqlite")]
#[tokio::test]
async fn overlap_backend_failures_fail_closed_and_release_errors_fail_the_invocation() -> laravel::Result<()> {
    use laravel::config::database::ConnectionConfig;
    use laravel::db::DatabaseManager;

    let directory = tempfile::tempdir()?;
    let url = format!(
        "sqlite://{}?mode=rwc",
        directory.path().join("overlap.sqlite").display()
    );
    let app = configure()
        .with_config(move |config, _| {
            config.database.add_connection("locks", ConnectionConfig::new(url));
            config.cache.default = "discard".to_owned();
            config.cache.add_store(
                "locks",
                laravel::config::cache::DatabaseStore::new()
                    .connection("locks")
                    .without_pruning(),
            );
        })
        .with_schedule(|schedule, _| {
            schedule.use_cache("locks");
            schedule
                .call(|db: Inject<DatabaseManager>, records: Inject<Records>| async move {
                    records.push("body");
                    db.connection("locks")?
                        .query("DROP TABLE cache_locks")
                        .statement()
                        .await?;
                    Ok(())
                })
                .name("break-backend")
                .without_overlapping();
        })
        .with_events(|events, _| {
            events.listen(
                |event: Event<ScheduledTaskFailed>, records: Inject<Records>| async move {
                    assert!(event.result.error.is_some());
                    records.push("failed");
                },
            );
        })
        .create();
    at(&app, "2026-10-05T12:00:00Z");
    app.command("schedule:run").await.assert_exit_code(1);
    assert_eq!(records(&app).await, ["failed"], "no lock table must prevent execution");
    app.command("schedule:list --json").await.assert_exit_code(1);
    app.command("schedule:clear-cache").await.assert_exit_code(1);
    app.resolve::<DatabaseManager>()
        .await
        .connection("locks")?
        .query("CREATE TABLE cache_locks (key TEXT PRIMARY KEY, owner TEXT NOT NULL, expiration TIMESTAMP(6) NOT NULL)")
        .statement()
        .await?;
    app.command("schedule:run").await.assert_exit_code(1);
    assert_eq!(
        records(&app).await,
        ["failed", "body", "failed"],
        "release failures must not report success"
    );
    Ok(())
}

struct Package;

impl ServiceProvider for Package {
    fn register(&self, app: &mut Registrar) {
        assert_eq!(app.config().app.name, "Configured");
        app.schedule()
            .call(|records: Inject<Records>| async move {
                records.push(format!("package:{}", laravel::config().app.name));
            })
            .name("package")
            .blocking();
    }
}

#[schedule::tasks]
fn discovered(schedule: &mut Schedule, config: &Config) {
    let name = format!("discovered:{}", config.app.name);
    schedule
        .call(move || {
            let name = name.clone();
            async move {
                laravel::resolve::<Records>().await?.push(name);
                laravel::Result::Ok(())
            }
        })
        .name("discovered")
        .blocking();
}

#[tokio::test]
async fn provider_discovered_and_application_tasks_use_final_config_and_execute_in_registration_order() {
    let app = configure()
        .with_config(|config, _| {
            config.app.name = "Configured".to_owned();
        })
        .with_providers(|providers| {
            providers.add(Package);
        })
        .with_services(|app| {
            app.discover(env!("CARGO_CRATE_NAME"));
        })
        .with_schedule(|schedule, config| {
            assert_eq!(config.app.name, "Configured");
            schedule
                .call(|records: Inject<Records>| async move {
                    tokio::task::yield_now().await;
                    records.push("application");
                })
                .name("application");
        })
        .create();
    app.command("schedule:run").await.assert_successful();
    assert_eq!(
        records(&app).await,
        ["package:Configured", "discovered:Configured", "application"]
    );
}

#[tokio::test]
async fn minute_matching_ignores_seconds_and_neither_replays_nor_deduplicates() {
    let count = Arc::new(AtomicUsize::new(0));
    let calls = Arc::clone(&count);
    let app = configure()
        .with_schedule(move |schedule, _| {
            schedule
                .call(move || {
                    calls.fetch_add(1, Ordering::SeqCst);
                    async {}
                })
                .name("five-minute")
                .every_five_minutes();
        })
        .create();
    at(&app, "2026-10-05T09:05:47Z");
    app.command("schedule:run").await.assert_successful();
    app.command("schedule:run").await.assert_successful();
    assert_eq!(count.load(Ordering::SeqCst), 2);
    at(&app, "2026-10-05T09:11:00Z");
    app.command("schedule:run")
        .await
        .assert_successful()
        .assert_error_output_contains("No scheduled tasks");
    assert_eq!(count.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn restricted_day_fields_use_union_even_with_wildcard_steps() {
    let app = configure()
        .with_schedule(|schedule, _| {
            schedule
                .call(|records: Inject<Records>| async move {
                    records.push("union");
                })
                .name("union")
                .cron("0 12 */2 * MON");
        })
        .create();
    for (time, expected) in [
        ("2026-10-05T12:00:39Z", 1),
        ("2026-10-07T12:00:00Z", 2),
        ("2026-10-12T12:00:00Z", 3),
        ("2026-10-06T12:00:00Z", 3),
        ("2026-10-07T12:01:00Z", 3),
    ] {
        at(&app, time);
        app.command("schedule:run").await.assert_successful();
        assert_eq!(records(&app).await.len(), expected, "{time}");
    }
    at(&app, "2026-10-06T12:00:00Z");
    let listing = app.command("schedule:list --json").await;
    let listing: serde_json::Value = serde_json::from_str(listing.output()).unwrap();
    assert_eq!(listing[0]["next_due_date"], "2026-10-07 12:00:00 +00:00");
}

#[tokio::test]
async fn tasks_have_fresh_contexts_and_once_memos() {
    async fn number() -> usize {
        laravel::once(|| async {
            laravel::resolve::<AtomicUsize>()
                .await
                .unwrap()
                .fetch_add(1, Ordering::SeqCst)
        })
        .await
    }
    let app = configure()
        .with_services(|services| {
            services.instance(AtomicUsize::new(0));
            services.instance(tokio::sync::Barrier::new(2));
        })
        .with_schedule(|schedule, _| {
            schedule
                .call(
                    |records: Inject<Records>, barrier: Inject<tokio::sync::Barrier>| async move {
                        let value = number().await;
                        assert_eq!(value, number().await);
                        laravel::context::add("task-only", "first");
                        records.push(value.to_string());
                        barrier.wait().await;
                    },
                )
                .name("first");
            schedule
                .call(
                    |records: Inject<Records>, barrier: Inject<tokio::sync::Barrier>| async move {
                        barrier.wait().await;
                        assert!(!laravel::context::has("task-only"));
                        assert!(!laravel::context::has("scheduled_task"));
                        records.push(number().await.to_string());
                    },
                )
                .name("second");
        })
        .create();
    tokio::time::timeout(std::time::Duration::from_secs(2), app.command("schedule:run"))
        .await
        .expect("both concurrent tasks must reach the barrier")
        .assert_successful();
    assert_eq!(records(&app).await, ["0", "1"]);
}

#[tokio::test]
async fn due_selection_and_time_windows_keep_the_starting_minute_after_a_task_crosses_it() {
    struct Advance(Mutex<Option<Application>>);
    let app = configure()
        .with_services(|services| {
            services.instance(Advance(Mutex::new(None)));
        })
        .with_schedule(|schedule, _| {
            schedule
                .call(|clock: Inject<Advance>| async move {
                    let app = clock.0.lock().unwrap().take().unwrap();
                    at(&app, "2026-10-05T09:01:00Z");
                })
                .name("advance")
                .blocking();
            schedule
                .call(|records: Inject<Records>| async move {
                    records.push("snapshot");
                })
                .name("snapshot")
                .daily_at("09:00")
                .between("09:00", "09:00");
            schedule
                .call(|records: Inject<Records>| async move {
                    records.push("not-due-at-start");
                })
                .name("later")
                .daily_at("09:01");
        })
        .create();
    *app.resolve::<Advance>().await.0.lock().unwrap() = Some(app.clone());
    at(&app, "2026-10-05T09:00:00Z");
    app.command("schedule:run").await.assert_successful();
    assert_eq!(records(&app).await, ["snapshot"]);
}

#[tokio::test]
async fn filters_use_utc_inclusive_overnight_windows_and_injected_services() {
    let app = configure()
        .with_schedule(|schedule, _| {
            schedule
                .call(|records: Inject<Records>| async move {
                    records.push("night");
                })
                .name("night")
                .between("23:00", "04:00")
                .when(|_: Inject<Records>| async { true })
                .skip(|| async { false });
            schedule
                .call(|records: Inject<Records>| async move {
                    records.push("day");
                })
                .name("day")
                .unless_between("23:00", "04:00");
            schedule
                .call(|records: Inject<Records>| async move {
                    records.push("excluded");
                })
                .environments(["staging"]);
            schedule
                .call(|records: Inject<Records>| async move {
                    records.push("false");
                })
                .when(|| async { false });
            schedule
                .call(|records: Inject<Records>| async move {
                    records.push("skip");
                })
                .skip(|| async { true });
        })
        .create();
    for (time, expected) in [
        ("2026-10-05T22:59:59Z", "day"),
        ("2026-10-05T23:00:00Z", "night"),
        ("2026-10-06T04:00:00Z", "night"),
        ("2026-10-06T04:00:00.250Z", "night"),
        ("2026-10-06T04:00:59Z", "night"),
        ("2026-10-06T04:01:00Z", "day"),
    ] {
        at(&app, time);
        app.command("schedule:run").await.assert_successful();
        assert_eq!(records(&app).await.last().unwrap(), expected, "{time}");
    }
    assert_eq!(records(&app).await, ["day", "night", "night", "night", "night", "day"]);
}

#[tokio::test]
async fn callbacks_and_filters_take_config_sections() {
    struct Digest {
        subject: &'static str,
        enabled: bool,
    }

    let app = configure()
        .with_config(|config, _| {
            config.set(Digest {
                subject: "Weekly digest",
                enabled: true,
            });
        })
        .with_schedule(|schedule, _| {
            schedule
                .call(|digest: Section<Digest>, records: Inject<Records>| async move {
                    records.push(digest.subject);
                })
                .when(|digest: Section<Digest>| async move { digest.enabled });
        })
        .create();

    app.command("schedule:run").await.assert_successful();

    assert_eq!(records(&app).await, ["Weekly digest"]);
}

#[tokio::test]
async fn failures_and_panics_do_not_stop_later_tasks_or_completion_hooks() {
    async fn panicking_task() {
        panic!("callback panic");
    }
    let app = configure()
        .with_schedule(|schedule, _| {
            schedule
                .call(panicking_task)
                .name("panic")
                .without_overlapping()
                .blocking()
                .after(|result: Event<TaskResult>, records: Inject<Records>| async move {
                    assert!(!result.succeeded());
                    records.push("after-panic");
                })
                .on_failure(|_: Event<TaskResult>, records: Inject<Records>| async move {
                    records.push("failed-panic");
                });
            schedule
                .call(|records: Inject<Records>| async move {
                    records.push("must-not-run");
                })
                .name("before-error")
                .without_overlapping()
                .blocking()
                .before(|| async { Err(laravel::abort_with(500, "before failed")) })
                .after(|_: Event<TaskResult>, records: Inject<Records>| async move {
                    records.push("after-before");
                });
            schedule
                .call(|| async {})
                .name("hook-error")
                .without_overlapping()
                .blocking()
                .after(|_: Event<TaskResult>| async { Err(laravel::abort_with(500, "after failed")) })
                .on_success(|result: Event<TaskResult>, records: Inject<Records>| async move {
                    assert!(result.succeeded());
                    records.push("success-after-hook-error");
                });
            schedule
                .call(|| async {})
                .name("filter-error")
                .blocking()
                .when(|| async { Err(laravel::abort_with(500, "filter failed")) });
            schedule
                .call(|records: Inject<Records>| async move {
                    records.push("last");
                })
                .name("last");
        })
        .create();
    app.command("schedule:run")
        .await
        .assert_exit_code(1)
        .assert_error_output_contains("callback panic")
        .assert_error_output_contains("before failed")
        .assert_error_output_contains("after failed")
        .assert_error_output_contains("filter failed");
    assert_eq!(
        records(&app).await,
        [
            "after-panic",
            "failed-panic",
            "after-before",
            "success-after-hook-error",
            "last"
        ]
    );
    let first = records(&app).await;
    app.command("schedule:run").await.assert_exit_code(1);
    assert_eq!(
        records(&app).await,
        first.iter().chain(&first).cloned().collect::<Vec<_>>(),
        "failed attempts must release their overlap locks"
    );
}

#[tokio::test]
async fn lifecycle_events_observe_execution_and_listener_failures_do_not_prevent_work() {
    let app = configure()
        .with_schedule(|schedule, _| {
            schedule
                .call(|records: Inject<Records>| async move {
                    records.push("body");
                })
                .name("success")
                .blocking();
            schedule
                .call(|| async {})
                .name("skipped")
                .blocking()
                .when(|| async { false });
            schedule
                .call(|| async { Err(laravel::abort_with(500, "failed")) })
                .name("failure");
        })
        .with_events(|events, _| {
            events.listen(
                |event: Event<ScheduledTaskStarting>, records: Inject<Records>| async move {
                    records.push(format!("start:{}", event.task.name));
                    if event.task.name == "success" {
                        return Err(laravel::abort_with(500, "observer failed"));
                    }
                    Ok(())
                },
            );
            events.listen(
                |event: Event<ScheduledTaskFinished>, records: Inject<Records>| async move {
                    records.push(format!("finish:{}", event.result.task.name));
                },
            );
            events.listen(
                |event: Event<ScheduledTaskSkipped>, records: Inject<Records>| async move {
                    records.push(format!("skip:{}", event.task.name));
                },
            );
            events.listen(
                |event: Event<ScheduledTaskFailed>, records: Inject<Records>| async move {
                    records.push(format!("fail:{}", event.result.task.name));
                },
            );
        })
        .create();
    app.command("schedule:run").await.assert_exit_code(1);
    assert_eq!(
        records(&app).await,
        [
            "start:success",
            "body",
            "finish:success",
            "skip:skipped",
            "start:failure",
            "finish:failure",
            "fail:failure"
        ]
    );
}

#[derive(clap::Parser)]
#[command(name = "greet", alias = "hello")]
struct Greet {
    name: String,
}

#[laravel::console::command]
impl Greet {
    async fn handle(self, console: &mut Console) -> laravel::Result<()> {
        console.line(format!("Hello, {}!", self.name));
        Ok(())
    }
}

#[tokio::test]
async fn application_commands_preserve_exact_arguments_and_write_or_append_output() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().to_owned();
    let app = configure()
        .with_config(move |config, _| {
            config.app.base_path = path;
        })
        .with_commands(|commands, _| {
            commands.add::<Greet>();
        })
        .with_schedule(|schedule, _| {
            schedule
                .command("hello")
                .args(["Taylor; $HOME"])
                .blocking()
                .send_output_to("greetings.txt");
            schedule
                .command("greet")
                .args(["--", "-Jess"])
                .append_output_to("greetings.txt")
                .on_success(async |result: Event<TaskResult>| -> laravel::Result<()> {
                    let output = result.output.as_ref().unwrap();
                    let expected = "Hello, Taylor; $HOME!\nHello, -Jess!\n";

                    assert!(output.path().ends_with("greetings.txt"));
                    assert_eq!(output.text().await?, expected);
                    assert_eq!(output.bytes().await?, expected.as_bytes());

                    let stream = output.stream().await?;
                    laravel::storage::disk("local")?
                        .write_stream("archived.txt", stream)
                        .await?;
                    assert_eq!(laravel::storage::disk("local")?.get("archived.txt").await?, expected);

                    Ok(())
                });
        })
        .create();
    for _ in 0..2 {
        app.command("schedule:run").await.assert_successful();
        assert_eq!(
            std::fs::read_to_string(directory.path().join("greetings.txt")).unwrap(),
            "Hello, Taylor; $HOME!\nHello, -Jess!\n"
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn external_processes_use_base_path_merge_output_and_report_nonzero_exit_codes() {
    let directory = tempfile::tempdir().unwrap();
    // A link avoids exec failing on a freshly written file another test's fork still holds open...
    std::os::unix::fs::symlink("/bin/sh", directory.path().join("shell")).unwrap();
    let path = directory.path().to_owned();
    let app = configure()
        .with_config(move |config, _| {
            config.app.base_path = path;
        })
        .with_schedule(|schedule, _| {
            schedule
                .exec("printf")
                .args(["%s", "literal; $HOME"])
                .blocking()
                .send_output_to("out.txt");
            schedule
                .exec("./shell")
                .args(["-c", "printf 'from base path' > relative"])
                .blocking();
            schedule
                .shell("printf ':stderr' >&2; printf ':stdout'; printf 'cwd' > marker; exit 7")
                .name("failure")
                .blocking()
                .append_output_to("out.txt")
                .on_failure(|result: Event<TaskResult>, records: Inject<Records>| async move {
                    assert_eq!(result.exit_code, Some(7));
                    records.push("exit-7");
                });
            schedule.exec("laravel-missing-program").name("missing");
            schedule
                .exec("printf")
                .args(["unwritten"])
                .name("unwritable")
                .send_output_to("logs/out.txt");
            schedule.call(|records: Inject<Records>| async move {
                records.push("last");
            });
        })
        .create();
    app.command("schedule:run")
        .await
        .assert_exit_code(1)
        .assert_error_output_contains("status 7")
        .assert_error_output_contains("missing failed  ")
        .assert_error_output_contains("\nfailed to start `laravel-missing-program`: ")
        .assert_error_output_contains(&format!(
            "\ncan't open the output file `{}`: ",
            directory.path().join("logs/out.txt").display()
        ));
    assert_eq!(
        std::fs::read_to_string(directory.path().join("out.txt")).unwrap(),
        "literal; $HOME:stderr:stdout"
    );
    assert_eq!(std::fs::read_to_string(directory.path().join("marker")).unwrap(), "cwd");
    assert_eq!(
        std::fs::read_to_string(directory.path().join("relative")).unwrap(),
        "from base path"
    );
    assert_eq!(records(&app).await, ["exit-7", "last"]);
}

#[tokio::test]
async fn definitions_and_listings_stay_in_utc_across_local_dst_transitions() {
    let app = configure()
        .replace_env(Env::from_iter([("APP_TIMEZONE", "America/New_York")]))
        .with_schedule(|schedule, _| {
            schedule
                .call(|records: Inject<Records>| async move {
                    records.push("fall");
                })
                .name("fall")
                .daily_at("01:30");
            schedule
                .call(|records: Inject<Records>| async move {
                    records.push("spring");
                })
                .name("spring")
                .daily_at("02:30");
        })
        .create();
    for time in [
        "2026-11-01T01:30:00Z",
        "2026-11-01T05:30:00Z",
        "2026-11-01T06:30:00Z",
        "2026-03-08T02:30:00Z",
        "2026-03-08T07:00:00Z",
        "2026-03-08T07:30:00Z",
    ] {
        at(&app, time);
        app.command("schedule:run").await.assert_successful();
    }
    assert_eq!(records(&app).await, ["fall", "spring"]);
    at(&app, "2026-11-01T05:31:00Z");
    let list = app.command("schedule:list --json").await;
    let list: serde_json::Value = serde_json::from_str(list.output()).unwrap();
    assert_eq!(list[0]["timezone"], "UTC");
    assert_eq!(list[0]["expression"], "30 1 * * *");
    assert_eq!(list[0]["next_due_date"], "2026-11-02 01:30:00 +00:00");
    at(&app, "2026-03-08T06:59:00Z");
    let list = app.command("schedule:list --json").await;
    let list: serde_json::Value = serde_json::from_str(list.output()).unwrap();
    assert_eq!(list[1]["next_due_date"], "2026-03-09 02:30:00 +00:00");
}

async fn prune() {}

#[tokio::test]
async fn closures_are_listed_by_where_theyre_scheduled_and_functions_by_their_path() {
    let line = line!() + 4;
    let app = configure()
        .with_schedule(|schedule, _| {
            schedule.call(prune).daily();
            schedule.call(|| async {}).hourly();
        })
        .create();

    let listing = app.command("schedule:list --json").await;
    let listing: serde_json::Value = serde_json::from_str(listing.output()).unwrap();

    assert_eq!(listing[0]["command"], "queue::schedule::prune");
    assert_eq!(listing[1]["command"], format!("Closure at: tests/schedule.rs:{line}"));
}

#[tokio::test]
async fn listing_respects_composed_frequencies_leap_days_and_empty_schedules() {
    let app = configure()
        .with_schedule(|schedule, _| {
            schedule.call(|| async {}).name("weekly").weekly().mondays().at("13:17");
            schedule.call(|| async {}).name("month-end").last_day_of_month("15:00");
            schedule.call(|| async {}).name("leap").yearly_on(2, 29, "09:00");
            schedule
                .call(|| async {})
                .name("month-days")
                .hourly()
                .days_of_month([1, 15]);
            schedule
                .call(|| async {})
                .name("weekly-on")
                .weekly_on(Weekday::Monday, "08:00");
            schedule
                .call(|| async {})
                .name("sun-wed")
                .daily()
                .days([Weekday::Sunday, Weekday::Wednesday]);
        })
        .create();
    at(&app, "2027-02-01T00:00:00Z");
    let listing = app.command("schedule:list --json").await;
    listing.assert_successful();
    assert_eq!(listing.output().lines().count(), 1);
    assert!(listing.error_output().is_empty());
    let listing: serde_json::Value = serde_json::from_str(listing.output()).unwrap();
    assert_eq!(listing[0]["expression"], "17 13 * * 1");
    assert_eq!(listing[0]["next_due_date"], "2027-02-01 13:17:00 +00:00");
    assert_eq!(listing[1]["next_due_date"], "2027-02-28 15:00:00 +00:00");
    assert_eq!(listing[2]["next_due_date"], "2028-02-29 09:00:00 +00:00");
    assert_eq!(listing[3]["expression"], "0 0 1,15 * *");
    assert_eq!(listing[3]["next_due_date"], "2027-02-15 00:00:00 +00:00");
    assert_eq!(listing[4]["expression"], "0 8 * * 1");
    assert_eq!(listing[4]["next_due_date"], "2027-02-01 08:00:00 +00:00");
    assert_eq!(listing[5]["expression"], "0 0 * * 0,3");
    assert_eq!(listing[5]["next_due_date"], "2027-02-03 00:00:00 +00:00");
    let empty = configure().create();
    empty
        .command("schedule:list --json")
        .await
        .assert_successful()
        .assert_output_contains("[]");
    let result = empty.command("schedule:list").await;
    result.assert_successful();
    assert!(result.output().is_empty());
    assert_eq!(result.error_output(), "No scheduled tasks found.\n");
}

#[tokio::test]
async fn json_listing_matches_classic_fixtures_without_evaluating_tasks_or_filters() {
    let fixtures: Vec<serde_json::Value> = serde_json::from_str(include_str!("fixtures/schedule-list.json")).unwrap();
    for fixture in fixtures {
        let expression = fixture["expression"].as_str().unwrap().to_owned();
        let seconds = fixture["repeat_seconds"].as_u64();
        let app = configure()
            .with_schedule(move |schedule, _| {
                let task = schedule.call(|| async { Err(laravel::abort_with(500, "must not execute")) });
                match seconds {
                    Some(1) => task.every_second(),
                    Some(2) => task.every_two_seconds(),
                    Some(5) => task.every_five_seconds(),
                    Some(10) => task.every_ten_seconds(),
                    Some(15) => task.every_fifteen_seconds(),
                    Some(20) => task.every_twenty_seconds(),
                    Some(30) => task.every_thirty_seconds(),
                    None => task,
                    _ => panic!("unsupported fixture interval"),
                }
                .name("probe")
                .cron(expression)
                .environments(["production", "staging"])
                .when(|| async { Err(laravel::abort_with(500, "must not evaluate")) });
            })
            .create();
        at(&app, fixture["now"].as_str().unwrap());
        let listing = app.command("schedule:list --json").await;
        listing.assert_successful();
        let listing: serde_json::Value = serde_json::from_str(listing.output()).unwrap();
        assert_eq!(
            listing, fixture["rows"],
            "{} / {}",
            fixture["now"], fixture["expression"]
        );
    }
}

#[tokio::test]
async fn listings_quote_command_arguments_and_keep_unnamed_descriptions_null() {
    async fn named_callback() {}
    let app = configure()
        .with_commands(|commands, _| {
            commands.add::<Greet>();
        })
        .with_schedule(|schedule, _| {
            schedule.command("greet").args(["O'Neil"]);
            schedule.exec("printf").args(["%s", "two words"]);
            schedule.shell("echo hello | cat").name("shell");
            schedule.call(named_callback);
        })
        .create();
    at(&app, "2026-10-05T08:00:30Z");
    let listing = app.command("schedule:list --json").await;
    listing.assert_successful();
    let rows: serde_json::Value = serde_json::from_str(listing.output()).unwrap();
    assert_eq!(rows[0]["command"], "app greet 'O'\\''Neil'");
    assert_eq!(rows[0]["description"], serde_json::Value::Null);
    assert_eq!(rows[0]["environments"], serde_json::json!([]));
    assert_eq!(rows[1]["command"], "printf '%s' 'two words'");
    assert_eq!(rows[2]["command"], "echo hello | cat");
    assert_eq!(rows[2]["description"], "shell");
    assert!(rows[3]["command"].as_str().unwrap().ends_with("::named_callback"));
    assert_eq!(rows[3]["description"], serde_json::Value::Null);
    let compact = app.command("schedule:list").await;
    compact.assert_successful();
    assert!(compact.output().contains("Schedule"));
    assert!(compact.output().contains("Next run (UTC)"));
    assert!(!compact.output().contains("Command"));
    assert!(!compact.output().contains("Repeat"));
    assert!(!compact.output().contains("Mutex"));
    assert!(!compact.output().contains('┌'));
    assert!(!compact.output().contains('\x1b'));
    assert!(compact.error_output().is_empty());
    app.command("schedule:list -v")
        .await
        .assert_successful()
        .assert_output_contains("app greet 'O'\\''Neil'")
        .assert_output_contains("printf '%s' 'two words'")
        .assert_output_contains("2026-10-05 08:01:00");
    let quiet = app.command("schedule:list -q").await;
    quiet.assert_successful();
    assert!(quiet.output().is_empty());
    assert!(quiet.error_output().is_empty());
    let impossible = configure()
        .with_schedule(|schedule, _| {
            schedule.call(|| async {}).name("impossible").cron("0 0 31 2 *");
        })
        .create();
    impossible.command("schedule:list --json").await.assert_exit_code(1);
}

#[tokio::test]
async fn listings_show_repeat_intervals_only_when_present() {
    let app = configure()
        .with_schedule(|schedule, _| {
            schedule.call(|| async {}).name("minute");
            schedule.call(|| async {}).name("heartbeat").every_ten_seconds();
        })
        .create();
    at(&app, "2026-10-05T08:00:03Z");
    let listing = app.command("schedule:list").await;
    listing
        .assert_successful()
        .assert_output_contains("Repeat")
        .assert_output_contains("10s");
    let minute = listing
        .output()
        .lines()
        .find(|line| line.starts_with("minute"))
        .unwrap();
    assert!(!minute.contains("10s"));
    assert!(minute.contains("2026-10-05 08:01:00"));
    let heartbeat = listing
        .output()
        .lines()
        .find(|line| line.starts_with("heartbeat"))
        .unwrap();
    assert!(heartbeat.contains("10s"));
    assert!(heartbeat.contains("2026-10-05 08:00:10"));
}

#[tokio::test(start_paused = true)]
async fn sub_minute_tasks_start_immediately_repeat_in_order_and_reset_each_invocation() {
    let started = tokio::time::Instant::now();
    let app = configure()
        .with_schedule(move |schedule, _| {
            for (name, seconds) in [("five", 5), ("ten", 10)] {
                let task = schedule.call(move |records: Inject<Records>| async move {
                    records.push(format!("{name}:{}", started.elapsed().as_secs()));
                });
                if seconds == 5 {
                    task.every_five_seconds();
                } else {
                    task.every_ten_seconds();
                }
                task.name(name).without_overlapping().mondays().blocking();
            }
            schedule.call(|records: Inject<Records>| async move {
                records.push("minute");
            });
        })
        .create();
    at(&app, "2026-10-05T12:00:43.250Z");
    app.command("schedule:run").await.assert_successful();
    assert_eq!(
        records(&app).await,
        ["five:0", "ten:0", "minute", "five:5", "five:10", "ten:10", "five:15"]
    );
    assert_eq!(started.elapsed().as_secs(), 16);

    app.resolve::<Records>().await.clear();
    at(&app, "2026-10-05T12:00:59.900Z");
    app.command("schedule:run").await.assert_successful();
    assert_eq!(records(&app).await, ["five:16", "ten:16", "minute"]);

    app.resolve::<Records>().await.clear();
    at(&app, "2026-10-06T12:00:00Z");
    let before = tokio::time::Instant::now();
    app.command("schedule:run").await.assert_successful();
    assert_eq!(records(&app).await, ["minute"]);
    assert_eq!(before.elapsed(), std::time::Duration::ZERO);
}

fn record_every_second(schedule: &mut Schedule, started: tokio::time::Instant) {
    schedule
        .call(move |records: Inject<Records>| async move {
            records.push(format!("fast:{}", started.elapsed().as_secs()));
        })
        .every_second();
}

#[tokio::test(start_paused = true)]
async fn slow_repeats_skip_missed_ticks_and_drain_hooks_without_admitting_after_the_deadline() {
    let started = tokio::time::Instant::now();
    let first = Arc::new(AtomicUsize::new(0));
    let app = configure()
        .with_schedule(move |schedule, _| {
            schedule
                .call(move |records: Inject<Records>| {
                    let first = Arc::clone(&first);
                    async move {
                        let elapsed = started.elapsed().as_secs();
                        records.push(format!("slow:{elapsed}"));
                        let seconds = if first.fetch_add(1, Ordering::SeqCst) == 0 {
                            5
                        } else if elapsed == 9 {
                            3
                        } else {
                            0
                        };
                        tokio::time::sleep(std::time::Duration::from_secs(seconds)).await;
                    }
                })
                .every_two_seconds()
                .blocking()
                .after(move |_: Event<TaskResult>, records: Inject<Records>| async move {
                    records.push(format!("after:{}", started.elapsed().as_secs()));
                });
            record_every_second(schedule, started);
        })
        .create();
    at(&app, "2026-10-05T12:00:50Z");
    app.command("schedule:run").await.assert_successful();
    assert_eq!(
        records(&app).await,
        [
            "slow:0", "after:5", "fast:5", "slow:5", "after:5", "fast:6", "slow:7", "after:7", "fast:7", "fast:8",
            "slow:9", "after:12",
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn repeat_filters_recheck_injected_services_and_continue_after_skips_and_errors() {
    let checks = Arc::new(AtomicUsize::new(0));
    let reject = Arc::clone(&checks);
    let app = configure()
        .with_config(|config, _| config.app.name = "Scheduler".to_owned())
        .with_schedule(move |schedule, _| {
            schedule
                .call(|records: Inject<Records>| async move {
                    records.push("ran");
                })
                .every_two_seconds()
                .when(move |records: Inject<Records>| {
                    let attempt = checks.fetch_add(1, Ordering::SeqCst);
                    async move {
                        assert_eq!(laravel::config().app.name, "Scheduler");
                        records.push(format!("check:{attempt}"));
                        match attempt {
                            0 => Ok(false),
                            1 => Err(laravel::abort_with(500, "filter failed")),
                            _ => Ok(true),
                        }
                    }
                })
                .skip(move |_: Inject<Records>| {
                    let attempt = reject.load(Ordering::SeqCst);
                    async move { attempt == 3 }
                })
                .on_success(|_: Event<TaskResult>, records: Inject<Records>| async move {
                    records.push("success");
                });
        })
        .create();
    at(&app, "2026-10-05T12:00:53Z");
    app.command("schedule:run").await.assert_exit_code(1);
    assert_eq!(
        records(&app).await,
        ["check:0", "check:1", "check:2", "check:3", "ran", "success"]
    );
}

#[tokio::test(start_paused = true)]
async fn task_failures_allow_later_repeats_but_no_attempt_starts_at_the_minute_boundary() {
    let calls = Arc::new(AtomicUsize::new(0));
    let app = configure()
        .with_schedule(move |schedule, _| {
            schedule
                .call(move |records: Inject<Records>| {
                    let attempt = calls.fetch_add(1, Ordering::SeqCst);
                    async move {
                        records.push(format!("attempt:{attempt}"));
                        if attempt == 0 {
                            Err(laravel::abort_with(500, "first attempt failed"))
                        } else {
                            Ok(())
                        }
                    }
                })
                .every_two_seconds()
                .on_failure(|_: Event<TaskResult>, records: Inject<Records>| async move {
                    records.push("failure");
                })
                .on_success(|_: Event<TaskResult>, records: Inject<Records>| async move {
                    records.push("success");
                });
        })
        .create();
    at(&app, "2026-10-05T12:00:56Z");
    app.command("schedule:run").await.assert_exit_code(1);
    assert_eq!(records(&app).await, ["attempt:0", "failure", "attempt:1", "success"]);
}

#[tokio::test(start_paused = true)]
async fn blocking_tasks_block_later_admission_through_hooks_without_waiting_for_prior_tasks() {
    let started = tokio::time::Instant::now();
    let app = configure()
        .with_services(|services| {
            services.instance(tokio::sync::Notify::new());
        })
        .with_schedule(move |schedule, _| {
            schedule
                .call(
                    move |gate: Inject<tokio::sync::Notify>, records: Inject<Records>| async move {
                        gate.notified().await;
                        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                        records.push(format!("prior:{}", started.elapsed().as_secs()));
                    },
                )
                .after(move |_: Event<TaskResult>, records: Inject<Records>| async move {
                    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                    records.push(format!("prior-hook:{}", started.elapsed().as_secs()));
                });
            schedule
                .call(move |records: Inject<Records>| async move {
                    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                    records.push(format!("blocking:{}", started.elapsed().as_secs()));
                })
                .blocking()
                .after(move |_: Event<TaskResult>, records: Inject<Records>| async move {
                    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                    records.push(format!("blocking-hook:{}", started.elapsed().as_secs()));
                });
            schedule.call(
                move |gate: Inject<tokio::sync::Notify>, records: Inject<Records>| async move {
                    records.push(format!("later:{}", started.elapsed().as_secs()));
                    gate.notify_one();
                },
            );
        })
        .create();
    tokio::time::timeout(std::time::Duration::from_secs(10), app.command("schedule:run"))
        .await
        .expect("blocking tasks must not wait for earlier concurrent tasks")
        .assert_successful();
    assert_eq!(
        records(&app).await,
        ["blocking:2", "blocking-hook:3", "later:3", "prior:6", "prior-hook:8"]
    );
}

#[tokio::test(start_paused = true)]
async fn concurrent_repeats_skip_occupied_ticks_through_hooks_and_drain_beyond_the_cutoff() {
    let started = tokio::time::Instant::now();
    let active = Arc::new(AtomicUsize::new(0));
    let executing = Arc::clone(&active);
    let finishing = Arc::clone(&active);
    let app = configure()
        .with_schedule(move |schedule, _| {
            schedule
                .call(move |records: Inject<Records>| {
                    let executing = Arc::clone(&executing);
                    async move {
                        assert_eq!(executing.fetch_add(1, Ordering::SeqCst), 0);
                        records.push(format!("slow:{}", started.elapsed().as_secs()));
                        tokio::time::sleep(std::time::Duration::from_millis(2250)).await;
                    }
                })
                .every_second()
                .after(move |_: Event<TaskResult>, records: Inject<Records>| {
                    let finishing = Arc::clone(&finishing);
                    async move {
                        tokio::time::sleep(std::time::Duration::from_millis(2250)).await;
                        records.push(format!("hook:{}", started.elapsed().as_secs()));
                        assert_eq!(finishing.fetch_sub(1, Ordering::SeqCst), 1);
                    }
                });
            record_every_second(schedule, started);
        })
        .create();
    at(&app, "2026-10-05T12:00:53Z");
    app.command("schedule:run").await.assert_successful();
    let records = records(&app).await;
    assert_eq!(
        records
            .iter()
            .filter(|record| !record.starts_with("fast:"))
            .cloned()
            .collect::<Vec<_>>(),
        ["slow:0", "hook:4", "slow:5", "hook:9"]
    );
    assert_eq!(
        records
            .iter()
            .filter(|record| record.starts_with("fast:"))
            .cloned()
            .collect::<Vec<_>>(),
        ["fast:0", "fast:1", "fast:2", "fast:3", "fast:4", "fast:5", "fast:6"]
    );
    assert_eq!(active.load(Ordering::SeqCst), 0);
    assert_eq!(started.elapsed().as_secs(), 9);
}

#[tokio::test(start_paused = true)]
async fn slow_blocking_repeats_admit_later_due_definitions_before_starting_again() {
    let started = tokio::time::Instant::now();
    let app = configure()
        .with_schedule(move |schedule, _| {
            schedule
                .call(move |records: Inject<Records>| async move {
                    records.push(format!("slow:{}", started.elapsed().as_secs()));
                    tokio::time::sleep(std::time::Duration::from_millis(2250)).await;
                })
                .every_second()
                .blocking();
            record_every_second(schedule, started);
        })
        .create();
    at(&app, "2026-10-05T12:00:53Z");
    app.command("schedule:run").await.assert_successful();
    assert_eq!(
        records(&app).await,
        ["slow:0", "fast:2", "slow:2", "fast:4", "slow:4", "fast:6", "slow:6"]
    );
}

#[tokio::test(start_paused = true)]
async fn interrupts_stop_admitting_repeats_and_drain_active_attempts_through_hooks() {
    use laravel::console::Signal;
    use std::time::Duration;

    let started = tokio::time::Instant::now();
    let app = configure()
        .with_schedule(move |schedule, _| {
            schedule
                .call(move |records: Inject<Records>| async move {
                    tokio::time::sleep(Duration::from_secs(3)).await;
                    records.push(format!("slow:{}", started.elapsed().as_secs()));
                })
                .every_second()
                .after(move |result: Event<TaskResult>, records: Inject<Records>| async move {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    let duration = result.duration.as_secs();
                    records.push(format!("hook:{}:{duration}", started.elapsed().as_secs()));
                });
            record_every_second(schedule, started);
        })
        .create();
    at(&app, "2026-10-05T12:00:10Z");
    app.command("schedule:run")
        .sends_signal(Signal::Interrupt)
        .await
        .assert_successful();
    assert_eq!(records(&app).await, ["fast:0", "slow:3", "hook:4:3"]);
    assert_eq!(started.elapsed(), Duration::from_secs(4));
}

#[tokio::test(start_paused = true)]
async fn interrupt_signals_stop_the_repeats_of_runs_in_progress_and_not_of_later_runs() {
    use std::time::Duration;

    let store = laravel::cache::MemoryStore::default();
    let started = tokio::time::Instant::now();
    let scheduler = coordinated(store.clone())
        .with_schedule(move |schedule, _| {
            schedule
                .call(move |records: Inject<Records>| async move {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    records.push(format!("first:{}", started.elapsed().as_secs()));
                })
                .blocking();
            schedule
                .call(move |records: Inject<Records>| async move {
                    records.push(format!("tick:{}", started.elapsed().as_secs()));
                })
                .every_second();
            schedule.call(move |records: Inject<Records>| async move {
                tokio::time::sleep(Duration::from_secs(3)).await;
                records.push(format!("slow:{}", started.elapsed().as_secs()));
            });
        })
        .create();
    let deploy = coordinated(store).create();

    at(&scheduler, "2026-10-05T12:00:10Z");
    let (run, interrupt) = tokio::join!(scheduler.command("schedule:run"), async {
        tokio::time::sleep(Duration::from_millis(1500)).await;
        deploy.command("schedule:interrupt").await
    });
    interrupt
        .assert_successful()
        .assert_error_output_contains("Interrupt signal sent.");
    run.assert_successful();
    assert_eq!(records(&scheduler).await, ["first:2", "tick:2", "slow:5"]);
    assert_eq!(started.elapsed(), Duration::from_secs(5));

    scheduler.resolve::<Records>().await.clear();
    at(&scheduler, "2026-10-05T12:00:56Z");
    scheduler.command("schedule:run").await.assert_successful();
    assert_eq!(records(&scheduler).await, ["first:7", "tick:7", "tick:8", "slow:10"]);
}

#[tokio::test]
async fn task_failures_remove_terminal_escapes_from_the_error() {
    let app = configure()
        .with_schedule(|schedule, _| {
            schedule
                .call(|| async {
                    Err(laravel::Error::from(std::io::Error::other(
                        "payload \x1b]0;pwned\x07 rejected",
                    )))
                })
                .name("reject");
        })
        .create();
    let result = app.command("schedule:run").await;
    result.assert_exit_code(1);
    let output = result.error_output();
    let (task, after) = output.split_once(" failed  ").expect(output);
    let (_duration, error) = after.split_once('\n').expect(output);
    assert_eq!(task, "reject");
    assert_eq!(error, "payload  rejected\n");
}

#[tokio::test]
async fn concurrent_failures_preserve_all_console_diagnostics_and_quiet_suppresses_progress() {
    let app = configure()
        .with_schedule(|schedule, _| {
            for index in 0..80 {
                schedule
                    .call(move || async move { Err(laravel::abort_with(500, format!("failure-{index}"))) })
                    .name(format!("task-{index}"));
            }
        })
        .create();
    let result = tokio::time::timeout(std::time::Duration::from_secs(5), app.command("schedule:run --quiet"))
        .await
        .expect("console messages must drain while concurrent tasks run");
    result.assert_exit_code(1);
    assert!(!result.error_output().contains("Running `"));
    for index in 0..80 {
        result.assert_error_output_contains(&format!("task-{index} failed  "));
        result.assert_error_output_contains(&format!("\nfailure-{index}"));
    }
}

#[rstest::rstest]
#[case::seconds("* * * * * *")]
#[case::bad_minute("60 * * * *")]
#[case::bad_day("0 0 * * 8")]
#[case::zero_step("*/0 * * * *")]
#[case::timezone("0 0 * * * America/Chicago")]
fn invalid_cron_definitions_fail_startup_with_the_task_name(#[case] expression: &'static str) {
    let error = configure()
        .with_schedule(move |schedule, _| {
            schedule.call(|| async {}).name("invalid").cron(expression);
        })
        .try_create()
        .unwrap_err();
    assert!(matches!(error, StartupError::Schedule(_)));
    assert!(error.to_string().contains("invalid"));
}

#[test]
fn invalid_times_and_process_options_fail_at_startup() {
    let schedules: [fn(&mut laravel::schedule::Schedule); 9] = [
        |schedule| {
            schedule.call(|| async {}).daily_at("25:00");
        },
        |schedule| {
            schedule.call(|| async {}).between("00:00", "12:60");
        },
        |schedule| {
            schedule.call(|| async {}).send_output_to("out.txt");
        },
        |schedule| {
            schedule.command("missing");
        },
        |schedule| {
            schedule.command("schedule:run");
        },
        |schedule| {
            schedule.call(|| async {}).without_overlapping();
        },
        |schedule| {
            schedule
                .call(|| async {})
                .name("zero")
                .without_overlapping_for(std::time::Duration::ZERO);
        },
        |schedule| {
            schedule.command("schedule:clear-cache");
        },
        |schedule| {
            schedule.command("schedule:interrupt");
        },
    ];
    for schedule in schedules {
        assert!(
            configure()
                .with_schedule(move |tasks, _| {
                    schedule(tasks);
                })
                .try_create()
                .is_err()
        );
    }
    let error = configure()
        .with_schedule(|schedule, _| {
            schedule.command("greet 'Taylor");
        })
        .try_create()
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "the application's schedule is invalid: scheduled task `greet 'Taylor`: the command line has an unmatched quote or escape"
    );
}

#[test]
fn command_lines_name_a_registered_command() {
    for (command, error) in [
        (
            "issues:close-stale --days=90",
            "scheduled task `issues:close-stale --days=90`: application command `issues:close-stale` isn't registered",
        ),
        ("   ", "scheduled task ``: the command line is empty"),
    ] {
        let error_message = configure()
            .with_schedule(move |schedule, _| {
                schedule.command(command).daily();
            })
            .try_create()
            .unwrap_err()
            .to_string();
        assert_eq!(error_message, format!("the application's schedule is invalid: {error}"));
    }
}

#[tokio::test]
async fn command_lines_split_into_the_command_and_its_arguments() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().to_owned();
    let app = configure()
        .with_config(move |config, _| {
            config.app.base_path = path;
        })
        .with_commands(|commands, _| {
            commands.add::<Greet>();
        })
        .with_schedule(|schedule, _| {
            schedule
                .command("greet 'Taylor Otwell' --no-interaction")
                .blocking()
                .send_output_to("greetings.txt");
            schedule
                .command("greet --")
                .args(["-Jess"])
                .append_output_to("greetings.txt");
        })
        .create();

    app.command("schedule:run").await.assert_successful();
    assert_eq!(
        std::fs::read_to_string(directory.path().join("greetings.txt")).unwrap(),
        "Hello, Taylor Otwell!\nHello, -Jess!\n"
    );

    let listing = app.command("schedule:list --json").await;
    listing.assert_successful();
    let tasks: serde_json::Value = serde_json::from_str(listing.output()).unwrap();
    assert_eq!(tasks[0]["command"], "app greet 'Taylor Otwell' '--no-interaction'");
    assert_eq!(tasks[1]["command"], "app greet '--' '-Jess'");
    app.command("schedule:list")
        .await
        .assert_output_contains("greet 'Taylor Otwell' --no-interaction");
}

#[derive(laravel::queue::Queueable)]
struct ScheduledDigest {
    edition: String,
}

#[laravel::queue::job]
impl ScheduledDigest {
    async fn handle(self, records: Inject<Records>) {
        records.push(format!("digest:{}", self.edition));
    }
}

#[tokio::test]
async fn scheduled_jobs_dispatch_with_queue_and_connection_overrides() {
    let app = configure()
        .with_config(|config, _| {
            config
                .queue
                .add_connection("secondary", laravel::config::queue::ConnectionConfig::Sync);
        })
        .with_schedule(|schedule, _| {
            schedule
                .job(ScheduledDigest {
                    edition: "morning".to_owned(),
                })
                .on_connection("secondary")
                .on_queue("emails")
                .weekly_on(Weekday::Monday, "08:00")
                .on_one_runner();
        })
        .create();

    at(&app, "2026-10-05T08:00:00Z");

    let queue = app.scope(async || laravel::queue::fake()).await;
    app.command("schedule:run").await.assert_successful();

    queue.assert_pushed_where::<ScheduledDigest>(|job| {
        job.edition == "morning" && job.connection() == "secondary" && job.queue() == "emails"
    });
    // Running again dispatches a fresh copy without needing `Clone` on the job...
    at(&app, "2026-10-12T08:00:00Z");
    app.command("schedule:run").await.assert_successful();
    queue.assert_pushed_times::<ScheduledDigest>(2);
}

#[test]
fn misplaced_job_options_stop_startup() {
    let bad_queue = configure()
        .with_schedule(|schedule, _| {
            schedule.call(|| async {}).on_queue("emails").daily();
        })
        .try_create()
        .unwrap_err()
        .to_string();
    assert!(bad_queue.contains("only supported for scheduled jobs"), "{bad_queue}");
}

#[test]
fn running_a_large_scheduled_task_keeps_the_scheduler_off_the_stack() {
    // A test thread's stack is 2 MiB, unless `RUST_MIN_STACK` raises it...
    std::thread::Builder::new()
        .stack_size(2 * 1024 * 1024)
        .spawn(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async {
                    let app = configure()
                        .with_schedule(|schedule, _| {
                            schedule
                                .call(|| async {
                                    let rows = std::hint::black_box([0_u8; 256 * 1024]);
                                    tokio::task::yield_now().await;
                                    assert_eq!(rows.len(), 256 * 1024);
                                })
                                .every_minute()
                                .name("large");
                        })
                        .create();

                    app.command("schedule:run").await.assert_successful();
                });
        })
        .unwrap()
        .join()
        .expect("running a scheduled task shouldn't overflow the stack");
}
