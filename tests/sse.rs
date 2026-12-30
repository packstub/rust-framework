#![cfg(feature = "minijinja")]

use std::convert::Infallible;
use std::sync::{Arc, Mutex};

use laravel::Application;
use laravel::axum::response::sse::{self, Sse};
use laravel::config::Env;
use laravel::crypt::{Cipher, Encrypter};
use laravel::http::Json;
use laravel::http::sse::{Event, EventData, EventStream};
use laravel::routing::Router;
use laravel::stream::{self, StreamExt};
use laravel::testing::MakesHttpRequests;
use laravel::view::{Html, data, view};
use serde_json::json;

use crate::support;

use support::{TempDir, WithDir};

fn root() -> TempDir {
    TempDir::with_files(
        "sse",
        &[(
            "resources/views/tasks.html",
            "<ul>{% block row %}<li>{{ task }}</li>{% endblock %}</ul>",
        )],
    )
}

fn app(reported: Arc<Mutex<Vec<String>>>) -> WithDir {
    let root = root();
    let app = Application::configure()
        .replace_env(Env::from_iter([("APP_BASE_PATH", root.to_str().unwrap())]))
        .with_config(|config, _| {
            config.app.key = Some(Encrypter::generate_key(Cipher::Aes256Cbc));
        })
        .with_routing(|routing, _| {
            routing.web(|route: &mut Router| {
                route.get("/events", || async {
                    EventStream::new(stream::iter([
                        Event::new(
                            "task-added",
                            view("tasks", data! { task => "Write docs" }).fragment("row"),
                        ),
                        Event::new("count", Html::raw("<b>1</b>")).id("1"),
                        Event::message("hello"),
                        Event::new("lines", "one\r\ntwo"),
                        Event::new("done", ""),
                    ]))
                });
                route.get("/failures", || async {
                    EventStream::new(stream::iter([
                        Event::new("broken", view("missing", ())),
                        Event::new("two\nlines", "data"),
                        Event::new("fine", "still streaming"),
                    ]))
                });
                route.get("/updates", || async {
                    EventStream::new(stream::iter([
                        EventData::from("Writing docs"),
                        EventData::from(Json(json!({ "progress": 0.5 }))),
                    ]))
                });
                route.get("/ends-with", || async {
                    EventStream::new(stream::iter(["only"])).end_with(Event::new("finished", "bye"))
                });
                route.get("/endless", || async {
                    EventStream::new(stream::iter(["only"])).without_end_event()
                });
                route.get("/axum", || async {
                    let events = stream::iter(["Write docs", "Ship it"]).map(|task| {
                        let row = view("tasks", data! { task })
                            .fragment("row")
                            .render()
                            .map_or_else(|error| error.to_string(), Html::into_string);
                        Ok::<_, Infallible>(sse::Event::default().data(row))
                    });
                    Sse::new(events)
                });
                route.get("/channel", || async {
                    EventStream::channel(async |sse| {
                        let rendered = view("tasks", data! { task => "Channel" }).fragment("row").render()?;
                        sse.send(Event::new("task", rendered)).await?;
                        sse.send(Json(json!({ "step": 2 }))).await?;
                        Ok(())
                    })
                });
                route.get("/channel-error", || async {
                    EventStream::channel(async |sse| {
                        sse.send("first").await?;
                        Err(laravel::abort_with(500, "stream exploded"))
                    })
                });
            });
        })
        .with_errors(move |errors, _| {
            errors.report_all(move |error| reported.lock().unwrap().push(error.to_string()));
        })
        .create();

    WithDir::new(app, root)
}

fn get(uri: &str) -> http::Request<laravel::axum::body::Body> {
    http::Request::get(uri)
        .header("host", "localhost")
        .body(laravel::axum::body::Body::empty())
        .unwrap()
}

#[tokio::test]
async fn event_streams_send_named_events_with_rendered_views() {
    let response = app(Arc::default()).get("/events").await;

    response
        .assert_ok()
        .assert_header("content-type", "text/event-stream")
        .assert_header("cache-control", "no-cache")
        .assert_header("x-accel-buffering", "no");
    assert_eq!(
        response.text(),
        concat!(
            "event: task-added\ndata: <li>Write docs</li>\n\n",
            "event: count\ndata: <b>1</b>\nid: 1\n\n",
            "data: hello\n\n",
            "event: lines\ndata: one\ndata: two\n\n",
            "event: done\ndata: \ndata: \n\n",
            "event: update\ndata: </stream>\n\n",
        )
    );
}

#[tokio::test]
async fn data_without_a_name_is_an_update() {
    assert_eq!(
        app(Arc::default()).get("/updates").await.text(),
        concat!(
            "event: update\ndata: Writing docs\n\n",
            "event: update\ndata: {\"progress\":0.5}\n\n",
            "event: update\ndata: </stream>\n\n",
        )
    );
}

#[tokio::test]
async fn streams_end_with_the_event_they_say() {
    let app = app(Arc::default());

    assert_eq!(
        app.get("/ends-with").await.text(),
        "event: update\ndata: only\n\nevent: finished\ndata: bye\n\n"
    );
    assert_eq!(app.get("/endless").await.text(), "event: update\ndata: only\n\n");
}

#[tokio::test]
async fn events_that_cant_be_sent_are_reported_and_skipped() {
    let reported = Arc::default();
    let response = app(Arc::clone(&reported)).get("/failures").await;

    assert_eq!(
        response.text(),
        "event: fine\ndata: still streaming\n\nevent: update\ndata: </stream>\n\n"
    );
    let reported = reported.lock().unwrap();
    assert_eq!(reported.len(), 2, "{reported:?}");
    assert!(reported[0].contains("`missing`"), "{reported:?}");
    assert!(reported[1].contains("line breaks"), "{reported:?}");
}

#[tokio::test]
async fn streamed_bodies_are_read_in_the_request_context() {
    let response = app(Arc::default()).get("/axum").await;

    assert_eq!(
        response.text(),
        "data: <li>Write docs</li>\n\ndata: <li>Ship it</li>\n\n"
    );
}

#[tokio::test]
async fn event_stream_channels_support_question_mark_context_and_stop_without_end_event_on_error() {
    let reported = Arc::default();
    let app = app(Arc::clone(&reported));

    let ok = app.get("/channel").await;
    ok.assert_ok()
        .assert_header("content-type", "text/event-stream")
        .assert_header("x-accel-buffering", "no");
    assert_eq!(
        ok.text(),
        concat!(
            "event: task\ndata: <li>Channel</li>\n\n",
            "event: update\ndata: {\"step\":2}\n\n",
            "event: update\ndata: </stream>\n\n",
        )
    );

    let failed = app.get("/channel-error").await;
    failed.assert_ok();
    assert_eq!(failed.text(), "event: update\ndata: first\n\n");
    let reported = reported.lock().unwrap();
    assert_eq!(reported.len(), 1, "{reported:?}");
    assert!(reported[0].contains("stream exploded"), "{reported:?}");
}

#[tokio::test]
async fn event_stream_channels_stop_their_producer_when_the_client_disconnects() {
    use tower::ServiceExt as _;

    let reported = Arc::new(Mutex::new(Vec::<String>::new()));
    let (orders, _) = tokio::sync::broadcast::channel::<String>(16);
    let app = Application::configure()
        .replace_env(Env::default())
        .with_config(|config, _| {
            config.app.key = Some(Encrypter::generate_key(Cipher::Aes256Cbc));
        })
        .with_routing({
            let orders = orders.clone();
            move |routing, _| {
                routing.web(|route: &mut Router| {
                    route.get("/orders", move || {
                        let mut placed = orders.subscribe();
                        async move {
                            EventStream::channel(async move |sse| {
                                sse.send("listening").await?;
                                while let Ok(order) = placed.recv().await {
                                    sse.send(order).await?;
                                }
                                Ok(())
                            })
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

    for _ in 0..3 {
        let response = app.clone().into_router().oneshot(get("/orders")).await.unwrap();
        let mut body = response.into_body().into_data_stream();
        let first = body.next().await.unwrap().unwrap();
        assert_eq!(&first[..], b"event: update\ndata: listening\n\n");
        drop(body);
    }

    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while orders.receiver_count() > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{} producers still wait for an order", orders.receiver_count()));
    assert!(reported.lock().unwrap().is_empty(), "a client leaving isn't a failure");
}

#[tokio::test]
async fn event_stream_sender_closed_notifies_background_work_on_disconnect() {
    use tower::ServiceExt as _;

    let reported = Arc::new(Mutex::new(Vec::<String>::new()));
    let finished = Arc::new(tokio::sync::Notify::new());
    let app = Application::configure()
        .replace_env(Env::default())
        .with_config(|config, _| {
            config.app.key = Some(Encrypter::generate_key(Cipher::Aes256Cbc));
        })
        .with_routing({
            let finished = Arc::clone(&finished);
            move |routing, _| {
                routing.web(|route: &mut Router| {
                    route.get("/chat", move || {
                        let finished = Arc::clone(&finished);
                        async move {
                            EventStream::channel(async move |sse| {
                                laravel::task::background(async move {
                                    sse.send("started").await?;
                                    tokio::select! {
                                        biased;
                                        () = sse.closed() => {}
                                        () = std::future::pending::<()>() => {}
                                    }
                                    tokio::task::yield_now().await;
                                    finished.notify_one();
                                    Ok(())
                                })
                            })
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

    let response = app.into_router().oneshot(get("/chat")).await.unwrap();
    let mut body = response.into_body().into_data_stream();
    let first = body.next().await.unwrap().unwrap();
    assert_eq!(&first[..], b"event: update\ndata: started\n\n");
    drop(body);

    tokio::time::timeout(std::time::Duration::from_secs(2), finished.notified())
        .await
        .expect("background task sees closed() and finishes async cleanup");
    assert!(reported.lock().unwrap().is_empty(), "a client leaving isn't a failure");
}
