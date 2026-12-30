use std::time::Duration;

use laravel::Application;
use laravel::axum::Json;
use laravel::config::Env;
use laravel::config::cors::{Allowed, OriginPattern};
use laravel::crypt::{Cipher, Encrypter};
use laravel::http::client::Attachment;
use laravel::http::middleware::{LimitBody, LimitUploads, TimedOut, Timeout};
use laravel::http::{Middleware, Next, Request, Response};
use laravel::routing::Router;
use laravel::testing::MakesHttpRequests;
use serde_json::{Value, json};

fn app(env: &[(&str, &str)]) -> Application {
    app_with(env, |_| {})
}

fn app_with(env: &[(&str, &str)], configure: impl FnOnce(&mut laravel::config::Config) + 'static) -> Application {
    let env: Env = env.iter().copied().collect();

    Application::configure()
        .replace_env(env)
        .with_config(move |config, _| configure(config))
        .with_routing(|routing, _| {
            routing.routes(|route: &mut Router| {
                route.get("/", || async { "home" });
                route.get("/unframeable", || async {
                    Response::new("never framed").with_header("x-frame-options", "DENY")
                });
                route.delete("/posts/1", || async { "deleted" });
                route.post("/posts/1", || async { "posted" });
                route.post("/echo", |Json(body): Json<Value>| async move { Json(body) });
                route
                    .post("/tiny", |request: Request| async move {
                        request
                            .parse::<serde_json::Map<String, serde_json::Value>>()
                            .map_or(0, |input| input.len())
                            .to_string()
                    })
                    .middleware(LimitBody::bytes(10));
                route
                    .post("/tiny-json", |Json(body): Json<Value>| async move { Json(body) })
                    .middleware(LimitBody::bytes(10));
                route
                    .get("/slow", || async {
                        tokio::time::sleep(Duration::from_secs(5)).await;
                        "done"
                    })
                    .middleware(Timeout::after(Duration::from_millis(50)));
            });
            routing.api(|route: &mut Router| {
                route.get("/users", || async { "users" });
                route.options("/webhooks", || async { "webhook options" });
            });
        })
        .create()
}

const PRODUCTION: &[(&str, &str)] = &[("APP_ENV", "production"), ("APP_URL", "https://example.com")];

const CLOUD_PRODUCTION: &[(&str, &str)] = &[
    ("APP_ENV", "production"),
    ("APP_URL", "https://example.com"),
    ("LARAVEL_CLOUD", "1"),
];

#[tokio::test]
async fn requests_for_the_apps_host_and_subdomains_are_trusted() {
    let app = app(PRODUCTION);

    app.get("/").await.assert_ok();
    app.get("/").header("host", "api.example.com").await.assert_ok();
}

#[tokio::test]
async fn requests_for_other_hosts_are_rejected() {
    let app = app(PRODUCTION);
    let response = app.get("/").header("host", "evil.com").await;

    response
        .assert_status(400)
        .assert_see("Bad Request")
        .assert_dont_see("evil.com");
    assert!(
        response
            .error()
            .is_some_and(|error| error.to_string().contains("the host `evil.com` isn't trusted"))
    );
    app.get("/")
        .header("host", "evil.com")
        .header("accept", "application/json")
        .await
        .assert_json(json!({ "message": "Bad request." }));
}

#[tokio::test]
async fn every_response_carries_the_security_headers() {
    let app = app(PRODUCTION);

    for response in [
        app.get("/").await,
        app.get("/missing").await,
        app.get("/").header("host", "evil.com").await,
    ] {
        response
            .assert_header("x-frame-options", "SAMEORIGIN")
            .assert_header("x-content-type-options", "nosniff");
    }
}

#[tokio::test]
async fn a_responses_own_frame_header_wins() {
    app(&[])
        .get("/unframeable")
        .await
        .assert_header("x-frame-options", "DENY")
        .assert_header("x-content-type-options", "nosniff");
}

#[tokio::test]
async fn hosts_with_user_info_are_rejected() {
    // `example.com:@evil.com` must not pass for `example.com`, because URLs built from it would point at `evil.com`...
    app(PRODUCTION)
        .get("/")
        .header("host", "example.com:@evil.com")
        .await
        .assert_status(400);
}

#[tokio::test]
async fn hosts_arent_checked_locally() {
    app(&[("APP_ENV", "local"), ("APP_URL", "https://example.com")])
        .get("/")
        .header("host", "127.0.0.1:8000")
        .await
        .assert_ok();
}

#[tokio::test]
async fn preflights_allow_the_headers_and_method_asked_for_including_authorization() {
    app(&[])
        .request(laravel::http::Method::OPTIONS, "/api/users")
        .header("origin", "https://spa.example.com")
        .header("access-control-request-method", "DELETE")
        .header("access-control-request-headers", "authorization,content-type")
        .await
        .assert_ok()
        .assert_header("access-control-allow-origin", "*")
        .assert_header("access-control-allow-methods", "DELETE")
        .assert_header("access-control-allow-headers", "authorization,content-type");
}

#[tokio::test]
async fn options_requests_that_arent_preflights_reach_the_router() {
    let app = app(&[]);

    app.request(laravel::http::Method::OPTIONS, "/api/webhooks")
        .header("origin", "https://spa.example.com")
        .await
        .assert_ok()
        .assert_see("webhook options")
        .assert_header("access-control-allow-origin", "*");
    app.request(laravel::http::Method::OPTIONS, "/api/users")
        .await
        .assert_ok()
        .assert_header("allow", "GET, HEAD");
}

#[tokio::test]
async fn preflights_are_answered_even_where_a_route_handles_options() {
    app(&[])
        .request(laravel::http::Method::OPTIONS, "/api/webhooks")
        .header("origin", "https://spa.example.com")
        .header("access-control-request-method", "POST")
        .await
        .assert_ok()
        .assert_dont_see("webhook options")
        .assert_header("access-control-allow-methods", "POST");
}

#[tokio::test]
async fn cross_origin_requests_to_other_paths_get_no_cors_headers() {
    app(&[])
        .get("/")
        .header("origin", "https://spa.example.com")
        .await
        .assert_ok()
        .assert_header_missing("access-control-allow-origin");
}

#[tokio::test]
async fn credentials_allow_only_the_requests_origin() {
    let app = app_with(&[], |config| {
        config.cors.origins = Allowed::only(["https://spa.example.com"]);
        config.cors.credentials = true;
    });

    app.get("/api/users")
        .header("origin", "https://spa.example.com")
        .await
        .assert_header("access-control-allow-origin", "https://spa.example.com")
        .assert_header("access-control-allow-credentials", "true");
}

#[tokio::test]
async fn origins_may_be_wildcards_and_patterns() {
    let app = app_with(&[], |config| {
        config.cors.origins = Allowed::only(["https://spa.example.com", "https://*.example.org"]);
        config.cors.origin_patterns = vec![OriginPattern::new(r"https://pr-\d+\.preview\.dev")];
    });
    let allowed = |origin: &'static str| {
        let app = &app;
        async move {
            app.get("/api/users")
                .header("origin", origin)
                .await
                .headers()
                .get("access-control-allow-origin")
                .is_some_and(|allowed| allowed == origin)
        }
    };

    assert!(allowed("https://spa.example.com").await);
    assert!(allowed("https://app.example.org").await);
    assert!(allowed("https://pr-42.preview.dev").await);
    assert!(!allowed("https://example.org.attacker.dev").await);
    assert!(!allowed("https://pr-42.preview.dev.attacker.dev").await);
    assert!(!allowed("https://other.example.com").await);
}

#[tokio::test]
async fn credentials_with_any_origin_mirror_the_requests_origin() {
    // Browsers refuse a wildcard origin alongside credentials...
    let app = app_with(&[], |config| {
        config.cors.credentials = true;
    });

    app.get("/api/users")
        .header("origin", "https://spa.example.com")
        .await
        .assert_header("access-control-allow-origin", "https://spa.example.com")
        .assert_header("access-control-allow-credentials", "true");
}

#[tokio::test]
async fn wildcard_lists_allow_anything_even_with_credentials() {
    // Browsers refuse a wildcard alongside credentials, so a configured `*` mirrors the request...
    let app = app_with(&[], |config| {
        config.cors.methods = Allowed::only(["*"]);
        config.cors.headers = Allowed::only(["*"]);
        config.cors.exposed_headers = vec![laravel::http::header::HeaderName::from_static("*")];
        config.cors.credentials = true;
    });

    app.request(laravel::http::Method::OPTIONS, "/api/users")
        .header("origin", "https://spa.example.com")
        .header("access-control-request-method", "DELETE")
        .header("access-control-request-headers", "authorization")
        .await
        .assert_ok()
        .assert_header("access-control-allow-methods", "DELETE")
        .assert_header("access-control-allow-headers", "authorization");
    app.get("/api/users")
        .header("origin", "https://spa.example.com")
        .await
        .assert_ok()
        .assert_header("access-control-allow-credentials", "true")
        .assert_header_missing("access-control-expose-headers");
}

#[tokio::test]
async fn forms_spoof_their_method() {
    for content_type in [
        "application/x-www-form-urlencoded",
        "Application/X-Www-Form-Urlencoded; charset=utf-8",
    ] {
        app(&[])
            .post("/posts/1")
            .form([("_method", "DELETE")])
            .header("content-type", content_type)
            .await
            .assert_ok()
            .assert_see("deleted");
    }
}

#[tokio::test]
async fn javascript_spoofs_with_a_header() {
    app(&[])
        .post("/posts/1")
        .header("x-http-method-override", "delete")
        .await
        .assert_see("deleted");
}

#[tokio::test]
async fn only_state_changing_methods_can_be_spoofed() {
    app(&[])
        .post("/posts/1")
        .form([("_method", "GET")])
        .await
        .assert_see("posted");
}

#[tokio::test]
async fn bodies_over_the_routes_limit_are_too_large() {
    let app = app(&[]);

    app.post("/tiny")
        .json(json!({ "name": "Taylor Otwell" }))
        .await
        .assert_status(413);
    app.post("/tiny-json")
        .json(json!({ "name": "Taylor Otwell" }))
        .await
        .assert_status(413);
}

struct ReadsInput;

impl Middleware for ReadsInput {
    async fn handle(&self, mut request: Request, next: Next) -> laravel::Result<Response> {
        request.load_input().await?;
        Ok(next.run(request).await)
    }
}

fn limited_app(configure: impl FnOnce(&mut laravel::http::MiddlewareConfig) + 'static) -> Application {
    let echo = |request: Request| async move {
        request
            .parse::<serde_json::Map<String, serde_json::Value>>()
            .map_or(0, |input| input.len())
            .to_string()
    };

    Application::configure()
        .replace_env(Env::default())
        .with_config(|config, _| {
            config.app.key = Some(Encrypter::generate_key(Cipher::Aes256Cbc));
        })
        .with_routing(move |routing, _| {
            routing.web(move |route: &mut Router| {
                route.post("/tiny", echo).middleware(LimitBody::bytes(10));
                route.post("/large", echo).middleware(LimitBody::bytes(10_000));
                route.middleware(ReadsInput).group(|route| {
                    route.post("/grouped/tiny", echo).middleware(LimitBody::bytes(10));
                });
            });
        })
        .with_middleware(|middleware, _| configure(middleware))
        .create()
}

fn form_of(bytes: usize) -> Value {
    json!({ "bio": "x".repeat(bytes) })
}

#[tokio::test]
async fn a_routes_limit_applies_when_middleware_read_the_body_first() {
    let app = limited_app(|middleware| {
        middleware.remove::<laravel::http::middleware::PreventRequestForgery>();
        middleware.web(|group| {
            group.append(ReadsInput);
        });
    });

    app.post("/tiny").form(form_of(100)).await.assert_status(413);
    app.post("/grouped/tiny").form(form_of(100)).await.assert_status(413);
}

#[tokio::test]
async fn a_route_may_allow_more_than_the_global_limit() {
    let app = limited_app(|middleware| {
        middleware.remove::<laravel::http::middleware::PreventRequestForgery>();
        middleware.prepend(LimitBody::bytes(100));
        middleware.web(|group| {
            group.append(ReadsInput);
        });
    });

    app.post("/large")
        .form(form_of(1_000))
        .await
        .assert_ok()
        .assert_see("1");
}

#[tokio::test]
async fn a_routes_limit_wins_over_its_groups_when_the_group_reads_the_body() {
    let app = limited_app(|middleware| {
        middleware.remove::<laravel::http::middleware::PreventRequestForgery>();
        middleware.web(|group| {
            group.append(LimitBody::bytes(10)).append(ReadsInput);
        });
    });

    app.post("/large").form(form_of(100)).await.assert_ok().assert_see("1");
    app.post("/large").form(form_of(20_000)).await.assert_status(413);
}

#[tokio::test]
async fn bodies_within_the_default_limit_are_read() {
    let body = json!({ "bio": "x".repeat(100_000) });

    app(&[]).post("/echo").json(&body).await.assert_ok().assert_json(body);
}

const MB: usize = 1024 * 1024;

#[derive(serde::Deserialize, laravel::validation::Validate)]
#[validate(anyone)]
struct Video {
    video: Option<laravel::http::UploadedFile>,
}

fn sized_app() -> Application {
    let count = |request: Request| async move {
        request
            .parse::<serde_json::Map<String, serde_json::Value>>()
            .map_or(0, |input| input.len())
            .to_string()
    };

    Application::configure()
        .replace_env(Env::default())
        .with_routing(move |routing, _| {
            routing.routes(move |route: &mut Router| {
                route.post("/default", count);
                route.post("/ignores-input", || async { "ignored" });
                route.post("/imports", count).middleware(LimitBody::megabytes(10));
                let video = async |laravel::validation::Valid(form): laravel::validation::Valid<Video>| {
                    form.video.map_or(0, |video| video.size()).to_string()
                };
                route.post("/videos", video);
                route.post("/films", video).middleware(LimitUploads::megabytes(32));
            });
        })
        .create()
}

#[tokio::test]
async fn bodies_read_into_memory_are_limited_to_2_mb() {
    let app = sized_app();
    let body = form_of(3 * MB);

    let response = app.post("/default").json(&body).await;
    response
        .assert_status(413)
        .assert_json(json!({ "message": "The POST data is too large." }));
    assert_eq!(
        response.error().map(ToString::to_string).as_deref(),
        Some("the request body is larger than its 2 MB limit (`LimitBody`): The POST data is too large.")
    );
    app.post("/default").form(form_of(3 * MB)).await.assert_status(413);
    app.post("/imports").json(&body).await.assert_ok().assert_see("1");
}

#[tokio::test]
async fn bodies_over_the_limit_are_too_large_before_the_handler_runs() {
    let response = sized_app().post("/ignores-input").json(form_of(3 * MB)).await;

    response.assert_status(413).assert_dont_see("ignored");
    assert_eq!(
        response.error().map(ToString::to_string).as_deref(),
        Some("the request body is larger than its 2 MB limit (`LimitBody`): The POST data is too large.")
    );
}

#[tokio::test]
async fn forms_without_a_length_are_left_for_routes_that_allow_more() {
    use tower::ServiceExt;

    let body = format!("name={}", "x".repeat(3 * MB));
    let chunked =
        laravel::axum::body::Body::from_stream(futures_util::stream::once(
            async move { Ok::<_, std::io::Error>(body) },
        ));
    let mut request = http::Request::post("/imports")
        .header("host", "localhost")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(chunked)
        .unwrap();
    request
        .extensions_mut()
        .insert(laravel::axum::extract::ConnectInfo(std::net::SocketAddr::from((
            [127, 0, 0, 1],
            0,
        ))));

    let response = sized_app().into_router().oneshot(request).await.unwrap();

    assert_eq!(response.status(), 200);
}

#[tokio::test]
async fn multipart_forms_may_be_up_to_16_mb() {
    let app = sized_app();

    app.post("/videos")
        .attach("video", Attachment::from_data(vec![0; 3 * MB], "clip.mp4"))
        .await
        .assert_ok()
        .assert_see(&(3 * MB).to_string());
    app.post("/videos")
        .attach("video", Attachment::from_data(vec![0; 17 * MB], "clip.mp4"))
        .await
        .assert_status(413)
        .assert_see("Content Too Large")
        .assert_dont_see("LimitUploads");
}

#[tokio::test]
async fn body_and_upload_limits_are_raised_separately() {
    let app = sized_app();

    app.post("/imports")
        .attach("video", Attachment::from_data(vec![0; 17 * MB], "clip.mp4"))
        .await
        .assert_status(413);
    app.post("/films")
        .attach("video", Attachment::from_data(vec![0; 17 * MB], "clip.mp4"))
        .await
        .assert_ok()
        .assert_see(&(17 * MB).to_string());
    app.post("/films").json(form_of(3 * MB)).await.assert_status(413);
}

#[tokio::test]
async fn a_global_limit_applies_before_any_global_middleware() {
    let app = Application::configure()
        .replace_env(Env::default())
        .with_routing(|routing, _| {
            routing.routes(|route: &mut Router| {
                route.put("/posts/1", || async { "updated" });
            });
        })
        .with_middleware(|middleware, _| {
            middleware.append(LimitBody::megabytes(10));
        })
        .create();

    let mut form = form_of(3 * MB);
    form["_method"] = json!("PUT");

    app.post("/posts/1").form(form).await.assert_ok().assert_see("updated");
}

#[tokio::test]
async fn slow_requests_time_out() {
    let response = app(&[]).get("/slow").await;

    response.assert_status(503).assert_reported::<TimedOut>();
}

struct Mark(&'static str);

impl Middleware for Mark {
    async fn handle(&self, mut request: Request, next: Next) -> laravel::Result<Response> {
        let order = match request.header("x-order") {
            Some(order) => format!("{order},{}", self.0),
            None => self.0.to_owned(),
        };
        request
            .headers_mut()
            .insert("x-order", laravel::http::HeaderValue::from_str(&order).unwrap());
        Ok(next.run(request).await)
    }
}

#[tokio::test]
async fn middleware_run_in_the_order_theyre_configured() {
    let app = Application::configure()
        .replace_env(Env::default())
        .with_routing(|routing, _| {
            routing.api(|route: &mut Router| {
                route.get("/order", |request: Request| async move {
                    request.header("x-order").unwrap_or_default().to_owned()
                });
            });
        })
        .with_middleware(|middleware, _| {
            middleware.append(Mark("global-last")).prepend(Mark("global-first"));
            middleware.api(|group| {
                group.append(Mark("api-last")).prepend(Mark("api-first"));
            });
        })
        .create();

    app.get("/api/order")
        .await
        .assert_ok()
        .assert_see("global-first,global-last,api-first,api-last");
}

#[tokio::test]
async fn configured_proxies_report_the_client() {
    let app = Application::configure()
        .replace_env(Env::default())
        .with_routing(|routing, _| {
            routing.api(|route: &mut Router| {
                route.get("/ip", |request: Request| async move { request.ip().to_string() });
                route.get("/network", |request: Request| async move { request.ip_network() });
            });
        })
        .with_middleware(|middleware, _| {
            middleware.trust_proxies(["10.0.0.0/8"]);
        })
        .create();

    app.get("/api/ip")
        .with_ip([10, 0, 0, 1])
        .header("x-forwarded-for", "203.0.113.7")
        .await
        .assert_see("203.0.113.7");
    app.get("/api/ip")
        .header("x-forwarded-for", "203.0.113.7")
        .await
        .assert_see("127.0.0.1");
    app.get("/api/network")
        .with_ip([10, 0, 0, 1])
        .header("x-forwarded-for", "2001:db8:1:2:abcd::9")
        .await
        .assert_see("2001:db8:1:2::/64");
}

#[tokio::test]
async fn only_the_listed_forwarded_headers_are_trusted() {
    let app = Application::configure()
        .replace_env([("APP_URL", "https://shop.example.com")].into_iter().collect())
        .with_routing(|routing, _| {
            routing.api(|route: &mut Router| {
                route.get("/client", |request: Request| async move {
                    let forwarded_host = request.header("x-forwarded-host");
                    format!("{} {} {forwarded_host:?}", request.ip(), request.origin())
                });
            });
        })
        .with_middleware(|middleware, _| {
            middleware.trust_forwarded_headers(["X-Forwarded-For", "x-forwarded-proto"]);
            middleware.trust_proxies(["*"]);
        })
        .create();

    app.get("/api/client")
        .header("host", "shop.example.com")
        .header("x-forwarded-for", "203.0.113.7")
        .header("x-forwarded-proto", "https")
        .header("x-forwarded-host", "evil.example.com")
        .await
        .assert_see("203.0.113.7 https://shop.example.com None");
}

#[tokio::test]
async fn laravel_cloud_reports_the_client_its_proxy_saw() {
    let app = Application::configure()
        .replace_env([("LARAVEL_CLOUD", "1")].into_iter().collect())
        .with_routing(|routing, _| {
            routing.api(|route: &mut Router| {
                route.get("/ip", |request: Request| async move { request.ip().to_string() });
            });
        })
        .create();

    app.get("/api/ip")
        .with_ip([10, 0, 0, 1])
        .header("x-forwarded-for", "203.0.113.66, 198.51.100.7")
        .await
        .assert_see("198.51.100.7")
        .assert_dont_see("203.0.113.66");
}

#[tokio::test]
async fn invalid_proxies_are_an_error_that_keeps_the_trusted_proxies() {
    let app = Application::configure()
        .replace_env(Env::default())
        .with_routing(|routing, _| {
            routing.api(|route: &mut Router| {
                route.get("/ip", |request: Request| async move { request.ip().to_string() });
            });
        })
        .with_middleware(|middleware, _| {
            middleware.try_trust_proxies(["10.0.0.0/8"]).unwrap();
            let error = middleware
                .try_trust_proxies(["192.168.0.1", "proxy.internal"])
                .unwrap_err();
            assert_eq!(
                error.to_string(),
                "`proxy.internal` isn't an IP address or network, such as `10.0.0.0/8`"
            );
        })
        .create();

    app.get("/api/ip")
        .with_ip([10, 0, 0, 1])
        .header("x-forwarded-for", "203.0.113.7")
        .await
        .assert_see("203.0.113.7");
    app.get("/api/ip")
        .with_ip([192, 168, 0, 1])
        .header("x-forwarded-for", "203.0.113.7")
        .await
        .assert_see("192.168.0.1");
}

fn app_trusting_shop_test(env: &[(&str, &str)]) -> Application {
    Application::configure()
        .replace_env(env.iter().copied().collect())
        .with_routing(|routing, _| {
            routing.routes(|route: &mut Router| {
                route.get("/", || async { "home" });
            });
        })
        .with_middleware(|middleware, _| {
            middleware.trust_hosts(["shop.test"]);
        })
        .create()
}

#[tokio::test]
async fn configured_hosts_are_the_only_ones_trusted() {
    let app = app_trusting_shop_test(PRODUCTION);

    app.get("/").header("host", "shop.test").await.assert_ok();
    app.get("/").header("host", "example.com").await.assert_status(400);
}

#[tokio::test]
async fn laravel_cloud_trusts_every_host_it_routes_to_the_app() {
    let app = app(CLOUD_PRODUCTION);

    app.get("/").header("host", "other.test").await.assert_ok();
    app.get("/")
        .header("host", "other.test")
        .header("x-forwarded-host", "")
        .await
        .assert_ok();
}

#[tokio::test]
async fn laravel_cloud_checks_a_forwarded_host_against_the_app_url() {
    let app = app(CLOUD_PRODUCTION);

    app.get("/")
        .header("x-forwarded-host", "evil.test")
        .await
        .assert_status(400);
}

#[tokio::test]
async fn configured_hosts_are_the_only_ones_trusted_on_laravel_cloud() {
    let app = app_trusting_shop_test(CLOUD_PRODUCTION);

    app.get("/").header("host", "other.test").await.assert_status(400);
}
