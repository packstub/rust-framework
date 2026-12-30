use std::sync::{Arc, Mutex};
use std::time::Duration;

use laravel::Application;
use laravel::config::Env;
use laravel::console::command;
use laravel::context::{self, Context};
use laravel::event::Event;
use laravel::http::{Middleware, Next, Request, Response, Streamed};
use laravel::routing::Router;
use laravel::schedule::events::ScheduledTaskFinished;
use laravel::testing::{MakesConsoleRequests, MakesHttpRequests};
use tokio::sync::Notify;

type Reported = Arc<Mutex<Vec<(String, String, Option<u64>)>>>;

#[command("import:users")]
async fn import_users() -> u8 {
    context::on_finish(|| async { Err(std::io::Error::other("flush failed").into()) });
    context::add("user_id", 31);
    3
}

struct Authenticate;

impl Middleware for Authenticate {
    async fn handle(&self, request: Request, next: Next) -> laravel::Result<Response> {
        if let Some(user) = request.header("x-user") {
            laravel::context::add("user_id", user.parse::<u64>().unwrap());
        }

        Ok(next.run(request).await)
    }
}

fn app(reported: &Reported) -> Application {
    let reported = Arc::clone(reported);

    Application::configure()
        .replace_env(Env::default())
        .with_commands(|commands, _| {
            commands.add::<import_users>();
        })
        .with_routing(|routing, _| {
            routing.api(|route: &mut Router| {
                route.get("/flush", || async {
                    laravel::task::spawn(async {
                        context::on_finish(|| async {
                            tokio::task::yield_now().await;
                            Err(std::io::Error::other("first").into())
                        });
                    })
                    .await
                    .unwrap();
                    context::on_finish(|| async { Err(std::io::Error::other("second").into()) });
                    context::add("user_id", 42);
                    "saved"
                });
                route.get("/me", || async {
                    format!("{:?}", laravel::context::get::<u64>("user_id"))
                });
                route.get("/broken", || async {
                    std::fs::read("/no/such/file")?;
                    Ok::<_, laravel::Error>("read")
                });
                route.get("/degraded", || async {
                    laravel::report(std::io::Error::other("the cache is down"));
                    "served without the cache"
                });
                route.get("/spawned", || async {
                    let context = Context::current().unwrap();
                    let user = tokio::spawn(context.scope(async { laravel::context::get::<u64>("user_id") }));
                    format!("{:?}", user.await.unwrap())
                });
            });
        })
        .with_middleware(|middleware, _| {
            middleware.append(Authenticate);
        })
        .with_errors(move |errors, _| {
            errors.report_all(move |error| {
                let location = error.location().map(ToString::to_string).unwrap_or_default();
                let user = laravel::context::get::<u64>("user_id");
                reported.lock().unwrap().push((error.to_string(), location, user));
            });
        })
        .create()
}

#[tokio::test]
async fn on_finish_callbacks_wait_for_the_request_and_report_failures_in_order() {
    // A trailing slash takes the kernel's slow path even when access logging is off.
    for path in ["/api/flush", "/api/flush/"] {
        let reported = Reported::default();
        app(&reported).get(path).await.assert_ok().assert_see("saved");
        let reported = reported.lock().unwrap();
        let failures: Vec<_> = reported
            .iter()
            .map(|(message, _, user)| (message.as_str(), *user))
            .collect();
        assert_eq!(failures, [("first", Some(42)), ("second", Some(42))]);
    }
}

#[tokio::test]
async fn on_finish_callbacks_run_on_command_failure_and_preserve_the_exit_code() {
    let reported = Reported::default();
    app(&reported).command("import:users").await.assert_exit_code(3);
    let reported = reported.lock().unwrap();
    let (message, _, user) = &reported[0];
    assert_eq!((message.as_str(), *user), ("flush failed", Some(31)));
}

#[tokio::test]
async fn on_finish_for_deduplicates_by_key_and_catches_panics_without_skipping_later_callbacks() {
    for path in ["/api/keyed", "/api/keyed/"] {
        let log = Arc::new(Mutex::new(Vec::new()));
        let reported = Arc::new(Mutex::new(Vec::new()));

        let app = Application::configure()
            .replace_env(Env::default())
            .with_routing({
                let log = Arc::clone(&log);
                move |routing, _| {
                    routing.api(move |route: &mut Router| {
                        let log = Arc::clone(&log);
                        route.get("/keyed", move || {
                            let log = Arc::clone(&log);
                            async move {
                                let first = Arc::clone(&log);
                                context::on_finish_for("bulk-ops", move || async move {
                                    first.lock().unwrap().push("stale");
                                    Ok(())
                                });
                                context::on_finish(|| async {
                                    panic!("callback panic");
                                });
                                let latest = Arc::clone(&log);
                                context::on_finish_for("bulk-ops", move || async move {
                                    latest.lock().unwrap().push("latest");
                                    Ok(())
                                });
                                let after = Arc::clone(&log);
                                context::on_finish(move || async move {
                                    after.lock().unwrap().push("after");
                                    Ok(())
                                });
                                "ok"
                            }
                        });
                    });
                }
            })
            .with_errors({
                let reported = Arc::clone(&reported);
                move |errors, _| {
                    errors.report_all(move |error| reported.lock().unwrap().push(error.to_string()));
                }
            })
            .create();

        app.get(path).await.assert_ok().assert_see("ok");
        assert_eq!(*log.lock().unwrap(), ["latest", "after"]);
        let reported = reported.lock().unwrap();
        assert_eq!(reported.len(), 1);
        assert!(reported[0].contains("callback panic"), "reported: {:?}", *reported);
    }
}

#[tokio::test]
async fn on_finish_in_background_tasks_and_streamed_producers_runs_independently_of_the_request() {
    let release = Arc::new(Notify::new());
    let bg_done = Arc::new(Notify::new());
    let stream_done = Arc::new(Notify::new());
    let log = Arc::new(Mutex::new(Vec::new()));

    let app = Application::configure()
        .replace_env(Env::default())
        .with_routing({
            let release = Arc::clone(&release);
            let bg_done = Arc::clone(&bg_done);
            let stream_done = Arc::clone(&stream_done);
            let log = Arc::clone(&log);
            move |routing, _| {
                routing.api(move |route: &mut Router| {
                    let release = Arc::clone(&release);
                    let bg_done = Arc::clone(&bg_done);
                    let bg_log = Arc::clone(&log);
                    route.get("/bg", move || {
                        let release = Arc::clone(&release);
                        let bg_done = Arc::clone(&bg_done);
                        let bg_log = Arc::clone(&bg_log);
                        async move {
                            context::add("user_id", 99u64);
                            laravel::task::background(async move {
                                release.notified().await;
                                let log = Arc::clone(&bg_log);
                                let done = Arc::clone(&bg_done);
                                context::on_finish(move || async move {
                                    log.lock()
                                        .unwrap()
                                        .push(format!("bg:{:?}", context::get::<u64>("user_id")));
                                    done.notify_one();
                                    Ok(())
                                });
                                Ok(())
                            })?;
                            Ok::<_, laravel::Error>("queued")
                        }
                    });

                    let stream_done = Arc::clone(&stream_done);
                    let stream_log = Arc::clone(&log);
                    route.get("/stream", move || {
                        let stream_done = Arc::clone(&stream_done);
                        let stream_log = Arc::clone(&stream_log);
                        async move {
                            context::add("user_id", 77u64);
                            Streamed::channel(move |sender| async move {
                                context::on_finish(move || async move {
                                    stream_log
                                        .lock()
                                        .unwrap()
                                        .push(format!("stream:{:?}", context::get::<u64>("user_id")));
                                    stream_done.notify_one();
                                    Ok(())
                                });
                                sender.send("chunk").await?;
                                Ok(())
                            })
                        }
                    });
                });
            }
        })
        .create();

    app.get("/api/bg").await.assert_ok().assert_see("queued");
    assert!(log.lock().unwrap().is_empty(), "background finish hasn't run yet");
    release.notify_one();
    tokio::time::timeout(Duration::from_secs(5), bg_done.notified())
        .await
        .unwrap();

    app.get("/api/stream").await.assert_ok().assert_see("chunk");
    tokio::time::timeout(Duration::from_secs(5), stream_done.notified())
        .await
        .unwrap();

    assert_eq!(*log.lock().unwrap(), ["bg:Some(99)", "stream:Some(77)"]);
}

#[tokio::test]
async fn on_finish_in_scheduled_task_runs_before_finished_event_and_keeps_overlap_lock() {
    let order = Arc::new(Mutex::new(Vec::new()));
    let app = Application::configure()
        .replace_env(Env::default())
        .with_events({
            let order = Arc::clone(&order);
            move |events, _| {
                let order = Arc::clone(&order);
                events.listen(move |_: Event<ScheduledTaskFinished>| {
                    let order = Arc::clone(&order);
                    async move {
                        order.lock().unwrap().push("event");
                    }
                });
            }
        })
        .with_schedule({
            let order = Arc::clone(&order);
            move |schedule, _| {
                let order = Arc::clone(&order);
                schedule
                    .call(move || {
                        let order = Arc::clone(&order);
                        async move {
                            order.lock().unwrap().push("task");
                            let flush = Arc::clone(&order);
                            context::on_finish(move || async move {
                                flush.lock().unwrap().push("finish");
                                Ok(())
                            });
                            Ok(())
                        }
                    })
                    .name("flush-task")
                    .every_minute()
                    .without_overlapping();
            }
        })
        .create();

    app.command("schedule:run").await.assert_successful();
    assert_eq!(*order.lock().unwrap(), ["task", "finish", "event"]);
}

#[tokio::test]
async fn on_finish_fails_during_boot_and_in_singleton_factories() {
    let boot_app = Application::configure()
        .replace_env(Env::default())
        .booted(|_| async {
            context::on_finish(|| async { Ok(()) });
            Ok(())
        })
        .create();
    let boot_error = boot_app.boot().await.unwrap_err().to_string();
    assert!(
        boot_error.contains("while booting the application or building a service outside"),
        "unexpected boot error: {boot_error}"
    );

    struct Singleton;
    let singleton_app = Application::configure()
        .replace_env(Env::default())
        .with_services(|services| {
            services.singleton(|_| async {
                context::on_finish_for("k", || async { Ok(()) });
                Ok(Singleton)
            });
        })
        .create();
    let resolve_error = singleton_app
        .scope(async || laravel::resolve::<Singleton>().await)
        .await
        .err()
        .expect("singleton factory should fail")
        .to_string();
    assert!(
        resolve_error.contains("while booting the application or building a service outside"),
        "unexpected singleton error: {resolve_error}"
    );
}

#[tokio::test]
async fn cancelling_an_http_request_closes_its_finish_queue_on_fast_and_slow_paths() {
    for path in ["/api/cancel", "/api/cancel/"] {
        let release = Arc::new(Notify::new());
        let handle_slot: Arc<Mutex<Option<tokio::task::JoinHandle<()>>>> = Arc::default();

        let app = Application::configure()
            .replace_env(Env::default())
            .with_routing({
                let release = Arc::clone(&release);
                let handle_slot = Arc::clone(&handle_slot);
                move |routing, _| {
                    routing.api(move |route: &mut Router| {
                        let release = Arc::clone(&release);
                        let handle_slot = Arc::clone(&handle_slot);
                        route.get("/cancel", move || {
                            let release = Arc::clone(&release);
                            let handle_slot = Arc::clone(&handle_slot);
                            async move {
                                context::on_finish(|| async { Ok(()) });
                                let handle = laravel::task::spawn(async move {
                                    release.notified().await;
                                    context::on_finish(|| async { Ok(()) });
                                });
                                *handle_slot.lock().unwrap() = Some(handle);
                                std::future::pending::<&'static str>().await
                            }
                        });
                    });
                }
            })
            .create();

        let _ = tokio::time::timeout(Duration::from_millis(20), app.get(path)).await;
        release.notify_one();
        let handle = handle_slot.lock().unwrap().take().unwrap();
        let err = handle.await.unwrap_err();
        assert!(
            err.is_panic(),
            "late registration after cancelling {path} should panic, not silently drop"
        );
    }
}

#[tokio::test]
async fn on_finish_panics_when_an_unjoined_spawned_task_registers_after_request_finishes() {
    let release = Arc::new(Notify::new());
    let handle_slot: Arc<Mutex<Option<tokio::task::JoinHandle<()>>>> = Arc::default();

    let app = Application::configure()
        .replace_env(Env::default())
        .with_routing({
            let release = Arc::clone(&release);
            let handle_slot = Arc::clone(&handle_slot);
            move |routing, _| {
                routing.api(move |route: &mut Router| {
                    let release = Arc::clone(&release);
                    let handle_slot = Arc::clone(&handle_slot);
                    route.get("/detached", move || {
                        let release = Arc::clone(&release);
                        let handle_slot = Arc::clone(&handle_slot);
                        async move {
                            let handle = laravel::task::spawn(async move {
                                release.notified().await;
                                context::on_finish(|| async { Ok(()) });
                            });
                            *handle_slot.lock().unwrap() = Some(handle);
                            "done"
                        }
                    });
                });
            }
        })
        .create();

    app.get("/api/detached").await.assert_ok().assert_see("done");
    release.notify_one();
    let handle = handle_slot.lock().unwrap().take().unwrap();
    let err = handle.await.unwrap_err();
    assert!(err.is_panic(), "late registration should panic, not silently drop");
}

#[tokio::test]
async fn values_added_by_middleware_reach_the_handler() {
    let app = app(&Reported::default());

    app.get("/api/me").header("x-user", "42").await.assert_see("Some(42)");
    app.get("/api/me").await.assert_see("None");
}

#[tokio::test]
async fn failures_are_reported_in_the_requests_context() {
    let reported = Reported::default();

    app(&reported)
        .get("/api/broken")
        .header("x-user", "42")
        .await
        .assert_internal_server_error();

    let reported = reported.lock().unwrap();
    let (_, location, user) = &reported[0];
    assert!(location.starts_with("tests/context_values.rs:"), "the `?`: {location}");
    assert_eq!(*user, Some(42));
}

#[tokio::test]
async fn reported_errors_are_reported_where_they_were_reported() {
    let reported = Reported::default();

    app(&reported)
        .get("/api/degraded")
        .header("x-user", "7")
        .await
        .assert_ok()
        .assert_reported::<std::io::Error>();

    let reported = reported.lock().unwrap();
    let (error, location, user) = &reported[0];
    assert_eq!(error, "the cache is down");
    assert!(
        location.starts_with("tests/context_values.rs:"),
        "the call to `report`: {location}"
    );
    assert_eq!(*user, Some(7));
}

#[tokio::test]
async fn tasks_moved_into_the_context_share_its_values() {
    app(&Reported::default())
        .get("/api/spawned")
        .header("x-user", "42")
        .await
        .assert_see("Some(42)");
}

#[tokio::test]
async fn work_outside_requests_has_values_of_its_own() {
    let app = app(&Reported::default());

    app.scope(async || {
        laravel::context::add("job", "send-invoices");
        assert_eq!(laravel::context::get::<String>("job").as_deref(), Some("send-invoices"));
    })
    .await;

    app.scope(async || assert!(!laravel::context::has("job"))).await;
}
