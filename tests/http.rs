use std::any::type_name;
use std::sync::{Arc, Mutex};

use laravel::config::session::Driver;
use laravel::config::{Env, Section};
use laravel::crypt::{Cipher, Encrypter};
use laravel::foundation::StartupError;
use laravel::http::{
    IntoResponse, Json, Method, Middleware, MiddlewareGroup, Next, Redirect, Request, Response, StatusCode,
};
use laravel::routing::Params;
use laravel::routing::Router;
use laravel::testing::MakesHttpRequests;
use laravel::{Application, OrAbort};
use rstest::rstest;
use serde_json::json;

#[derive(Clone, Default)]
struct Trace(Arc<Mutex<Vec<String>>>);

impl Trace {
    fn layer(&self, name: &str) -> Traced {
        Traced {
            name: name.to_owned(),
            trace: self.clone(),
        }
    }

    fn take(&self) -> Vec<String> {
        std::mem::take(&mut self.0.lock().unwrap())
    }
}

struct Traced {
    name: String,
    trace: Trace,
}

impl Middleware for Traced {
    async fn handle(&self, request: Request, next: Next) -> laravel::Result<Response> {
        let route = request.current_route().map_or("-", |route| route.uri()).to_owned();
        self.trace.0.lock().unwrap().push(format!("{} ({route})", self.name));

        Ok(next.run(request).await)
    }
}

struct Guard;

impl Middleware for Guard {
    async fn handle(&self, request: Request, next: Next) -> laravel::Result<Response> {
        laravel::abort_unless(request.header("x-allowed").is_some(), 403)?;

        Ok(next.run(request).await)
    }
}

async fn home() -> &'static str {
    "Welcome home"
}

async fn show_user(Params(user): Params<u64>) -> laravel::Result<String> {
    let name = [(1, "Taylor"), (2, "Jess")]
        .into_iter()
        .find(|(id, _)| *id == user)
        .map(|(_, name)| name);

    Ok(format!("User {}", name.or_abort(404)?))
}

struct PreviousPage;

impl Middleware for PreviousPage {
    async fn handle(&self, request: Request, next: Next) -> laravel::Result<Response> {
        let mut request = request.into_http();
        request
            .headers_mut()
            .insert("referer", laravel::http::HeaderValue::from_static("/users/2"));
        Ok(next.run(Request::from_http(request)).await)
    }
}

struct LowercaseNames;

impl Middleware for LowercaseNames {
    async fn handle(&self, mut request: Request, next: Next) -> laravel::Result<Response> {
        request.transform_input(|input| {
            if let Some(serde_json::Value::String(name)) = input.get_mut("name") {
                *name = name.to_lowercase();
            }
        });

        Ok(next.run(request).await)
    }
}

#[derive(serde::Deserialize, laravel::validation::Validate)]
struct EchoInput {
    name: Option<String>,
    tags: Option<Vec<String>>,
    #[serde(default)]
    admin: bool,
    email: Option<String>,
}

async fn echo(request: Request) -> laravel::Result<Json<serde_json::Value>> {
    let input: EchoInput = request.parse()?;
    Ok(Json(json!({
        "name": input.name,
        "tags": input.tags,
        "admin": input.admin,
        "has_email": input.email.is_some(),
        "handler": request.current_route().map(|route| route.handler()),
        "is_echo": request.route_is(echo),
    })))
}

async fn store_user() -> Redirect {
    Redirect::route(show_user, 2)
}

async fn urls() -> laravel::Result<Json<serde_json::Value>> {
    Ok(Json(json!({
        "show": laravel::url::route(show_user, 1)?,
        "named": laravel::url::route(show_user, [("user", "2"), ("tab", "posts")])?,
        "uuid": laravel::url::route(show_user, uuid::Uuid::nil())?,
        "url": laravel::url::to("/about"),
        "after_static_text": laravel::url::route(show_invoice, [("invoice", "42")])?,
    })))
}

async fn show_invoice(Params(invoice): Params<u64>) -> String {
    format!("Invoice {invoice}")
}

async fn dashboard() -> &'static str {
    "Dashboard"
}

async fn unrouted() {}

async fn broken() -> laravel::Result<()> {
    Err(std::io::Error::other("the disk is full"))?
}

fn app(debug: bool, trace: &Trace) -> Application {
    let web_trace = trace.clone();
    let route_trace = trace.clone();
    let global_trace = trace.clone();

    Application::configure()
        .replace_env(Env::default())
        .with_config(move |config, _| {
            config.app.debug = debug;
            config.app.key = Some(Encrypter::generate_key(Cipher::Aes256Cbc));
            config.session.driver = Driver::Memory;
        })
        .with_routing(move |routing, _| {
            routing
                .web(move |route: &mut Router| {
                    route.get("/", home);
                    route.get("/users/{user}", show_user);
                    route.post("/users", store_user);
                    route.post("/echo", echo);
                    route.post("/echo/lowercase", echo).middleware(LowercaseNames);
                    route.get("/urls", urls);
                    route.get("/invoices/invoice-{invoice}", show_invoice);
                    route.post("/back", || async { Redirect::back() });
                    route
                        .post("/back/previous", || async { Redirect::back() })
                        .middleware(PreviousPage);
                    route.post("/comments", || async {
                        Redirect::route(show_user, 2).with_fragment("comment-3")
                    });
                    route.post("/replies", || async {
                        Redirect::to("/users/1#top").with_fragment("#replies")
                    });
                    route.post("/with-query", || async {
                        Redirect::route(show_user, 2).with_query([("tab", "comments"), ("sort", "newest")])
                    });
                    route.post("/with-query-existing", || async {
                        Redirect::to("/users/2?draft=1").with_query([("tab", "comments")])
                    });
                    route.post("/with-query-and-fragment", || async {
                        Redirect::route(show_user, 2)
                            .with_query([("tab", "comments")])
                            .with_fragment("reply")
                    });
                    route.post("/with-fragment-then-query", || async {
                        Redirect::route(show_user, 2)
                            .with_fragment("reply")
                            .with_query([("tab", "comments")])
                    });
                    route.post("/with-empty-query", || async {
                        let empty: [(&str, &str); 0] = [];
                        Redirect::route(show_user, 2).with_query(empty)
                    });
                    route.get("/broken", broken);
                    route.redirect("/old", "/");
                    route.permanent_redirect("/posts/{post}/comments/{comment}", "/articles/{post}/notes/{comment}");
                    route.redirect("/docs/{*page}", "/manual/{*page}");
                    route.get("/unrouted", || async { laravel::url::route(unrouted, ()) });
                    route.get("/redirect-unrouted", || async {
                        Redirect::route(unrouted, ()).with("status", "Lost")
                    });
                    route.get("/ambiguous", || async { laravel::url::route(home, ()) });
                    route.get("/missing-parameter", || async { laravel::url::route(show_user, ()) });

                    route
                        .prefix("/admin")
                        .middleware(route_trace.layer("admin"))
                        .group(|route| {
                            route.get("/", dashboard).middleware(Guard);
                            route.get("/open", home);
                        });
                })
                .api(|route: &mut Router| {
                    route.get("/status", || async { Json(json!({ "ok": true })) });
                });
        })
        .with_middleware(move |middleware, _| {
            middleware.append(global_trace.layer("global"));
            middleware.web(|group| {
                group.append(web_trace.layer("web"));
            });
        })
        .create()
}

#[tokio::test]
async fn passes_route_parameters_to_handlers() {
    let app = app(false, &Trace::default());

    app.get("/users/1").await.assert_ok().assert_see("User Taylor");
}

#[tokio::test]
async fn parameters_that_dont_parse_are_not_found() {
    let app = app(false, &Trace::default());

    app.get("/users/taylor").await.assert_not_found();
    app.get("/users/taylor")
        .header("accept", "application/json")
        .await
        .assert_not_found()
        .assert_json(serde_json::json!({ "message": "Not Found" }));
}

#[tokio::test]
async fn redirect_routes_fill_in_their_parameters() {
    let app = app(false, &Trace::default());

    app.get("/old").await.assert_redirect_to("/");
    app.get("/posts/a%20b/comments/7")
        .await
        .assert_status(301)
        .assert_header("location", "/articles/a%20b/notes/7");
    app.get("/docs/getting-started/install")
        .await
        .assert_redirect_to("/manual/getting-started/install");
}

#[tokio::test]
async fn options_requests_are_answered_with_the_routes_methods() {
    let app = app(false, &Trace::default());

    app.request(Method::OPTIONS, "/users/1")
        .await
        .assert_ok()
        .assert_header("allow", "GET, HEAD");
    app.delete("/users/1")
        .await
        .assert_status(405)
        .assert_header("allow", "GET, HEAD");
}

#[tokio::test]
async fn api_routes_use_the_api_prefix_without_the_web_group() {
    let trace = Trace::default();
    let app = app(false, &trace);

    app.get("/api/status")
        .await
        .assert_ok()
        .assert_json(json!({ "ok": true }));
    assert_eq!(trace.take(), ["global (-)"]);
}

#[tokio::test]
async fn unmatched_requests_run_global_middleware_and_render_a_not_found_page() {
    let trace = Trace::default();
    let app = app(false, &trace);

    app.get("/nope")
        .await
        .assert_not_found()
        .assert_see("404")
        .assert_see("Not Found");
    assert_eq!(trace.take(), ["global (-)"]);
}

#[tokio::test]
async fn middleware_runs_global_then_group_then_route() {
    let trace = Trace::default();
    let app = app(false, &trace);

    app.get("/admin/open").await.assert_ok();

    assert_eq!(trace.take(), ["global (-)", "web (/admin/open)", "admin (/admin/open)"]);
}

#[tokio::test]
async fn middleware_can_short_circuit_or_pass_requests_on() {
    let app = app(false, &Trace::default());

    app.get("/admin").await.assert_forbidden();
    app.get("/admin").header("x-allowed", "1").await.assert_ok();
}

#[tokio::test]
async fn requests_expose_json_input_and_the_route() {
    let app = app(false, &Trace::default());

    // Query parameters never bleed into body parsing...
    app.post("/echo?admin=1")
        .json(json!({ "name": "Taylor", "tags": ["a", "b"] }))
        .await
        .assert_ok()
        .assert_json(json!({
            "name": "Taylor",
            "tags": ["a", "b"],
            "admin": false,
            "has_email": false,
            "handler": "http::http::echo",
            "is_echo": true,
        }));
    app.post("/echo")
        .json(json!({ "name": "Taylor", "tags": ["a", "b"], "admin": true }))
        .await
        .assert_ok()
        .assert_json(json!({
            "name": "Taylor",
            "tags": ["a", "b"],
            "admin": true,
            "has_email": false,
            "handler": "http::http::echo",
            "is_echo": true,
        }));
}

#[tokio::test]
async fn requests_expose_form_input() {
    let app = app(false, &Trace::default());

    app.post("/echo")
        .form([("name", "Jess"), ("tags[]", "x"), ("tags[]", "y")])
        .await
        .assert_json(json!({ "name": "Jess", "tags": ["x", "y"], "admin": false }));
}

#[tokio::test]
async fn middleware_transform_input_whenever_its_read() {
    let app = app(false, &Trace::default());

    app.post("/echo/lowercase")
        .json(json!({ "name": "  TAYLOR  " }))
        .await
        .assert_json(json!({ "name": "taylor" }));
}

#[tokio::test]
async fn generates_urls() {
    let app = app(false, &Trace::default());

    app.get("/urls").await.assert_json(json!({
        "show": "http://localhost/users/1",
        "named": "http://localhost/users/2?tab=posts",
        "uuid": "http://localhost/users/00000000-0000-0000-0000-000000000000",
        "url": "http://localhost/about",
        "after_static_text": "http://localhost/invoices/invoice-42",
    }));
    app.get("/invoices/invoice-42").await.assert_see("Invoice 42");
}

#[tokio::test]
async fn redirects_to_routes() {
    let app = app(false, &Trace::default());

    app.post("/users").await.assert_redirect_to_route(show_user, 2);
}

#[rstest]
#[case::no_route("/unrouted", "`http::http::unrouted` doesn't handle any route")]
#[case::redirecting_to_no_route("/redirect-unrouted", "`http::http::unrouted` doesn't handle any route")]
#[case::several_routes(
    "/ambiguous",
    "`http::http::home` handles more than one route (/, /admin/open): give each its own handler, or make the others \
     redirects with `route.redirect(..)`"
)]
#[case::missing_parameter(
    "/missing-parameter",
    "missing parameter `user` for `http::http::show_user` (/users/{user})"
)]
#[tokio::test]
async fn urls_need_a_handler_of_one_route_and_its_parameters(#[case] uri: &str, #[case] message: &str) {
    let app = app(true, &Trace::default());

    app.get(uri)
        .header("accept", "application/json")
        .await
        .assert_internal_server_error()
        .assert_json(json!({ "message": message }));
}

#[tokio::test]
async fn redirects_to_a_fragment_replacing_any_fragment_the_target_has() {
    let app = app(false, &Trace::default());

    app.post("/comments").await.assert_redirect_to("/users/2#comment-3");
    app.post("/replies").await.assert_redirect_to("/users/1#replies");
}

#[tokio::test]
async fn redirects_append_query_parameters_before_any_fragment() {
    let app = app(false, &Trace::default());

    app.post("/with-query")
        .await
        .assert_redirect_to("/users/2?tab=comments&sort=newest");
    app.post("/with-query-existing")
        .await
        .assert_redirect_to("/users/2?draft=1&tab=comments");
    app.post("/with-query-and-fragment")
        .await
        .assert_redirect_to("/users/2?tab=comments#reply");
    app.post("/with-fragment-then-query")
        .await
        .assert_redirect_to("/users/2?tab=comments#reply");
    app.post("/with-empty-query").await.assert_redirect_to("/users/2");
}

#[rstest]
#[case::a_path("/users/1")]
#[case::this_site("http://localhost/users/1")]
#[tokio::test]
async fn redirects_back_to_the_referer(#[case] referer: &str) {
    let app = app(false, &Trace::default());

    app.post("/back")
        .header("referer", referer)
        .await
        .assert_header("location", referer);
}

#[rstest]
#[case::another_site("https://evil.example/phish")]
#[case::a_longer_host("http://localhost.evil.example/phish")]
#[case::user_info("http://localhost@evil.example/phish")]
#[case::another_scheme("https://localhost/users/1")]
#[case::another_port("http://localhost:8080/users/1")]
#[case::protocol_relative("//evil.example/phish")]
#[case::backslashes("/\\evil.example/phish")]
#[tokio::test]
async fn redirects_back_home_from_other_sites(#[case] referer: &str) {
    let app = app(false, &Trace::default());

    app.post("/back")
        .header("referer", referer)
        .await
        .assert_redirect_to("/");
}

#[tokio::test]
async fn redirects_back_to_the_referer_middleware_set() {
    let app = app(false, &Trace::default());

    app.post("/back/previous")
        .header("referer", "/users/1")
        .await
        .assert_redirect_to("/users/2");
}

#[tokio::test]
async fn redirects_back_across_chained_global_middleware_and_tower_layers() {
    struct RedirectBack;

    impl Middleware for RedirectBack {
        async fn handle(&self, _request: Request, _next: Next) -> laravel::Result<Response> {
            Ok(Redirect::back().into_response())
        }
    }

    struct ClearReferer;

    impl Middleware for ClearReferer {
        async fn handle(&self, mut request: Request, next: Next) -> laravel::Result<Response> {
            request.headers_mut().remove("referer");
            Ok(next.run(request).await)
        }
    }

    let set_referer_layer = || {
        laravel::http::layer(axum::middleware::from_fn(
            |mut request: axum::extract::Request, next: axum::middleware::Next| async move {
                request
                    .headers_mut()
                    .insert("referer", laravel::http::HeaderValue::from_static("/users/3"));
                next.run(request).await
            },
        ))
    };

    let chained_global = Application::configure()
        .replace_env(Env::default())
        .with_middleware(|middleware, _| {
            middleware.append(PreviousPage).append(RedirectBack);
        })
        .with_routing(|routing, _| {
            routing.api(|route: &mut Router| {
                route.post("/back", || async { "ok" });
            });
        })
        .create();

    chained_global
        .post("/api/back")
        .header("referer", "/users/1")
        .await
        .assert_redirect_to("/users/2");

    let route_layer = Application::configure()
        .replace_env(Env::default())
        .with_routing(move |routing, _| {
            routing.api(move |route: &mut Router| {
                route
                    .post("/back", || async { Redirect::back() })
                    .middleware(set_referer_layer());
                route
                    .post("/back/cleared", || async { Redirect::back() })
                    .middleware(ClearReferer);
            });
        })
        .create();

    route_layer
        .post("/api/back")
        .header("referer", "/users/1")
        .await
        .assert_redirect_to("/users/3");

    route_layer
        .post("/api/back/cleared")
        .header("referer", "/users/1")
        .await
        .assert_redirect_to("/");

    let global_layer = Application::configure()
        .replace_env(Env::default())
        .with_middleware(move |middleware, _| {
            middleware.append(set_referer_layer());
        })
        .with_routing(|routing, _| {
            routing.api(|route: &mut Router| {
                route.post("/back", || async { Redirect::back() });
            });
        })
        .create();

    global_layer
        .post("/api/back")
        .header("referer", "/users/1")
        .await
        .assert_redirect_to("/users/3");

    let global_layer_before_middleware = Application::configure()
        .replace_env(Env::default())
        .with_middleware(move |middleware, _| {
            middleware.append(set_referer_layer()).append(RedirectBack);
        })
        .with_routing(|routing, _| {
            routing.api(|route: &mut Router| {
                route.post("/back", || async { "ok" });
            });
        })
        .create();

    global_layer_before_middleware
        .post("/api/back")
        .header("referer", "/users/1")
        .await
        .assert_redirect_to("/users/3");
}

#[tokio::test]
async fn redirects_back_home_without_a_referer() {
    let app = app(false, &Trace::default());

    app.post("/back").await.assert_redirect_to("/");
}

#[tokio::test]
async fn errors_hide_their_details_in_production() {
    let app = app(false, &Trace::default());

    app.get("/broken")
        .await
        .assert_internal_server_error()
        .assert_see("Server Error")
        .assert_dont_see("disk");
}

#[tokio::test]
async fn errors_show_their_details_in_debug_mode() {
    let app = app(true, &Trace::default());

    app.get("/broken")
        .await
        .assert_internal_server_error()
        .assert_see("the disk is full")
        .assert_see(type_name::<std::io::Error>());
    app.get("/broken")
        .header("accept", "application/json")
        .await
        .assert_json(json!({ "message": "the disk is full", "error": type_name::<std::io::Error>() }));
}

fn listed_routes(app: &Application) -> Vec<(String, String)> {
    app.routes()
        .iter()
        .map(|route| (route.methods.join("|"), route.uri.clone()))
        .collect()
}

#[rstest]
#[case::get_routes_list_head("GET|HEAD", "/users/{user}")]
#[case::redirects_list_any("ANY", "/old")]
#[case::api_routes_list_their_prefix("GET|HEAD", "/api/status")]
fn lists_routes(#[case] methods: &str, #[case] uri: &str) {
    let app = app(false, &Trace::default());

    assert!(listed_routes(&app).contains(&(methods.to_owned(), uri.to_owned())));
}

#[test]
fn finds_the_routes_of_a_handler() {
    let app = app(false, &Trace::default());
    let uris: Vec<_> = app.routes().handled_by(home).map(|route| route.uri.as_str()).collect();

    assert_eq!(uris, ["/", "/admin/open"]);
}

#[test]
#[should_panic(expected = "uses `PURGE`, which the router doesn't support")]
fn unroutable_methods_are_rejected() {
    Application::configure()
        .replace_env(Env::default())
        .with_routing(|routing, _| {
            routing.web(|route: &mut Router| {
                route.on(&[Method::GET, Method::from_bytes(b"PURGE").unwrap()], "/cache", home);
            });
        })
        .create();
}

#[test]
#[should_panic(expected = "has no HTTP methods")]
fn routes_without_methods_are_rejected() {
    Application::configure()
        .replace_env(Env::default())
        .with_routing(|routing, _| {
            routing.web(|route: &mut Router| {
                route.on(&[], "/nothing", home);
            });
        })
        .create();
}

#[test]
fn duplicate_routes_are_rejected() {
    let error = Application::configure()
        .replace_env(Env::default())
        .with_routing(|routing, _| {
            routing.web(|route: &mut Router| {
                route.get("/", home);
                route.get("/", home);
            });
        })
        .try_create()
        .expect_err("creating the application should fail");

    let StartupError::Routes(problems) = error else {
        panic!("expected invalid routes, got {error:?}");
    };
    assert!(problems[0].starts_with("`GET /` is registered twice"), "{problems:?}");
}

#[test]
#[should_panic(expected = "can't be registered")]
fn conflicting_routes_are_rejected() {
    Application::configure()
        .replace_env(Env::default())
        .with_routing(|routing, _| {
            routing.web(|route: &mut Router| {
                route.get("/users/{id}", home);
                route.get("/users/{name}", home);
            });
        })
        .create();
}

#[tokio::test]
async fn middleware_groups_are_values() {
    let trace = Trace::default();
    let group = MiddlewareGroup::new()
        .with(trace.layer("first"))
        .with(trace.layer("second"));

    let app = Application::configure()
        .replace_env(Env::default())
        .with_routing(move |routing, _| {
            routing.routes(move |route: &mut Router| {
                route.get("/", home).middleware(group);
            });
        })
        .create();

    app.get("/").await.assert_ok();
    assert_eq!(trace.take(), ["first (/)", "second (/)"]);
}

struct Billing;

fn configured() -> Application {
    Application::configure()
        .replace_env(Env::default())
        .with_config(|config, _| {
            config.app.debug = true;
        })
        .with_routing(|routing, _| {
            routing.routes(|route| {
                route.get("/missing", |_: Section<Billing>| async { "unreachable" });
            });
        })
        .create()
}

#[tokio::test]
async fn missing_config_sections_are_server_errors() {
    configured()
        .get("/missing")
        .header("accept", "application/json")
        .await
        .assert_internal_server_error()
        .assert_see("isn't set");
}

#[tokio::test]
async fn created_and_no_content_respond_with_their_statuses() {
    use laravel::http::{Created, IntoResponse, NoContent, header};

    let app = Application::configure()
        .replace_env(Env::default())
        .with_routing(|routing, _| {
            routing.routes(|route| {
                route.post("/users", || async {
                    Created(json!({ "id": 7 })).with_header(header::LOCATION, "/users/7")
                });
                route.delete("/users/{user}", || async { NoContent });
            });
        })
        .create();

    app.post("/users")
        .await
        .assert_created()
        .assert_header("location", "/users/7")
        .assert_header("content-type", "application/json")
        .assert_json(json!({ "id": 7 }));
    let deleted = app.delete("/users/7").await;
    deleted.assert_no_content().assert_header_missing("content-type");
    assert_eq!(deleted.text(), "");
}

#[tokio::test]
async fn tuples_wrap_an_application_response_type() {
    struct Report(&'static str);

    impl IntoResponse for Report {
        fn into_response(self) -> Response {
            Json(json!({ "report": self.0 })).into_response()
        }
    }

    let app = Application::configure()
        .replace_env(Env::default())
        .with_routing(|routing, _| {
            routing.routes(|route| {
                route.post("/reports", || async {
                    (StatusCode::ACCEPTED, [("x-report", "monthly")], Report("monthly"))
                });
            });
        })
        .create();

    app.post("/reports")
        .await
        .assert_status(202)
        .assert_header("x-report", "monthly")
        .assert_json(json!({ "report": "monthly" }));
}

#[derive(Debug, serde::Deserialize, serde::Serialize, laravel::validation::Validate)]
struct NewPost {
    title: String,
}

fn json_app() -> Application {
    Application::configure()
        .replace_env(Env::default())
        .with_routing(|routing, _| {
            routing.api(|route: &mut Router| {
                route.post("/posts", |Json(post): Json<NewPost>| async move { Json(post) });
                route
                    .post("/tiny", |Json(post): Json<NewPost>| async move { Json(post) })
                    .middleware(laravel::http::middleware::LimitBody::bytes(8));
                route.get("/grid", || async {
                    Json(std::collections::HashMap::from([((1, 2), "a")]))
                });
            });
        })
        .create()
}

#[tokio::test]
async fn json_bodies_deserialize_and_respond_as_json() {
    json_app()
        .post("/api/posts")
        .json(json!({ "title": "Hello" }))
        .await
        .assert_ok()
        .assert_header("content-type", "application/json")
        .assert_exact_json(json!({ "title": "Hello" }));
}

#[tokio::test]
async fn json_that_doesnt_fit_names_the_field() {
    json_app()
        .post("/api/posts")
        .json(json!({}))
        .await
        .assert_unprocessable()
        .assert_json(json!({
            "message": "The title field is required.",
            "errors": { "title": ["The title field is required."] },
        }));
}

#[tokio::test]
async fn malformed_json_is_a_bad_request() {
    json_app()
        .post("/api/posts")
        .header("content-type", "application/json")
        .body("{not json")
        .await
        .assert_status(400)
        .assert_header("content-type", "application/json");
}

#[tokio::test]
async fn bodies_that_arent_json_are_unsupported() {
    json_app()
        .post("/api/posts")
        .form([("title", "Hello")])
        .await
        .assert_status(415)
        .assert_header("content-type", "application/json");
}

#[tokio::test]
async fn json_over_the_body_limit_is_too_large() {
    json_app()
        .post("/api/tiny")
        .json(json!({ "title": "far too long for eight bytes" }))
        .await
        .assert_status(413)
        .assert_header("content-type", "application/json");
}

#[tokio::test]
async fn json_key_budget_scales_with_limit_body() {
    use laravel::http::middleware::LimitBody;

    let app = Application::configure()
        .replace_env(Env::default())
        .with_routing(|routing, _| {
            routing.api(|route: &mut Router| {
                let echo =
                    |Json(payload): Json<serde_json::Value>| async move { payload.to_string().len().to_string() };
                route.post("/default", echo);
                route.post("/large", echo).middleware(LimitBody::megabytes(10));
                route.post("/unlimited", echo).middleware(LimitBody::none());
                route.post("/tight", echo).middleware(LimitBody::bytes(64 * 1024));
            });
        })
        .create();

    let under_a_long_key = |key_len: usize, items: usize| {
        let mut body = serde_json::Map::new();
        body.insert("k".repeat(key_len), json!(vec![0; items]));
        serde_json::Value::Object(body)
    };

    // The default `LimitBody` (2 MB) caps cumulative JSON key bytes at 20 MB...
    app.post("/api/default")
        .json(under_a_long_key(64 * 1024, 320))
        .await
        .assert_status(413)
        .assert_header("content-type", "application/json")
        .assert_json(json!({ "message": "The POST data is too large." }));
    app.post("/api/default")
        .json(under_a_long_key(64 * 1024, 300))
        .await
        .assert_ok();

    // Raising or removing `LimitBody` scales or removes the JSON key budget...
    app.post("/api/large")
        .json(under_a_long_key(64 * 1024, 320))
        .await
        .assert_ok();
    app.post("/api/unlimited")
        .json(under_a_long_key(64 * 1024, 320))
        .await
        .assert_ok();

    // Lowering `LimitBody` tightens the JSON key budget (64 KB -> 640 KB keys)...
    app.post("/api/tight")
        .json(under_a_long_key(16 * 1024, 50))
        .await
        .assert_status(413)
        .assert_json(json!({ "message": "The POST data is too large." }));
    app.post("/api/tight")
        .json(under_a_long_key(16 * 1024, 30))
        .await
        .assert_ok();

    // These bodies fit under `LimitBody`, but their non-empty containers exceed the key budget...
    for (item, count) in [(r#"{"":0}"#, 45_000), ("[0]", 170_000)] {
        let body = format!(r#"{{"d":[{}]}}"#, vec![item; count].join(","));
        app.post("/api/default")
            .header("content-type", "application/json")
            .body(body)
            .await
            .assert_status(413)
            .assert_json(json!({ "message": "The POST data is too large." }));
    }
}

struct InjectTitle;

impl Middleware for InjectTitle {
    async fn handle(&self, mut request: Request, next: Next) -> laravel::Result<Response> {
        request.transform_input(|map| {
            map.insert("title".into(), json!("injected"));
        });

        Ok(next.run(request).await)
    }
}

#[tokio::test]
async fn lazy_json_input_validates_syntax_respects_object_transforms_and_tiny_limits() {
    use laravel::http::middleware::LimitBody;

    #[derive(serde::Deserialize, laravel::validation::Validate)]
    struct Payload {
        title: String,
    }

    let app = Application::configure()
        .replace_env(Env::default())
        .with_routing(|routing, _| {
            routing.api(|route: &mut Router| {
                route
                    .post("/tiny", |Json(body): Json<serde_json::Value>| async move {
                        body.to_string()
                    })
                    .middleware(LimitBody::bytes(4));
                route.post("/raw", |request: Request| async move {
                    request.content().map_or(0, bytes::Bytes::len).to_string()
                });
                route
                    .post(
                        "/transformed",
                        |Json(payload): Json<Payload>| async move { payload.title },
                    )
                    .middleware(InjectTitle);
            });
        })
        .create();

    app.post("/api/tiny")
        .header("content-type", "application/json")
        .body("{}")
        .await
        .assert_ok()
        .assert_see("{}");

    app.post("/api/raw")
        .header("content-type", "application/json")
        .body("{not json")
        .await
        .assert_status(400);

    app.post("/api/transformed")
        .header("content-type", "application/json")
        .body(" \n\t{}")
        .await
        .assert_ok()
        .assert_see("injected");
}

#[tokio::test]
async fn lazy_form_input_spoofs_by_the_last_method_field_and_respects_object_transforms() {
    #[derive(serde::Deserialize, laravel::validation::Validate)]
    struct Payload {
        title: String,
        tags: Vec<String>,
    }

    static BUILT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    struct CountBuilds;

    impl Middleware for CountBuilds {
        async fn handle(&self, mut request: Request, next: Next) -> laravel::Result<Response> {
            request.transform_input(|_| {
                BUILT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            });
            Ok(next.run(request).await)
        }
    }

    let app = Application::configure()
        .replace_env(Env::default())
        .with_routing(|routing, _| {
            routing.api(|route: &mut Router| {
                route.post("/posts", || async { "posted" });
                route.post("/unread", || async { "unread" }).middleware(CountBuilds);
                route.put("/posts", || async { "put" });
                route
                    .post("/transformed", |request: Request| async move {
                        let payload: Payload = request.parse()?;
                        Ok::<_, laravel::Error>(format!("{} {}", payload.title, payload.tags.join(",")))
                    })
                    .middleware(InjectTitle);
            });
        })
        .create();

    // `_method` is read from the form's fields as the parsed input would hold it...
    for (body, expected) in [
        ("_method=PUT", "put"),
        ("_method=PATCH&_method=PUT", "put"),
        ("_method[x]=1&_method=PUT", "put"),
        ("_method=PUT&_method[x]=1", "posted"),
        ("_method=PUT&_method[]=1", "posted"),
        ("_method[=PUT", "put"),
        ("_methods=PUT", "posted"),
    ] {
        app.post("/api/posts")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(body)
            .await
            .assert_ok()
            .assert_see(expected);
    }

    app.post("/api/transformed")
        .form([("title", "sent"), ("tags[]", "a"), ("tags[]", "b")])
        .await
        .assert_ok()
        .assert_see("injected a,b");

    app.post("/api/unread")
        .form([("title", "sent"), ("tags[]", "a")])
        .await
        .assert_ok()
        .assert_see("unread");
    assert_eq!(BUILT.load(std::sync::atomic::Ordering::SeqCst), 0);
}

#[tokio::test]
async fn validation_and_decoding_cap_accumulated_error_bytes() {
    use std::collections::HashMap;

    #[derive(serde::Deserialize, laravel::validation::Validate)]
    struct Group {
        #[validate(each(min_value(10)))]
        items: Vec<i64>,
    }

    #[derive(serde::Deserialize, laravel::validation::Validate)]
    #[validate(anyone)]
    struct Batch {
        groups: HashMap<String, Group>,
    }

    let app = Application::configure()
        .replace_env(Env::default())
        .with_routing(|routing, _| {
            routing.api(|route: &mut Router| {
                route.post(
                    "/batch",
                    |laravel::validation::Valid(batch): laravel::validation::Valid<Batch>| async move {
                        batch.groups.len().to_string()
                    },
                );
            });
        })
        .create();

    let long_key = "k".repeat(64 * 1024);

    // 300 decode failures under a 64 KB key (~66 KB body, under the 20 MB key cap) would...
    // produce ~39 MB of JSON errors without an error-byte budget...
    let bad_decode = json!({
        "groups": {
            &long_key: { "items": vec!["not-a-number"; 300] },
        }
    });
    let decode_response = app.post("/api/batch").json(bad_decode).await;
    decode_response.assert_unprocessable();
    let decode_body = decode_response.text();
    assert!(
        decode_body.len() < 512 * 1024,
        "422 decode response should be bounded, got {} bytes",
        decode_body.len()
    );
    let decode_json = decode_response.json();
    let decode_errors = decode_json["errors"].as_object().unwrap();
    assert!(!decode_errors.is_empty());
    assert!(decode_errors.len() < 10);

    // 300 rule failures under a 64 KB key are bounded the same way...
    let bad_rules = json!({
        "groups": {
            &long_key: { "items": vec![1; 300] },
        }
    });
    let rule_response = app.post("/api/batch").json(bad_rules).await;
    rule_response.assert_unprocessable();
    let rule_body = rule_response.text();
    assert!(
        rule_body.len() < 512 * 1024,
        "422 validation response should be bounded, got {} bytes",
        rule_body.len()
    );
    let rule_json = rule_response.json();
    let rule_errors = rule_json["errors"].as_object().unwrap();
    assert!(!rule_errors.is_empty());
    assert!(rule_errors.len() < 10);

    let valid_batch = json!({
        "groups": {
            &long_key: { "items": vec![10; 300] },
        }
    });
    app.post("/api/batch").json(valid_batch).await.assert_ok();
}

#[tokio::test]
async fn json_that_cant_be_serialized_is_a_reported_failure() {
    json_app()
        .get("/api/grid")
        .await
        .assert_internal_server_error()
        .assert_reported::<serde_json::Error>()
        .assert_json(json!({ "message": "Server Error" }));
}

#[tokio::test]
async fn the_timeout_closest_to_the_route_wins() {
    use laravel::http::middleware::{TimedOut, Timeout};
    use std::time::Duration;

    let slow = || async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        "done"
    };
    let app = Application::configure()
        .replace_env(Env::default())
        .with_routing(move |routing, _| {
            routing.routes(move |route: &mut Router| {
                route.get("/global", slow);
                route
                    .get("/route", slow)
                    .middleware(Timeout::after(Duration::from_secs(5)));
            });
            routing.api(move |route: &mut Router| {
                route.get("/group", slow);
                route
                    .get("/group-route", slow)
                    .middleware(Timeout::after(Duration::from_millis(50)));
            });
        })
        .with_middleware(|middleware, _| {
            middleware.append(Timeout::after(Duration::from_millis(50)));
            middleware.api(|group| {
                group.append(Timeout::after(Duration::from_secs(5)));
            });
        })
        .create();

    app.get("/global")
        .await
        .assert_status(503)
        .assert_reported::<TimedOut>();
    app.get("/route").await.assert_ok().assert_see("done");
    app.get("/api/group").await.assert_ok().assert_see("done");
    app.get("/api/group-route").await.assert_status(503);
}

#[tokio::test]
async fn route_and_redirect_macros_support_zero_positional_and_named_parameters() {
    use laravel::prelude::{redirect, route};

    async fn index() -> &'static str {
        "index"
    }

    async fn show(Params(id): Params<u64>) -> String {
        format!("post:{id}")
    }

    async fn comment(Params((post, comment)): Params<(u64, u64)>) -> String {
        format!("post:{post}:comment:{comment}")
    }

    let app = Application::configure()
        .replace_env(Env::default())
        .with_routing(|routing, _| {
            routing.routes(|r: &mut Router| {
                r.get("/posts", index);
                r.get("/posts/{post}", show);
                r.get("/posts/{post}/comments/{comment}", comment);
                r.post("/go/index", || async { redirect!(index) });
                r.post("/go/post", || async { redirect!(show, 42).with_fragment("top") });
                r.post("/go/comment", || async { redirect!(comment, 42, 7) });
                r.post("/go/named", || async {
                    redirect!(show, post = 42, tab = "comments", "utm-source" = "news")
                });
                r.post("/go/raw-ident", || async { redirect!(index, r#type = "featured",) });
            });
        })
        .create();

    app.scope(async || {
        assert_eq!(route!(index)?, "http://localhost/posts");
        assert_eq!(route!(index,)?, "http://localhost/posts");
        assert_eq!(route!(show, 42)?, "http://localhost/posts/42");
        assert_eq!(route!(comment, 42, 7)?, "http://localhost/posts/42/comments/7");
        assert_eq!(
            route!(show, post = 42, tab = "comments", "utm-source" = "news")?,
            "http://localhost/posts/42?tab=comments&utm-source=news"
        );
        assert_eq!(
            route!(index, page = 2, r#type = "draft")?,
            "http://localhost/posts?page=2&type=draft"
        );

        app.get(route!(show, 42)?).await.assert_ok().assert_see("post:42");
        app.post("/go/index").await.assert_redirect_to(route!(index)?);
        app.post("/go/post")
            .await
            .assert_redirect_to(format!("{}#top", route!(show, 42)?));
        app.post("/go/comment")
            .await
            .assert_redirect_to(route!(comment, 42, 7)?);
        app.post("/go/named").await.assert_redirect_to(route!(
            show,
            post = 42,
            tab = "comments",
            "utm-source" = "news"
        )?);
        app.post("/go/raw-ident")
            .await
            .assert_redirect_to(route!(index, r#type = "featured")?);

        Ok::<_, laravel::Error>(())
    })
    .await
    .unwrap();
}
