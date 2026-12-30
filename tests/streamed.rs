use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use http_body_util::BodyExt;
use laravel::Application;
use laravel::config::Env;
use laravel::http::{JsonStream, Streamed};
use laravel::routing::Router;
use laravel::testing::MakesHttpRequests;
use serde::{Serialize, Serializer};
use tokio::sync::Notify;
use tower::ServiceExt;

struct NotifyOnDrop(Arc<Notify>);

impl Drop for NotifyOnDrop {
    fn drop(&mut self) {
        self.0.notify_one();
    }
}

struct Unserializable;

impl Serialize for Unserializable {
    fn serialize<S: Serializer>(&self, _serializer: S) -> Result<S::Ok, S::Error> {
        Err(serde::ser::Error::custom("not today"))
    }
}

fn api_app(reported: Arc<Mutex<Vec<String>>>, routes: impl FnOnce(&mut Router) + Send + Sync + 'static) -> Application {
    Application::configure()
        .replace_env(Env::default())
        .with_routing(move |routing, _| {
            routing.api(routes);
        })
        .with_errors(move |errors, _| {
            errors.report_all(move |error| reported.lock().unwrap().push(error.to_string()));
        })
        .create()
}

fn app(reported: Arc<Mutex<Vec<String>>>) -> Application {
    api_app(reported, |route| {
        route.get("/tokens", || async {
            Streamed::new(laravel::stream::iter(["Hello", ", ", "world"]))
        });
        route.get("/produced", || async {
            Streamed::channel(|sender| async move {
                for word in ["one", "two"] {
                    sender.send(format!("{word}\n")).await?;
                }
                sender.send(laravel::url::to("/done")).await?;
                Ok(())
            })
            .content_type("text/markdown")
        });
        route.get("/failing", || async {
            Streamed::channel(|sender| async move {
                sender.send("partial").await?;
                Err(laravel::abort_with(500, "the model went away"))
            })
        });
        route.get("/panicking", || async {
            Streamed::channel(|sender| async move {
                sender.send("partial").await?;
                panic!("the model's reply was malformed");
            })
        });
        route.get("/users", || async {
            JsonStream::new(laravel::stream::iter([
                serde_json::json!({ "name": "Taylor" }),
                serde_json::json!({ "name": "Abigail" }),
            ]))
            .key("users")
        });
        route.get("/numbers", || async {
            JsonStream::new(laravel::stream::iter([1, 2, 3]))
        });
        route.get("/nothing", || async { JsonStream::new(laravel::stream::empty::<u8>()) });
        route.get("/failing-rows", || async {
            JsonStream::try_new(laravel::stream::iter([
                Ok(1),
                Err(laravel::abort_with(500, "the connection dropped")),
                Ok(3),
            ]))
        });
        route.get("/rows", || async {
            JsonStream::try_new(laravel::stream::iter([Ok::<_, laravel::Error>(1), Ok(2)])).key("rows")
        });
        route.get("/failing-export", || async {
            laravel::http::Download::try_stream(
                "users.csv",
                laravel::stream::iter([
                    Ok("name\n"),
                    Err(laravel::abort_with(500, "the export failed")),
                    Ok("Taylor\n"),
                ]),
            )
        });
        route.get("/broken-json", || async {
            JsonStream::new(laravel::stream::iter([None, Some(Unserializable)]))
        });
    })
}

fn get(uri: &str) -> http::Request<laravel::axum::body::Body> {
    http::Request::get(uri)
        .header("host", "localhost")
        .body(laravel::axum::body::Body::empty())
        .unwrap()
}

async fn body_of(app: Application, uri: &str) -> Result<String, String> {
    let response = app.into_router().oneshot(get(uri)).await.unwrap();
    match response.into_body().collect().await {
        Ok(body) => Ok(String::from_utf8(body.to_bytes().to_vec()).unwrap()),
        Err(error) => Err(error.to_string()),
    }
}

#[tokio::test]
async fn streams_are_sent_unbuffered() {
    app(Arc::default())
        .get("/api/tokens")
        .await
        .assert_ok()
        .assert_header("content-type", "text/plain; charset=utf-8")
        .assert_header("x-accel-buffering", "no")
        .assert_see("Hello, world");
}

#[tokio::test]
async fn producers_send_chunks_in_the_requests_context() {
    let response = app(Arc::default()).get("/api/produced").await;

    response.assert_ok().assert_header("content-type", "text/markdown");
    assert_eq!(response.text(), "one\ntwo\nhttp://localhost/done");
}

#[tokio::test]
async fn a_panicking_producer_is_reported_and_cuts_the_response_short() {
    let reported = Arc::default();

    let body = body_of(app(Arc::clone(&reported)), "/api/panicking").await;

    assert!(body.is_err(), "the client can tell: {body:?}");
    let reported = reported.lock().unwrap();
    assert_eq!(reported.len(), 1, "{reported:?}");
    assert!(reported[0].contains("the model's reply was malformed"), "{reported:?}");
}

#[tokio::test]
async fn producers_stop_when_the_client_goes() {
    let reported = Arc::default();
    let stopped = Arc::new(Notify::new());
    let app = api_app(Arc::clone(&reported), {
        let stopped = Arc::clone(&stopped);
        move |route| {
            route.get("/endless", move || {
                let stopped = Arc::clone(&stopped);
                async move {
                    Streamed::channel(move |sender| async move {
                        let _guard = NotifyOnDrop(stopped);
                        loop {
                            sender.send("tick").await?;
                            tokio::time::sleep(Duration::from_millis(5)).await;
                        }
                    })
                }
            });
        }
    });

    let response = app.into_router().oneshot(get("/api/endless")).await.unwrap();
    let mut body = response.into_body();
    body.frame().await.unwrap().unwrap();
    drop(body);

    tokio::time::timeout(Duration::from_secs(5), stopped.notified())
        .await
        .expect("the producer stops");
    assert!(reported.lock().unwrap().is_empty(), "a client leaving isn't a failure");
}

#[tokio::test]
async fn producers_waiting_for_something_to_send_stop_when_the_client_goes() {
    let reported = Arc::default();
    let stopped = Arc::new(Notify::new());
    let app = api_app(Arc::clone(&reported), {
        let stopped = Arc::clone(&stopped);
        move |route| {
            route.get("/waiting", move || {
                let stopped = Arc::clone(&stopped);
                async move {
                    Streamed::channel(move |sender| async move {
                        let _guard = NotifyOnDrop(stopped);
                        sender.send("listening").await?;
                        std::future::pending::<()>().await;
                        Ok(())
                    })
                }
            });
        }
    });

    let response = app.into_router().oneshot(get("/api/waiting")).await.unwrap();
    let mut body = response.into_body();
    body.frame().await.unwrap().unwrap();
    drop(body);

    tokio::time::timeout(Duration::from_secs(5), stopped.notified())
        .await
        .expect("the producer stops");
    assert!(reported.lock().unwrap().is_empty(), "a client leaving isn't a failure");
}

#[tokio::test]
async fn producers_blocked_on_backpressure_stop_when_the_client_goes() {
    struct DropState(Arc<(AtomicBool, Notify)>);

    impl Drop for DropState {
        fn drop(&mut self) {
            self.0.0.store(true, Ordering::SeqCst);
            self.0.1.notify_one();
        }
    }

    let reported = Arc::default();
    let stopped = Arc::new((AtomicBool::new(false), Notify::new()));
    let app = api_app(Arc::clone(&reported), {
        let stopped = Arc::clone(&stopped);
        move |route| {
            route.get("/backpressured", move || {
                let stopped = Arc::clone(&stopped);
                async move {
                    Streamed::channel(move |sender| async move {
                        let _guard = DropState(stopped);
                        for _ in 0..32 {
                            sender.send("chunk").await?;
                        }
                        Ok(())
                    })
                }
            });
        }
    });

    let response = app.into_router().oneshot(get("/api/backpressured")).await.unwrap();
    let mut body = response.into_body();
    body.frame().await.unwrap().unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(!stopped.0.load(Ordering::SeqCst), "still blocked on full buffer");
    drop(body);

    tokio::time::timeout(Duration::from_secs(5), stopped.1.notified())
        .await
        .expect("the producer stops");
    assert!(reported.lock().unwrap().is_empty(), "a client leaving isn't a failure");
}

#[tokio::test]
async fn producers_do_not_poll_when_the_response_is_dropped_immediately() {
    let reported = Arc::default();
    let polled = Arc::new(AtomicBool::new(false));
    let app = api_app(Arc::clone(&reported), {
        let polled = Arc::clone(&polled);
        move |route| {
            route.get("/discarded", move || {
                let polled = Arc::clone(&polled);
                async move {
                    Streamed::channel(move |sender| async move {
                        polled.store(true, Ordering::SeqCst);
                        sender.send("never").await?;
                        Ok(())
                    })
                }
            });
        }
    });

    let response = app.into_router().oneshot(get("/api/discarded")).await.unwrap();
    drop(response);

    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!polled.load(Ordering::SeqCst));
    assert!(reported.lock().unwrap().is_empty());
}

#[tokio::test]
async fn streamed_sender_closed_notifies_background_work_on_disconnect() {
    let reported = Arc::default();
    let finished = Arc::new(Notify::new());
    let app = api_app(Arc::clone(&reported), {
        let finished = Arc::clone(&finished);
        move |route| {
            route.get("/background", move || {
                let finished = Arc::clone(&finished);
                async move {
                    Streamed::channel(async move |sender| {
                        laravel::task::background(async move {
                            sender.send("started").await?;
                            tokio::select! {
                                biased;
                                () = sender.closed() => {}
                                () = std::future::pending::<()>() => {}
                            }
                            tokio::task::yield_now().await;
                            finished.notify_one();
                            Ok(())
                        })
                    })
                }
            });
        }
    });

    let response = app.into_router().oneshot(get("/api/background")).await.unwrap();
    let mut body = response.into_body();
    let first = body.frame().await.unwrap().unwrap().into_data().unwrap();
    assert_eq!(&first[..], b"started");
    drop(body);

    tokio::time::timeout(Duration::from_secs(2), finished.notified())
        .await
        .expect("background task sees closed() and finishes async cleanup");
    assert!(reported.lock().unwrap().is_empty(), "a client leaving isn't a failure");
}

#[tokio::test]
async fn producers_of_responses_that_are_not_returned_never_run() {
    let ran = Arc::new(AtomicBool::new(false));
    let app = api_app(Arc::default(), {
        let ran = Arc::clone(&ran);
        move |route| {
            route.get("/abandoned", move || {
                let ran = Arc::clone(&ran);
                async move {
                    let streamed = Streamed::channel(move |_| async move {
                        ran.store(true, Ordering::SeqCst);
                        Ok(())
                    });
                    drop(streamed);
                    "not streamed"
                }
            });
        }
    });

    app.get("/api/abandoned").await.assert_see("not streamed");
    tokio::time::sleep(Duration::from_millis(50)).await;

    assert!(!ran.load(Ordering::SeqCst));
}

#[tokio::test]
async fn json_streams_are_arrays_of_their_items() {
    let app = app(Arc::default());

    app.get("/api/users")
        .await
        .assert_ok()
        .assert_header("content-type", "application/json")
        .assert_json(serde_json::json!({ "users": [{ "name": "Taylor" }, { "name": "Abigail" }] }));
    app.get("/api/numbers").await.assert_json(serde_json::json!([1, 2, 3]));
    app.get("/api/nothing").await.assert_json(serde_json::json!([]));
    app.get("/api/rows")
        .await
        .assert_exact_json(serde_json::json!({ "rows": [1, 2] }));
}

#[tokio::test]
async fn an_item_that_cant_be_serialized_breaks_the_json_stream() {
    let reported = Arc::default();

    let body = body_of(app(Arc::clone(&reported)), "/api/broken-json").await;

    assert!(body.is_err(), "{body:?}");
    let reported = reported.lock().unwrap();
    assert_eq!(reported.len(), 1, "{reported:?}");
    assert!(reported[0].contains("not today"), "{reported:?}");
}

#[tokio::test]
async fn a_failing_producer_or_stream_is_reported_and_cuts_the_response_short() {
    for (uri, message) in [
        ("/api/failing", "the model went away"),
        ("/api/failing-rows", "the connection dropped"),
        ("/api/failing-export", "the export failed"),
    ] {
        let reported = Arc::default();

        let body = body_of(app(Arc::clone(&reported)), uri).await;

        assert!(body.is_err(), "the client can tell {uri} failed: {body:?}");
        assert_eq!(*reported.lock().unwrap(), [message]);
    }
}
