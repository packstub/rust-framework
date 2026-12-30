//! Tests of `http::sse` that need an application.

use std::sync::Arc;
use std::time::Duration;

use futures_util::stream::{self, StreamExt};
use http_body_util::BodyExt;
use tokio::sync::Notify;

use crate::Application;
use crate::http::sse::*;
use crate::routing::Router;
use crate::testing::MakesHttpRequests;

struct NotifyOnDrop(Arc<Notify>);

impl Drop for NotifyOnDrop {
    fn drop(&mut self) {
        self.0.notify_one();
    }
}

fn api_app(routes: impl FnOnce(&mut Router) + Send + Sync + 'static) -> Application {
    Application::configure()
        .replace_env(crate::config::Env::from_iter([("APP_KEY", "")]))
        .with_routing(move |routing, _| {
            routing.api(routes);
        })
        .create()
}

#[tokio::test]
async fn event_streams_end_when_the_server_begins_to_stop() {
    let app = api_app(|route| {
        route.get("/forever", || async {
            EventStream::new(stream::iter([Event::new("first", "1")]).chain(stream::pending()))
        });
    });

    let stop = async {
        tokio::time::sleep(Duration::from_millis(50)).await;
        app.begin_shutdown();
    };
    let streamed = tokio::time::timeout(Duration::from_secs(5), app.get("/api/forever"));
    let (response, ()) = tokio::join!(streamed, stop);

    let response = response.expect("the stream ends once the server begins to stop");
    assert_eq!(response.text(), "event: first\ndata: 1\n\n");
}

#[tokio::test]
async fn event_stream_channel_producers_stop_when_the_server_begins_to_stop() {
    let dropped = Arc::new(Notify::new());
    let app = api_app({
        let dropped = Arc::clone(&dropped);
        move |route| {
            route.get("/forever", move || {
                let dropped = Arc::clone(&dropped);
                async move {
                    EventStream::channel(async move |sse| {
                        let _guard = NotifyOnDrop(dropped);
                        sse.send(Event::new("first", "1")).await?;
                        std::future::pending::<()>().await;
                        Ok(())
                    })
                }
            });
        }
    });

    let stop = async {
        tokio::time::sleep(Duration::from_millis(50)).await;
        app.begin_shutdown();
    };
    let streamed = tokio::time::timeout(Duration::from_secs(5), app.get("/api/forever"));
    let (response, ()) = tokio::join!(streamed, stop);

    let response = response.expect("the stream ends once the server begins to stop");
    assert_eq!(response.text(), "event: first\ndata: 1\n\n");

    tokio::time::timeout(Duration::from_secs(2), dropped.notified())
        .await
        .expect("the channel producer stops once shutdown ends the stream");
}

#[tokio::test]
async fn streamed_channel_producers_stop_when_requests_are_cut_off() {
    let dropped = Arc::new(Notify::new());
    let app = api_app({
        let dropped = Arc::clone(&dropped);
        move |route| {
            route.get("/forever", move || {
                let dropped = Arc::clone(&dropped);
                async move {
                    crate::http::Streamed::channel(async move |sender| {
                        let _guard = NotifyOnDrop(dropped);
                        sender.send("first").await?;
                        std::future::pending::<()>().await;
                        Ok(())
                    })
                }
            });
        }
    });

    let request = http::Request::get("/api/forever")
        .header("host", "localhost")
        .body(axum::body::Body::empty())
        .unwrap();
    let response = tower::ServiceExt::oneshot(app.clone().into_router(), request)
        .await
        .unwrap();
    let mut body = response.into_body();
    let first = body.frame().await.unwrap().unwrap().into_data().unwrap();
    assert_eq!(&first[..], b"first");

    app.cut_off_requests();
    let next = tokio::time::timeout(Duration::from_secs(2), body.frame())
        .await
        .expect("cut-off ends the body");
    assert!(next.unwrap().is_err());

    tokio::time::timeout(Duration::from_secs(2), dropped.notified())
        .await
        .expect("the channel producer stops once requests are cut off");
}
