use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{MethodRouter, get};
use laravel::http::client::{self, Backoff};
use laravel::time::{Timestamp, ToSpan};

use crate::http_client::{application, serve};

async fn server() -> (String, Arc<AtomicUsize>) {
    let hits = Arc::new(AtomicUsize::new(0));
    let unavailable = Arc::clone(&hits);
    let router = axum::Router::new()
        .route("/limited", fails_once(StatusCode::TOO_MANY_REQUESTS, "1"))
        .route("/ready", fails_once(StatusCode::SERVICE_UNAVAILABLE, "0"))
        .route(
            "/slow",
            get(|| async { tokio::time::sleep(Duration::from_secs(5)).await }),
        )
        .route(
            "/unavailable",
            get(move || async move {
                unavailable.fetch_add(1, Ordering::SeqCst);
                StatusCode::SERVICE_UNAVAILABLE
            }),
        );

    (serve(router).await, hits)
}

/// A route that answers its first request with `status` and a `Retry-After` header, and later ones with `done`.
fn fails_once(status: StatusCode, retry_after: &'static str) -> MethodRouter {
    let failed = Arc::new(AtomicBool::new(false));
    get(move || {
        let failed = Arc::clone(&failed);
        async move {
            if failed.swap(true, Ordering::SeqCst) {
                "done".into_response()
            } else {
                (status, [("retry-after", retry_after)]).into_response()
            }
        }
    })
}

#[tokio::test]
async fn retry_after_sets_the_shortest_wait_before_the_next_attempt() {
    let (url, _) = server().await;
    let app = application();
    app.scope(async || {
        let started = Instant::now();
        let response = client::get(format!("{url}/limited"))
            .retry(2, 10.milliseconds())
            .await
            .unwrap();
        assert_eq!(response.text(), "done");
        assert!(
            started.elapsed() >= Duration::from_secs(1),
            "the server asked for a second: {:?}",
            started.elapsed()
        );

        let started = Instant::now();
        client::get(format!("{url}/ready"))
            .retry(2, 200.milliseconds())
            .await
            .unwrap();
        assert!(
            started.elapsed() >= Duration::from_millis(200),
            "a shorter Retry-After keeps the backoff: {:?}",
            started.elapsed()
        );
    })
    .await;
}

#[tokio::test]
async fn retry_after_longer_than_the_timeout_returns_the_response() {
    let app = application();
    app.travel_to(Timestamp::from_second(1_445_412_480).unwrap());
    app.scope(async || {
        let http = client::fake().with(
            "example.com/*",
            client::sequence()
                .push(client::response().status(429).header("retry-after", "3600"))
                .push(
                    client::response()
                        .status(503)
                        .header("retry-after", "Wed, 21 Oct 2015 07:28:30 GMT"),
                )
                .push(
                    client::response()
                        .status(503)
                        .header("retry-after", "Wed, 21 Oct 2015 07:28:05 GMT"),
                )
                .push("done"),
        );
        let request = client::get("https://example.com/rates")
            .retry(3, 100.milliseconds())
            .timeout(10.seconds());

        let error = request.clone().await.unwrap_err();
        assert_eq!(
            error.response().map(|response| response.status()),
            Some(StatusCode::TOO_MANY_REQUESTS)
        );
        http.assert_sent_count(1);

        let error = request.clone().await.unwrap_err();
        assert_eq!(
            error.response().map(|response| response.status()),
            Some(StatusCode::SERVICE_UNAVAILABLE),
            "the date is 30 seconds after the application's clock"
        );
        http.assert_sent_count(2);

        assert_eq!(request.await.unwrap().text(), "done", "5 seconds fits the timeout");
        http.assert_sent_count(4);
    })
    .await;
}

#[tokio::test]
async fn retry_after_without_a_timeout_returns_the_response_instead_of_waiting() {
    let app = application();
    app.scope(async || {
        let http = client::fake().with(
            "example.com/*",
            client::sequence()
                .push(client::response().status(429).header("retry-after", "259200"))
                .push("done"),
        );
        let request = client::get("https://example.com/rates")
            .retry(3, 100.milliseconds())
            .timeout(0.seconds());

        let error = tokio::time::timeout(Duration::from_secs(5), request)
            .await
            .expect("a 72 hour Retry-After without a timeout returns at once")
            .unwrap_err();
        assert_eq!(
            error.response().map(|response| response.status()),
            Some(StatusCode::TOO_MANY_REQUESTS)
        );
        http.assert_sent_count(1);
    })
    .await;
}

#[tokio::test]
async fn a_total_timeout_cuts_an_attempt_short() {
    let (url, _) = server().await;
    let app = application();
    app.scope(async || {
        let started = Instant::now();
        let error = client::get(format!("{url}/slow"))
            .timeout(10.seconds())
            .retry(3, Duration::ZERO)
            .total_timeout(200.milliseconds())
            .await
            .unwrap_err();

        assert!(error.is_timeout(), "{error:?}");
        assert!(started.elapsed() < Duration::from_secs(1), "{:?}", started.elapsed());
    })
    .await;
}

#[tokio::test]
async fn retries_stop_when_the_next_wait_would_outlast_the_total_timeout() {
    let (url, hits) = server().await;
    let app = application();
    app.scope(async || {
        let started = Instant::now();
        let error = client::get(format!("{url}/unavailable"))
            .retry(5, Backoff::exponential(100.milliseconds()))
            .total_timeout(250.milliseconds())
            .await
            .unwrap_err();

        assert_eq!(
            error.response().map(|response| response.status()),
            Some(StatusCode::SERVICE_UNAVAILABLE)
        );
        assert_eq!(hits.load(Ordering::SeqCst), 2, "the second wait of 200ms doesn't fit");
        assert!(
            started.elapsed() < Duration::from_millis(250),
            "{:?}",
            started.elapsed()
        );
    })
    .await;
}

#[tokio::test]
async fn a_total_timeout_bounds_retry_after_instead_of_the_timeout() {
    let app = application();
    app.scope(async || {
        let http = client::fake().with(
            "example.com/*",
            client::sequence()
                .push(client::response().status(429).header("retry-after", "30"))
                .push("done")
                .push(client::response().status(429).header("retry-after", "600")),
        );
        let request = client::get("https://example.com/rates")
            .timeout(1.second())
            .retry(3, 100.milliseconds())
            .total_timeout(5.minutes());

        let response = request.clone().await.unwrap();
        assert_eq!(
            response.text(),
            "done",
            "30 seconds is longer than the timeout but fits the total"
        );
        http.assert_sent_count(2);

        let error = request.await.unwrap_err();
        assert_eq!(
            error.response().map(|response| response.status()),
            Some(StatusCode::TOO_MANY_REQUESTS)
        );
        http.assert_sent_count(3);
    })
    .await;
}

#[tokio::test]
async fn faked_retry_waits_count_toward_the_total_timeout() {
    let app = application();
    app.scope(async || {
        let busy = || client::response().status(429).header("retry-after", "4");
        let http = client::fake().with(
            "example.com/*",
            client::sequence().push(busy()).push(busy()).push("done"),
        );

        let error = client::get("https://example.com/rates")
            .retry(3, 100.milliseconds())
            .total_timeout(6.seconds())
            .await
            .unwrap_err();

        assert_eq!(
            error.response().map(|response| response.status()),
            Some(StatusCode::TOO_MANY_REQUESTS)
        );
        http.assert_sent_count(2);
    })
    .await;
}

#[tokio::test]
async fn the_request_span_counts_its_resends() {
    let (lines, _guard) = crate::support::Lines::capture();
    let app = application();
    app.scope(async || {
        let _http = client::fake().with("example.com/*", client::sequence().push(503).push(503).push("done"));

        client::get("https://example.com/feed")
            .retry(3, Duration::ZERO)
            .await
            .unwrap();
    })
    .await;

    let line = lines.find("GET https://example.com/feed 200");
    assert_eq!(line["span"]["http.request.resend_count"], 2, "{line:#}");
}
