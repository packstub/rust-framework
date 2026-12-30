use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use laravel::Application;
use laravel::config::Env;
use laravel::container::{Inject, Registrar};
use laravel::context::{self, Context};
use laravel::foundation::{ServiceProvider, StartupError};
use laravel::http::Json;
use laravel::task;
use laravel::testing::MakesHttpRequests;
use laravel::time::ToSpan;
use serde_json::json;
use tokio::sync::Notify;

fn app() -> laravel::foundation::ApplicationBuilder {
    Application::configure().replace_env(Env::default())
}

async fn memo() -> Arc<u64> {
    laravel::once(|| async { Arc::new(19u64) }).await
}

#[tokio::test]
async fn spawned_work_shares_request_context_services_and_memos() {
    let app = app()
        .with_services(|services| {
            services.instance(37u64);
        })
        .with_routing(|routing, _| {
            routing.routes(|routes| {
                routes.get("/tasks", || async {
                    context::add("tenant", "acme");
                    let original = memo().await;
                    let handle = task::spawn(async move {
                        assert!(Context::current().unwrap().is_request());
                        assert_eq!(context::get::<String>("tenant").as_deref(), Some("acme"));
                        assert_eq!(*laravel::resolve::<u64>().await.unwrap(), 37);
                        context::add("child", 23u64);
                        memo().await
                    });
                    let memo = handle.await.unwrap();
                    assert!(Arc::ptr_eq(&memo, &original));
                    let blocking = task::spawn_blocking(|| {
                        assert!(Context::current().unwrap().is_request());
                        assert_eq!(context::get::<u64>("child"), Some(23));
                        context::add("blocking", 29u64);
                        *tokio::runtime::Handle::current()
                            .block_on(laravel::resolve::<u64>())
                            .unwrap()
                    })
                    .await
                    .unwrap();
                    Json(json!({"blocking": blocking, "value": context::get::<u64>("blocking")}))
                });
            });
        })
        .create();
    app.get("/tasks")
        .await
        .assert_json(json!({"blocking": 37, "value": 29}));
}

#[tokio::test]
async fn handles_return_operation_errors_and_panics_without_automatic_reporting() {
    let reports = Arc::new(Mutex::new(Vec::new()));
    let app = app()
        .with_errors({
            let reports = Arc::clone(&reports);
            move |errors, _| {
                errors.report_all(move |error| reports.lock().unwrap().push(error.to_string()));
            }
        })
        .create();
    app.scope(async || {
        let result = task::spawn(async { Err::<(), _>("operation failed") }).await.unwrap();
        assert_eq!(result, Err("operation failed"));
        assert!(
            task::spawn(async { panic!("async panic") })
                .await
                .unwrap_err()
                .is_panic()
        );
        assert!(
            task::spawn_blocking(|| panic!("blocking panic"))
                .await
                .unwrap_err()
                .is_panic()
        );
    })
    .await;
    assert!(reports.lock().unwrap().is_empty());
}

#[tokio::test]
async fn background_outlives_the_handler_and_reports_failures_with_context() {
    for panic in [false, true] {
        let release = Arc::new(Notify::new());
        let reported = Arc::new(Notify::new());
        let reports = Arc::new(Mutex::new(Vec::new()));
        let app = app()
            .with_errors({
                let reported = Arc::clone(&reported);
                let reports = Arc::clone(&reports);
                move |errors, _| {
                    errors.report_all(move |error| {
                        assert_eq!(context::get::<u64>("order"), Some(43));
                        reports.lock().unwrap().push(error.to_string());
                        reported.notify_one();
                    });
                }
            })
            .with_routing({
                let release = Arc::clone(&release);
                move |routing, _| {
                    routing.routes(move |routes| {
                        routes.get("/background", move || {
                            let release = Arc::clone(&release);
                            async move {
                                context::add("order", 43u64);
                                task::background(async move {
                                    release.notified().await;
                                    assert!(Context::current().unwrap().is_request());
                                    assert!(!panic, "background panic");
                                    Err(laravel::abort_with(500, "background error"))
                                })?;
                                Ok::<_, laravel::Error>("scheduled")
                            }
                        });
                    });
                }
            })
            .create();
        tokio::time::timeout(Duration::from_secs(5), app.get("/background"))
            .await
            .unwrap()
            .assert_see("scheduled");
        assert!(reports.lock().unwrap().is_empty());
        release.notify_one();
        tokio::time::timeout(Duration::from_secs(5), reported.notified())
            .await
            .unwrap();
        let reports = reports.lock().unwrap();
        assert_eq!(reports.len(), 1);
        assert!(reports[0].contains(if panic { "background panic" } else { "background error" }));
    }
}

#[tokio::test]
async fn background_without_a_runtime_returns_an_error() {
    use futures_util::FutureExt;

    let app = app().create();
    app.scope(async || {
        let context = Context::current().unwrap();
        std::thread::spawn(move || {
            let error = context
                .scope(async { task::background(async { Ok(()) }) })
                .now_or_never()
                .unwrap()
                .unwrap_err();
            assert!(error.to_string().contains("Tokio runtime"));
        })
        .join()
        .unwrap();
    })
    .await;
}

#[test]
fn task_helpers_name_missing_context() {
    for (helper, call) in [
        (
            "laravel::task::spawn()",
            (|| {
                drop(task::spawn(async {}));
            }) as fn(),
        ),
        (
            "laravel::task::spawn_blocking()",
            (|| {
                drop(task::spawn_blocking(|| ()));
            }) as fn(),
        ),
        (
            "laravel::task::background()",
            (|| {
                task::background(async { Ok(()) }).unwrap();
            }) as fn(),
        ),
    ] {
        let panic = std::panic::catch_unwind(call).unwrap_err();
        let message = panic.downcast_ref::<String>().unwrap();
        assert!(message.contains(helper));
    }
}

struct Counter(AtomicUsize);

struct CountsTicks;

impl ServiceProvider for CountsTicks {
    fn register(&self, app: &mut Registrar) {
        app.instance(Counter(AtomicUsize::new(0)));
        app.ticks().every(1.minute(), count).name("count");
    }
}

async fn count(counter: Inject<Counter>) {
    assert!(Context::current().is_some());
    counter.0.fetch_add(1, Ordering::SeqCst);
}

#[tokio::test]
async fn tests_run_a_named_tick_with_its_services_and_get_its_errors_and_panics() {
    let app = app()
        .with_providers(|providers| {
            providers.add(CountsTicks);
        })
        .with_ticks(|ticks, _| {
            ticks
                .every(1.minute(), || async {
                    Err::<(), _>(laravel::abort_with(500, "tick error"))
                })
                .name("fail");
            ticks
                .every(1.minute(), || async { panic!("tick panic") as () })
                .name("panic");
        })
        .create();

    app.tick("count").await.unwrap();
    app.tick("count").await.unwrap();
    assert_eq!(app.resolve::<Counter>().await.0.load(Ordering::SeqCst), 2);
    assert!(app.tick("fail").await.unwrap_err().to_string().contains("tick error"));
    assert!(app.tick("panic").await.unwrap_err().to_string().contains("tick panic"));
}

#[tokio::test]
#[should_panic(expected = "no tick is named `missing`")]
async fn running_an_unknown_tick_names_it() {
    let _ = app().create().tick("missing").await;
}

fn startup_error(configure: impl FnOnce(&mut laravel::task::Ticks) + 'static) -> String {
    let error = app()
        .with_ticks(move |ticks, _| configure(ticks))
        .try_create()
        .unwrap_err();
    assert!(matches!(error, StartupError::Ticks(_)));
    error.to_string()
}

#[test]
fn invalid_ticks_stop_the_application_from_starting() {
    let error = startup_error(|ticks| {
        ticks.every(0.seconds(), || async {});
    });
    assert!(error.contains("interval must be longer than zero"), "{error}");

    let error = startup_error(|ticks| {
        ticks.every(90.seconds(), || async {}).jitter(90.seconds());
    });
    assert!(
        error.contains("jitter of 1m 30s must be shorter than its interval of 1m 30s"),
        "{error}"
    );

    let error = startup_error(|ticks| {
        ticks.every(10.seconds(), || async {}).name("");
    });
    assert!(error.contains("name must not be empty"), "{error}");

    let error = startup_error(|ticks| {
        ticks.every(10.seconds(), || async {}).name("flush");
        ticks.every(20.seconds(), || async {}).name("flush");
    });
    assert!(error.contains("two ticks are named `flush`"), "{error}");

    struct Mailer;
    let error = startup_error(|ticks| {
        ticks
            .every(1.minute(), |_: Inject<Mailer>| async {})
            .name("send-digests");
    });
    assert!(
        error.contains("Mailer` service, which the tick `send-digests` needs"),
        "{error}"
    );
}

#[tokio::test(start_paused = true)]
async fn timeout_returns_the_output_in_time_and_a_504_after_the_limit() {
    let finished = task::timeout(2.seconds(), async {
        task::sleep(1.second()).await;
        "rates"
    })
    .await
    .unwrap();
    assert_eq!(finished, "rates");

    let error = task::timeout(2.seconds(), task::sleep(3.seconds())).await.unwrap_err();
    assert_eq!(error.status(), 504);
    assert_eq!(error.downcast_ref::<task::TimedOut>().unwrap().limit(), 2.seconds());
    assert_eq!(error.to_string(), "the operation didn't finish within 2s");

    let started = tokio::time::Instant::now();
    let limited = task::timeout(2.seconds(), std::future::pending::<()>());
    task::sleep(1.second()).await;
    assert_eq!(limited.await.unwrap_err().status(), 504);
    assert_eq!(started.elapsed(), Duration::from_secs(2));
}

#[tokio::test]
async fn faked_sleeps_return_at_once_and_record_their_durations() {
    let other = app().create();
    let app = app().create();
    let started = Instant::now();

    app.scope(async || {
        let sleeps = task::fake_sleep();

        task::sleep(1.hour()).await;
        app.scope(async || task::sleep(500.milliseconds()).await).await;
        assert_eq!(sleeps.slept(), [1.hour(), 500.milliseconds()]);

        let work = task::spawn(async {});
        while !work.is_finished() {
            task::sleep(1.minute()).await;
        }

        let recorded = sleeps.slept();
        other.scope(async || task::sleep(20.milliseconds()).await).await;
        assert_eq!(sleeps.slept(), recorded);

        drop(sleeps);
        task::sleep(20.milliseconds()).await;
    })
    .await;

    let elapsed = started.elapsed();
    assert!(elapsed >= Duration::from_millis(40), "{elapsed:?}");
    assert!(elapsed < Duration::from_secs(60), "{elapsed:?}");
}

#[tokio::test]
async fn faked_sleeps_move_the_clock_only_when_asked() {
    let app = app().create();
    app.freeze_time();

    app.scope(async || {
        let started = laravel::now();

        let sleeps = task::fake_sleep();
        task::sleep(1.hour()).await;
        assert_eq!(laravel::now(), started);

        let _sleeps = sleeps.and_travel();
        task::sleep(1.hour()).await;
        task::sleep(5.minutes()).await;
        assert_eq!(laravel::now(), started.checked_add(65.minutes()).unwrap());
    })
    .await;
}

#[tokio::test]
async fn map_limits_concurrency_preserves_order_and_avoids_head_of_line_blocking() {
    let running = AtomicUsize::new(0);
    let peak = AtomicUsize::new(0);
    let gate = Notify::new();
    let done = AtomicUsize::new(0);

    let results = task::map(1..=7_usize, 3, async |page| -> Result<String, &'static str> {
        let now = running.fetch_add(1, Ordering::SeqCst) + 1;
        peak.fetch_max(now, Ordering::SeqCst);

        // Page 1 blocks until pages 2..=7 have all finished through the remaining 2 slots...
        // proving there is no head-of-line blocking and results still return in input order...
        if page == 1 {
            gate.notified().await;
        } else {
            tokio::task::yield_now().await;
            if done.fetch_add(1, Ordering::SeqCst) + 1 == 6 {
                gate.notify_one();
            }
        }

        running.fetch_sub(1, Ordering::SeqCst);
        Ok(format!("page {page}"))
    })
    .await
    .unwrap();

    assert_eq!(
        results,
        vec!["page 1", "page 2", "page 3", "page 4", "page 5", "page 6", "page 7"]
    );
    assert_eq!(peak.load(Ordering::SeqCst), 3);
    assert_eq!(running.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn map_cancels_in_flight_work_and_stops_starting_items_on_error() {
    struct Cancelled<'a>(&'a AtomicUsize);
    impl Drop for Cancelled<'_> {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    let started_later = AtomicUsize::new(0);
    let dropped = AtomicUsize::new(0);

    let error = task::map(1..=6_usize, 2, async |page| -> Result<usize, &'static str> {
        if page > 2 {
            started_later.fetch_add(1, Ordering::SeqCst);
        }
        if page == 2 {
            return Err("rate limited");
        }
        let _guard = Cancelled(&dropped);
        std::future::pending::<()>().await;
        Ok(page)
    })
    .await
    .unwrap_err();

    assert_eq!(error, "rate limited");
    assert_eq!(started_later.load(Ordering::SeqCst), 0);
    assert_eq!(dropped.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn map_handles_empty_input_and_works_in_handlers_with_borrowed_locals_and_context() {
    let empty: Vec<usize> = task::map(Vec::<usize>::new(), 3, async |n| -> Result<usize, ()> {
        unreachable!("called with {n}")
    })
    .await
    .unwrap();
    assert!(empty.is_empty());

    let app = app()
        .with_routing(|routing, _| {
            routing.routes(|routes| {
                routes.get("/map", || async {
                    context::add("tenant", "acme");
                    let prefix = String::from("org:");
                    let orgs = ["laravel", "rust-lang", "tokio-rs"];

                    let labeled = task::map(orgs, 2, async |org| -> laravel::Result<String> {
                        let tenant = context::get::<String>("tenant").unwrap();
                        Ok(format!("{tenant}:{prefix}{org}"))
                    })
                    .await?;

                    Ok::<_, laravel::Error>(Json(json!({ "orgs": labeled })))
                });
            });
        })
        .create();

    app.get("/map")
        .await
        .assert_json(json!({ "orgs": ["acme:org:laravel", "acme:org:rust-lang", "acme:org:tokio-rs"] }));
}

#[test]
#[should_panic(expected = "at least 1")]
fn map_panics_when_limit_is_zero() {
    drop(task::map(std::iter::empty::<usize>(), 0, async |n| Ok::<_, ()>(n)));
}
