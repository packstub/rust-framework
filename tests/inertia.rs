#![cfg(feature = "inertia")]

use laravel::Application;
use laravel::broadcast::{Broadcast, Channel};
use laravel::config::Env;
use laravel::config::session::Driver;
use laravel::crypt::{Cipher, Encrypter};
use laravel::foundation::ApplicationBuilder;
use laravel::http::{IntoResponse, Request};
use laravel::inertia::{self, HttpResponse, Inertia, Page, Props, ValidationErrors, props};
use laravel::routing::Router;
use laravel::testing::MakesHttpRequests;

use crate::support::{TempDir, received_cookie};

struct HandleInertiaRequests;

impl inertia::Middleware for HandleInertiaRequests {
    fn version(&self) -> Option<String> {
        Some("1".to_owned())
    }

    async fn share(&self, request: &Request) -> laravel::Result<Props> {
        let session = request.session()?;

        Ok(props! {
            "appName" => laravel::config().app.name.clone(),
            "path" => request.path().to_owned(),
            "status" => session.get::<String>("status"),
            "message" => session.get::<String>("message"),
        })
    }

    fn error_page(&self) -> Option<&str> {
        Some("Error")
    }
}

async fn home(inertia: Inertia) -> Page {
    inertia.render("Home", props! { "greeting" => "Hello" })
}

async fn store(inertia: Inertia) -> HttpResponse {
    inertia.flash("toast", "Saved!");
    inertia.back_with_errors(ValidationErrors::new().with("name", "Required."))
}

fn devtools_app() -> ApplicationBuilder {
    struct DevToolsPage;

    impl inertia::Middleware for DevToolsPage {
        fn root_view(&self, page: &inertia::RootPage<'_>) -> laravel::Result<laravel::view::Html> {
            Ok(page.body())
        }
    }

    Application::configure()
        .replace_env(Env::default())
        .with_config(|config, _| {
            config.app.key = Some(Encrypter::generate_key(Cipher::Aes256Cbc));
            config.session.driver = Driver::Memory;
        })
        .with_routing(|routing, _| {
            routing.web(|route| {
                route.get("/settings", || async {
                    inertia::render("Settings", props! { "name" => "Avery", "api_token" => "private-value" })
                });
            });
        })
        .with_middleware(|middleware, _| {
            middleware.global.append(test_peer);
            middleware.web(|web| {
                web.append(inertia::middleware(DevToolsPage));
            });
        })
}

#[tokio::test]
async fn devtools_records_only_local_opt_in() {
    use laravel::config::app::Environment::{Local, Production};

    const ID: &str = "x-inertia-devtools-id";

    for (environment, enabled) in [(Local, true), (Local, false), (Production, true)] {
        let records = environment == Local && enabled;
        let app = devtools_app()
            .with_config(move |config, _| {
                config.app.env = environment;
                config.inertia.devtools = enabled;
            })
            .create();

        let initial = app.get("/settings").header("host", "localhost").await;
        initial.assert_ok();
        if !records {
            initial
                .assert_header_missing(ID)
                .assert_dont_see("data-inertia-devtools-id");
            continue;
        }
        let id = initial.header(ID).expect("recorder ID");
        initial.assert_see(&format!(r#"data-inertia-devtools-id type="application/json">"{id}""#));
        let path = format!("/_inertia/devtools/entries/{id}");
        let entry = app.get(&path).header("host", "localhost").await;
        entry
            .assert_ok()
            .assert_header_missing(ID)
            .assert_dont_see("private-value");
        let json = entry.json();
        assert_eq!(json["__meta"]["component"], "Settings");
        assert_eq!(json["propValues"]["name"], "Avery");
        assert_eq!(json["propValues"]["api_token"], "[REDACTED]");
        app.get(&path)
            .header("host", "localhost")
            .header("x-test-remote", "true")
            .await
            .assert_not_found();
    }
}

#[tokio::test]
async fn devtools_records_listed_hosts_from_any_address() {
    let app = devtools_app()
        .with_config(|config, _| {
            config.app.env = laravel::config::app::Environment::Local;
            config.inertia.devtools = true;
            config.inertia.devtools_hosts = vec!["*.tunnel.test".to_owned()];
        })
        .create();

    let listed = app
        .get("/settings")
        .header("host", "dev.tunnel.test")
        .header("x-test-remote", "true")
        .await;
    let id = listed.header("x-inertia-devtools-id").expect("recorder ID");
    let entry = app
        .get(format!("/_inertia/devtools/entries/{id}"))
        .header("host", "dev.tunnel.test")
        .header("x-test-remote", "true")
        .await;
    assert_eq!(entry.assert_ok().json()["__meta"]["component"], "Settings");

    app.get("/settings")
        .header("host", "tunnel.test.example")
        .header("x-test-remote", "true")
        .await
        .assert_header_missing("x-inertia-devtools-id");
}

#[laravel::http::middleware]
async fn test_peer(mut request: Request, next: laravel::http::Next) -> laravel::Result<laravel::http::Response> {
    let peer: std::net::SocketAddr = if request.header("x-test-remote").is_some() {
        "192.0.2.4:10000"
    } else {
        "127.0.0.1:10000"
    }
    .parse()
    .unwrap();
    request.extensions_mut().insert(axum::extract::ConnectInfo(peer));
    Ok(next.run(request).await)
}

fn app() -> Application {
    Application::configure()
        .replace_env(Env::default())
        .with_config(|config, _| {
            config.app.name = "Test".to_owned();
            config.app.key = Some(Encrypter::generate_key(Cipher::Aes256Cbc));
            config.session.driver = Driver::Memory;
            config.session.cookie = "test_session".to_owned();
        })
        .with_routing(|routing, _| {
            routing.web(|route: &mut Router| {
                route.get("/", home);
                route.post("/", store);
                route.inertia("/about", "About");
                route.get("/headed", |inertia: Inertia| async move {
                    inertia
                        .render("Home", props! { "greeting" => "Hello" })
                        .with_header("x-page", "home")
                        .encrypt_history(true)
                });
                route.get("/cookies", |inertia: Inertia| async move {
                    inertia
                        .render("Home", props! { "greeting" => "Hello" })
                        .with_cookie(("theme", "dark"))
                        .without_cookie("tour")
                });
                route.get("/theme", |request: Request| async move {
                    request.cookie("theme").unwrap_or_default()
                });
                route.get("/admin", || async {
                    Err::<(), _>(laravel::abort_with(403, "Admins only."))
                });
                route.get("/invoices/42", || async {
                    Err::<(), _>(laravel::abort(404).context("loading invoice 42 for tenant acme"))
                });
                route.get("/stats/missing", |inertia: Inertia| async move {
                    let stats = inertia::try_lazy(|| async { Err::<u32, _>(laravel::abort(404)) });

                    inertia.render("Stats", props! { "stats" => stats })
                });
                route.get("/explode", || async {
                    panic!("the handler failed");
                    #[expect(unreachable_code, reason = "the handler's response type")]
                    "unreachable"
                });
                route.get("/stats/declined/directly", |inertia: Inertia| async move {
                    let stats = inertia::try_lazy(async || Err::<u32, _>(CardDeclined { code: "expired_card" }));

                    inertia.render("Stats", props! { "stats" => stats })
                });
                route.get("/stats/declined", |inertia: Inertia| async move {
                    inertia.render("Stats", props! { "stats" => inertia::try_lazy(charge) })
                });
                route.get("/helpers/render", || async {
                    inertia::render("Home", props! { "greeting" => "Hi" })
                });
                route.get("/helpers/empty", || async { inertia::render("Empty", ()) });
                route.get("/helpers/share-and-encrypt", || async {
                    inertia::share("section", "billing")?;
                    inertia::encrypt_history(true)?;

                    Ok::<_, laravel::Error>(inertia::render(
                        "Billing",
                        props! {
                            coupon => if false {
                                inertia::once(async || "SAVE10").fresh_if(true)
                            } else {
                                inertia::null()
                            },
                        },
                    ))
                });
                route.post("/helpers/clear-and-preserve", || async {
                    inertia::clear_history()?;
                    inertia::preserve_fragment()?;

                    Ok::<_, laravel::Error>(laravel::http::Redirect::to("/"))
                });
                route.post("/helpers/flash", || async {
                    inertia::flash("toast", "Saved with a helper!")?;
                    Ok::<_, laravel::Error>(laravel::http::Redirect::back())
                });
                route.post("/helpers/flash/unserializable", || async {
                    let positions = std::collections::HashMap::from([((1, 2), "a")]);
                    inertia::flash("positions", positions)?;
                    Ok::<_, laravel::Error>(laravel::http::Redirect::back())
                });
                route.post("/profile", || async {
                    laravel::http::Redirect::to("/status").with("status", "Profile saved!")
                });
                route.post("/admin/request", || async {
                    laravel::http::Redirect::to("/admin")
                        .with("status", "Request sent.")
                        .with("message", "An admin will review it.")
                });
                route.post("/comments", || async {
                    laravel::http::Redirect::to("/status#comments").with("status", "Comment added!")
                });
                route.get("/status", |inertia: Inertia, request: Request| async move {
                    let status = request.session()?.get::<String>("status");
                    Ok::<_, laravel::Error>(inertia.render("Status", props! { "status" => status }))
                });
                route.get("/posts/1", |inertia: Inertia, request: Request| async move {
                    let session = request.session()?;
                    let visits = session.get::<u32>("visits").unwrap_or_default() + 1;
                    session.put("visits", visits);

                    Ok::<_, laravel::Error>(inertia.render(
                        "Posts/Show",
                        props! {
                            "title" => "Hello",
                            "visits" => visits,
                            "team" => request.header("x-team").map(str::to_owned),
                            "reviews" => inertia::optional(|| async { ["Great"] }),
                        },
                    ))
                });
                route.get("/posts/2", |inertia: Inertia, request: Request| async move {
                    if request.header("x-inertia-partial-component").is_some() {
                        return "Moved".into_response();
                    }
                    inertia.render("Posts/Show", Props::new()).into_response()
                });
                route.get("/helpers/location", || async {
                    inertia::location("https://example.com/pay")
                });
                route.post("/drafts", |inertia: Inertia| async move {
                    inertia
                        .flash("toast", "Draft not saved.")
                        .with_errors(ValidationErrors::new().with("title", "Required."))
                        .clear_history();
                    laravel::http::Json(serde_json::json!({ "saved": false }))
                });
                route.get("/home", || async { laravel::http::Redirect::to("/") });
                route
                    .get("/plain/inner", || async { "plain" })
                    .without_middleware::<HandleInertiaRequests>();
                route
                    .get("/plain/adapter", || async { "plain" })
                    .without_middleware::<inertia::Adapter<HandleInertiaRequests>>();
            });
            routing.api(|route: &mut Router| {
                route.get("/helpers/render", || async { inertia::render("Home", Props::new()) });
                route.post("/helpers/clear", || async {
                    inertia::clear_history()?;
                    Ok::<_, laravel::Error>("ok")
                });
                route.post("/helpers/encrypt", || async {
                    inertia::encrypt_history(true)?;
                    Ok::<_, laravel::Error>("ok")
                });
                route.post("/helpers/preserve", || async {
                    inertia::preserve_fragment()?;
                    Ok::<_, laravel::Error>("ok")
                });
                route.post("/helpers/share", || async {
                    inertia::share("section", "billing")?;
                    Ok::<_, laravel::Error>("ok")
                });
            });
        })
        .with_middleware(|middleware, _| {
            middleware.web(|web| {
                web.append(inertia::middleware(HandleInertiaRequests))
                    .append(subscribers_only);
            });
        })
        .create()
}

#[laravel::http::middleware]
async fn subscribers_only(request: Request, next: laravel::http::Next) -> laravel::Result<laravel::http::Response> {
    laravel::abort_if(request.header("x-unsubscribed").is_some(), 403)?;

    Ok(next.run(request).await)
}

#[tokio::test]
async fn renders_pages_with_shared_props() {
    let response = app()
        .get("/")
        .header("x-inertia", "true")
        .header("x-inertia-version", "1")
        .await;

    response
        .assert_ok()
        .assert_header("x-inertia", "true")
        .assert_inertia()
        .component("Home")
        .equals("greeting", "Hello")
        .equals("appName", "Test")
        .equals("path", "/");
}

#[tokio::test]
async fn inertia_routes_render_a_page_with_only_the_shared_props() {
    let app = app();

    app.get("/about")
        .header("x-inertia", "true")
        .header("x-inertia-version", "1")
        .await
        .assert_ok()
        .assert_inertia()
        .component("About")
        .equals("appName", "Test")
        .equals("path", "/about")
        .missing("greeting");
    app.post("/about").await.assert_method_not_allowed();

    use laravel::testing::MakesConsoleRequests;
    app.command("route:list")
        .await
        .assert_successful()
        .assert_output_contains("inertia About");
}

#[tokio::test]
async fn outdated_assets_reload_the_page() {
    app()
        .get("/")
        .header("x-inertia", "true")
        .header("x-inertia-version", "old")
        .await
        .assert_status(409)
        .assert_header("x-inertia-location", "http://localhost/");
}

#[tokio::test]
async fn routes_leave_out_inertias_middleware_by_its_type_or_the_adapters() {
    let app = app();

    for uri in ["/plain/inner", "/plain/adapter"] {
        app.get(uri)
            .header("x-inertia", "true")
            .header("x-inertia-version", "old")
            .await
            .assert_ok()
            .assert_header_missing("x-inertia")
            .assert_see("plain");
    }
}

#[tokio::test]
async fn session_flash_data_survives_an_outdated_assets_reload() {
    let app = app();
    let saved = app.post("/profile").header("x-inertia", "true").await;
    let reload = app
        .get("/status")
        .header("x-inertia", "true")
        .header("x-inertia-version", "old")
        .with_cookies_from(&saved)
        .await;
    reload.assert_status(409);

    app.get("/status")
        .header("x-inertia", "true")
        .header("x-inertia-version", "1")
        .with_cookies_from(&reload)
        .await
        .assert_inertia()
        .equals("status", "Profile saved!");
}

#[tokio::test]
async fn session_flash_data_survives_a_redirect_to_a_fragment() {
    let app = app();
    let saved = app.post("/comments").header("x-inertia", "true").await;
    saved
        .assert_status(409)
        .assert_header("x-inertia-redirect", "/status#comments");

    app.get("/status")
        .header("x-inertia", "true")
        .header("x-inertia-version", "1")
        .with_cookies_from(&saved)
        .await
        .assert_inertia()
        .equals("status", "Comment added!");
}

#[tokio::test]
async fn session_flash_data_is_not_kept_by_a_redirect_away_from_the_app() {
    let app = app();
    let saved = app.post("/profile").header("x-inertia", "true").await;
    let away = app
        .get("/helpers/location")
        .header("x-inertia", "true")
        .header("x-inertia-version", "1")
        .with_cookies_from(&saved)
        .await;
    away.assert_status(409);

    app.get("/status")
        .header("x-inertia", "true")
        .header("x-inertia-version", "1")
        .with_cookies_from(&away)
        .await
        .assert_inertia()
        .equals("status", serde_json::Value::Null);
}

async fn visit(app: &Application, path: &str, after: &laravel::testing::TestResponse) -> inertia::AssertablePage {
    app.get(path)
        .header("x-inertia", "true")
        .header("x-inertia-version", "1")
        .with_cookies_from(after)
        .await
        .assert_inertia()
}

#[tokio::test]
async fn data_for_the_next_page_reaches_it_after_a_response_without_a_page() {
    let app = app();
    let saved = app.post("/drafts").await;
    saved.assert_ok();

    let page = visit(&app, "/", &saved).await;
    page.flash("toast", "Draft not saved.")
        .equals("errors", serde_json::json!({ "title": "Required." }));
    assert!(page.page().clear_history);
}

#[tokio::test]
async fn flash_data_and_errors_without_a_page_last_one_more_request() {
    let app = app();
    let saved = app.post("/drafts").await;
    let unrelated = app.get("/theme").with_cookies_from(&saved).await;
    unrelated.assert_ok();

    let page = visit(&app, "/", &unrelated).await;
    page.missing_flash("toast").equals("errors", serde_json::json!({}));
    assert!(page.page().clear_history, "history flags wait for the next page");
}

#[tokio::test]
async fn redirects_keep_flash_data_but_not_errors_for_the_page_they_lead_to() {
    let app = app();
    let saved = app.post("/drafts").await;
    let redirected = app
        .get("/home")
        .header("x-inertia", "true")
        .header("x-inertia-version", "1")
        .with_cookies_from(&saved)
        .await;
    redirected.assert_redirect_to("/");

    visit(&app, "/", &redirected)
        .await
        .flash("toast", "Draft not saved.")
        .equals("errors", serde_json::json!({}));
}

#[tokio::test]
async fn flash_data_and_errors_survive_an_outdated_assets_reload() {
    let app = app();
    let saved = app.post("/drafts").await;
    let reload = app
        .get("/")
        .header("x-inertia", "true")
        .header("x-inertia-version", "old")
        .with_cookies_from(&saved)
        .await;
    reload.assert_status(409);

    visit(&app, "/", &reload)
        .await
        .flash("toast", "Draft not saved.")
        .equals("errors", serde_json::json!({ "title": "Required." }));
}

#[tokio::test]
async fn redirects_back_ignore_referers_from_other_sites() {
    let app = app();

    app.post("/")
        .header("referer", "https://evil.example/phish")
        .await
        .assert_redirect_to("/");

    let visited = app.get("/about").await;
    app.post("/")
        .header("referer", "https://evil.example/phish")
        .with_cookies_from(&visited)
        .await
        .assert_redirect_to("/about");
}

#[tokio::test]
async fn failed_submissions_redirect_back_with_flash_data_and_errors() {
    let app = app();
    let response = app.post("/").header("x-inertia", "true").header("referer", "/").await;
    response.assert_redirect_to("/");

    app.get("/")
        .header("x-inertia", "true")
        .header("x-inertia-version", "1")
        .with_cookies_from(&response)
        .await
        .assert_inertia()
        .equals("errors", serde_json::json!({ "name": "Required." }))
        .flash("toast", "Saved!");
}

#[tokio::test]
async fn shared_props_named_status_and_message_keep_their_values_on_the_error_page() {
    let app = app();
    let requested = app.post("/admin/request").header("x-inertia", "true").await;

    app.get("/admin")
        .header("x-inertia", "true")
        .header("x-inertia-version", "1")
        .with_cookies_from(&requested)
        .await
        .assert_status(403)
        .assert_inertia()
        .component("Error")
        .equals("error", serde_json::json!({ "status": 403, "message": "Admins only." }))
        .equals("status", "Request sent.")
        .equals("message", "An admin will review it.");
}

#[tokio::test]
async fn errors_from_web_group_middleware_render_as_the_error_page() {
    app()
        .get("/")
        .header("x-inertia", "true")
        .header("x-inertia-version", "1")
        .header("x-unsubscribed", "1")
        .await
        .assert_forbidden()
        .assert_inertia()
        .component("Error")
        .equals("error.status", 403)
        .equals("appName", "Test");
}

#[tokio::test]
async fn the_error_page_leaves_out_the_errors_context() {
    app()
        .get("/invoices/42")
        .header("x-inertia", "true")
        .header("x-inertia-version", "1")
        .await
        .assert_not_found()
        .assert_inertia()
        .component("Error")
        .equals("error.message", "Not Found");
}

#[cfg(feature = "database")]
#[tokio::test]
async fn the_error_page_shows_a_missing_models_status() {
    let app = |debug: &str| {
        Application::configure()
            .replace_env(Env::from_iter([("APP_DEBUG", debug)]))
            .with_config(|config, _| {
                config.app.key = Some(Encrypter::generate_key(Cipher::Aes256Cbc));
                config.session.driver = Driver::Memory;
            })
            .with_routing(|routing, _| {
                routing.web(|route: &mut Router| {
                    route.get("/posts/abc", || async {
                        Err::<(), _>(laravel::Error::from(laravel::model::ModelNotFound {
                            model: "Post",
                            key: Some("abc".to_owned()),
                        }))
                    });
                });
            })
            .with_middleware(|middleware, _| {
                middleware.web(|web| {
                    web.append(inertia::middleware(HandleInertiaRequests));
                });
            })
            .create()
    };

    for debug in ["true", "false"] {
        app(debug)
            .get("/posts/abc")
            .header("x-inertia", "true")
            .header("x-inertia-version", "1")
            .await
            .assert_not_found()
            .assert_inertia()
            .component("Error")
            .equals("error.status", 404)
            .equals("error.message", "Not Found");
    }
}

#[tokio::test]
async fn a_failing_prop_renders_as_any_error_does() {
    app()
        .get("/stats/missing")
        .header("x-inertia", "true")
        .header("x-inertia-version", "1")
        .await
        .assert_not_found()
        .assert_nothing_reported()
        .assert_inertia()
        .component("Error")
        .equals("error.status", 404)
        .equals("appName", "Test")
        .equals("path", "/stats/missing");

    app()
        .get("/stats/declined")
        .header("x-inertia", "true")
        .header("x-inertia-version", "1")
        .await
        .assert_internal_server_error()
        .assert_reported::<CardDeclined>()
        .assert_inertia()
        .component("Error")
        .equals("error.status", 500);

    let declined = app()
        .get("/stats/declined/directly")
        .header("x-inertia", "true")
        .header("x-inertia-version", "1")
        .await;
    declined
        .assert_internal_server_error()
        .assert_reported::<CardDeclined>();
    assert_eq!(
        declined.error().map(laravel::Error::type_name),
        Some(std::any::type_name::<CardDeclined>())
    );
}

#[tokio::test]
async fn panics_render_as_the_error_page() {
    app()
        .get("/explode")
        .header("x-inertia", "true")
        .header("x-inertia-version", "1")
        .await
        .assert_internal_server_error()
        .assert_inertia()
        .component("Error")
        .equals("error.status", 500)
        .equals("appName", "Test");
}

#[derive(Debug, thiserror::Error)]
#[error("Your card was declined")]
struct CardDeclined {
    code: &'static str,
}

async fn charge() -> laravel::Result<&'static str> {
    Err(CardDeclined {
        code: "insufficient_funds",
    })?
}

fn billing_app() -> Application {
    app_with(|routing| {
        routing.web(|route: &mut Router| {
            route.post("/checkout", charge);
        });
        routing.api(|route: &mut Router| {
            route.post("/charges", charge);
        });
    })
}

fn app_with(routes: impl FnOnce(&mut laravel::routing::Routing) + 'static) -> Application {
    Application::configure()
        .replace_env(Env::default())
        .with_config(|config, _| {
            config.app.name = "Test".to_owned();
            config.app.key = Some(Encrypter::generate_key(Cipher::Aes256Cbc));
            config.session.driver = Driver::Memory;
        })
        .with_routing(|routing, _| routes(routing))
        .with_middleware(|middleware, _| {
            middleware.web(|web| {
                web.append(inertia::middleware(HandleInertiaRequests));
            });
        })
        .with_errors(|errors, _| {
            errors
                .status::<CardDeclined>(402)
                .render(|error: &CardDeclined, request, status| {
                    if request.expects_json() {
                        let body = serde_json::json!({ "message": error.to_string(), "code": error.code });

                        return Some((status, laravel::http::Json(body)).into_response());
                    }

                    let page = request
                        .inertia()?
                        .render("Billing/CardDeclined", props! { "code" => error.code });

                    Some((status, page).into_response())
                });
        })
        .create()
}

#[tokio::test]
async fn renderers_render_errors_as_inertia_pages() {
    billing_app()
        .post("/checkout")
        .header("x-inertia", "true")
        .header("x-inertia-version", "1")
        .await
        .assert_status(402)
        .assert_inertia()
        .component("Billing/CardDeclined")
        .equals("code", "insufficient_funds")
        .equals("appName", "Test");
}

#[tokio::test]
async fn renderers_render_json_for_json_requests_and_api_routes() {
    let expected = serde_json::json!({ "message": "Your card was declined", "code": "insufficient_funds" });

    billing_app()
        .post("/checkout")
        .header("accept", "application/json")
        .await
        .assert_status(402)
        .assert_json(expected.clone());

    billing_app()
        .post("/api/charges")
        .await
        .assert_status(402)
        .assert_json(expected);
}

#[tokio::test]
async fn errors_still_render_as_json_for_json_requests() {
    app()
        .get("/admin")
        .header("accept", "application/json")
        .await
        .assert_status(403)
        .assert_json(serde_json::json!({ "message": "Admins only." }));
}

#[tokio::test]
async fn inertia_visits_keep_the_pages_headers() {
    let app = app();

    app.get("/headed")
        .header("x-inertia", "true")
        .header("x-inertia-version", "1")
        .await
        .assert_ok()
        .assert_header("x-page", "home");
}

#[tokio::test]
async fn inertia_pages_keep_response_cookies_when_the_placeholder_is_finished() {
    let app = app();
    let response = app
        .get("/cookies")
        .header("x-inertia", "true")
        .header("x-inertia-version", "1")
        .await;
    response
        .assert_ok()
        .assert_inertia()
        .component("Home")
        .equals("greeting", "Hello");
    let theme = received_cookie(&response, "theme").expect("the page carries its cookie");
    assert_ne!(theme, "dark");
    app.get("/theme").with_cookies_from(&response).await.assert_see("dark");
    assert!(response.headers().get_all("set-cookie").iter().any(|value| {
        value
            .to_str()
            .is_ok_and(|value| value.starts_with("tour=") && value.contains("Max-Age=0"))
    }));
}

struct FallibleSharing;

impl inertia::Middleware for FallibleSharing {
    fn version(&self) -> Option<String> {
        Some("1".to_owned())
    }

    async fn share(&self, request: &Request) -> laravel::Result<Props> {
        tokio::task::yield_now().await;
        match request.path() {
            "/share/forbidden" => return Err(laravel::abort_with(403, "Banned.")),
            "/share/declined" => Err(CardDeclined { code: "expired_card" })?,
            _ => {}
        }
        let session = request.session()?.clone();

        Ok(props! {
            "eagerCount" => session.get::<Vec<String>>("cart").unwrap_or_default().len(),
            "lazyCount" => inertia::lazy(move || async move {
                session.get::<Vec<String>>("cart").unwrap_or_default().len()
            }),
            if request.path() == "/share/lazy" {
                "missing" => inertia::try_lazy(async || Err::<u32, _>(laravel::abort(404))),
            }
        })
    }

    fn error_page(&self) -> Option<&str> {
        Some("Error")
    }
}

fn sharing_app() -> Application {
    Application::configure()
        .replace_env(Env::default())
        .with_config(|config, _| {
            config.app.key = Some(Encrypter::generate_key(Cipher::Aes256Cbc));
            config.session.driver = Driver::Memory;
        })
        .with_routing(|routing, _| {
            routing.web(|route: &mut Router| {
                route.get("/cart", |inertia: Inertia, request: Request| async move {
                    request.session()?.put("cart", ["Tea"]);
                    Ok::<_, laravel::Error>(inertia.render("Cart", Props::new()))
                });
                route.get("/share/{reason}", home);
            });
        })
        .with_middleware(|middleware, _| {
            middleware.web(|web| {
                web.append(inertia::middleware(FallibleSharing));
            });
        })
        .create()
}

#[tokio::test]
async fn lazy_shared_props_see_what_the_handler_stored() {
    sharing_app()
        .get("/cart")
        .header("x-inertia", "true")
        .header("x-inertia-version", "1")
        .await
        .assert_ok()
        .assert_inertia()
        .equals("eagerCount", 0)
        .equals("lazyCount", 1);
}

#[tokio::test]
async fn failing_to_share_fails_the_request_with_the_plain_error_page() {
    sharing_app()
        .get("/share/forbidden")
        .header("x-inertia", "true")
        .header("x-inertia-version", "1")
        .await
        .assert_status(403)
        .assert_header_missing("x-inertia")
        .assert_see("Banned.")
        .assert_nothing_reported();

    sharing_app()
        .get("/share/declined")
        .header("x-inertia", "true")
        .header("x-inertia-version", "1")
        .await
        .assert_internal_server_error()
        .assert_header_missing("x-inertia")
        .assert_reported::<CardDeclined>();
}

#[tokio::test]
async fn a_shared_prop_that_fails_is_left_out_of_the_error_page() {
    sharing_app()
        .get("/share/lazy")
        .header("x-inertia", "true")
        .header("x-inertia-version", "1")
        .await
        .assert_not_found()
        .assert_nothing_reported()
        .assert_inertia()
        .component("Error")
        .equals("error.status", 404)
        .equals("eagerCount", 0)
        .missing("missing")
        .has("head");
}

#[tokio::test]
async fn helpers_render_flash_and_redirect_through_the_requests_inertia() {
    let app = app();

    app.get("/helpers/render")
        .header("x-inertia", "true")
        .header("x-inertia-version", "1")
        .await
        .assert_ok()
        .assert_inertia()
        .component("Home")
        .equals("greeting", "Hi")
        .equals("appName", "Test");

    let flashed = app
        .post("/helpers/flash")
        .header("x-inertia", "true")
        .header("referer", "/")
        .await;
    flashed.assert_redirect_to("/");
    app.get("/")
        .header("x-inertia", "true")
        .header("x-inertia-version", "1")
        .with_cookies_from(&flashed)
        .await
        .assert_inertia()
        .flash("toast", "Saved with a helper!");

    app.get("/helpers/location")
        .header("x-inertia", "true")
        .header("x-inertia-version", "1")
        .await
        .assert_status(409)
        .assert_header("x-inertia-location", "https://example.com/pay");

    app.get("/helpers/empty")
        .header("x-inertia", "true")
        .header("x-inertia-version", "1")
        .await
        .assert_ok()
        .assert_inertia()
        .component("Empty")
        .equals("appName", "Test");

    let encrypted = app
        .get("/helpers/share-and-encrypt")
        .header("x-inertia", "true")
        .header("x-inertia-version", "1")
        .await
        .assert_ok()
        .assert_inertia();
    encrypted
        .component("Billing")
        .equals("section", "billing")
        .equals("coupon", serde_json::Value::Null);
    assert!(encrypted.page().encrypt_history);

    let cleared = app
        .post("/helpers/clear-and-preserve")
        .header("x-inertia", "true")
        .await;
    cleared.assert_redirect_to("/");
    let next = app
        .get("/")
        .header("x-inertia", "true")
        .header("x-inertia-version", "1")
        .with_cookies_from(&cleared)
        .await
        .assert_inertia();
    assert!(next.page().clear_history);
    assert!(next.page().preserve_fragment);
}

#[tokio::test]
async fn flash_data_that_cant_be_serialized_fails_the_request() {
    let response = app()
        .post("/helpers/flash/unserializable")
        .header("x-inertia", "true")
        .header("referer", "/")
        .await;

    response.assert_internal_server_error();
    let error = response.error().expect("the request failed").to_string();
    assert!(
        error.contains("the Inertia flash data `positions` can't be serialized"),
        "{error}"
    );
}

#[tokio::test]
async fn helpers_fail_on_routes_without_inertia() {
    let app = app();

    let response = app.get("/api/helpers/render").await;
    response.assert_internal_server_error();
    let error = response.error().expect("the request failed").to_string();
    assert!(
        error.contains("`laravel::inertia::render()` needs Inertia's middleware"),
        "{error}"
    );

    for (path, helper) in [
        ("/api/helpers/clear", "laravel::inertia::clear_history()"),
        ("/api/helpers/encrypt", "laravel::inertia::encrypt_history()"),
        ("/api/helpers/preserve", "laravel::inertia::preserve_fragment()"),
        ("/api/helpers/share", "laravel::inertia::share()"),
    ] {
        let response = app.post(path).await;
        response.assert_internal_server_error();
        let error = response.error().expect("the request failed").to_string();
        assert!(
            error.contains(&format!("`{helper}` needs Inertia's middleware")),
            "{error}"
        );
    }
}

#[tokio::test]
async fn pages_reload_as_the_client_that_visited_them() {
    let page = app()
        .get("/posts/1?tab=reviews")
        .header("x-inertia", "true")
        .header("x-inertia-version", "1")
        .header("x-team", "laravel")
        .await
        .assert_inertia();
    page.url("/posts/1?tab=reviews").equals("visits", 1).missing("reviews");

    page.reload()
        .await
        .equals("visits", 2)
        .equals("team", "laravel")
        .missing("reviews")
        .reload()
        .await
        .equals("visits", 3);
    page.reload_only(&["reviews"])
        .await
        .equals("reviews", ["Great"])
        .missing("title")
        .missing("appName");
    page.reload_except(&["title"])
        .await
        .missing("title")
        .equals("reviews", ["Great"])
        .equals("appName", "Test");
}

#[tokio::test]
async fn reloads_that_respond_without_a_page_show_the_response() {
    let page = app()
        .get("/posts/2")
        .header("x-inertia", "true")
        .header("x-inertia-version", "1")
        .await
        .assert_inertia();
    let line = line!() + 1;
    let reload = page.reload_only(&["post"]);

    let panic = tokio::spawn(reload)
        .await
        .expect_err("the reload should fail")
        .into_panic();
    let message = panic.downcast_ref::<String>().cloned().unwrap_or_default();
    assert!(
        message.starts_with("expected the reload to respond with an Inertia page\n\n200 OK\nMoved"),
        "{message}"
    );
    assert!(message.contains(&format!("\n\nat {}:{line}:", file!())), "{message}");
}

#[derive(laravel::event::Event)]
#[event(broadcast(private = "orders.{order_id}", name = "order.updated"))]
struct OrderUpdated {
    pub order_id: u64,
}

#[derive(laravel::event::Event)]
#[event(broadcast)]
struct DraftSaved;

impl Broadcast for DraftSaved {
    fn broadcast_on(&self) -> laravel::Result<Vec<Channel>> {
        Ok(vec![])
    }
}

#[tokio::test]
async fn live_props_listen_for_broadcast_events() {
    let app = app_with(|routing| {
        routing.web(|route: &mut Router| {
            route.get("/orders/42", |inertia: Inertia| async move {
                Ok::<_, laravel::Error>(inertia.render(
                    "Orders/Show",
                    props! {
                        order => inertia::lazy(async || "shipped").live(inertia::on(&OrderUpdated { order_id: 42 })?),
                        room => inertia::lazy(async || 3)
                            .live(inertia::on_channel::<OrderUpdated>(Channel::presence("rooms.7")?)),
                    },
                ))
            });
        });
    });

    app.get("/orders/42")
        .header("x-inertia", "true")
        .header("x-inertia-version", "1")
        .await
        .assert_ok()
        .assert_json_path(
            "liveProps",
            serde_json::json!({
                "order": {
                    "listeners": [{ "channel": { "name": "orders.42", "type": "private" }, "events": ["order.updated"] }],
                },
                "room": {
                    "listeners": [{ "channel": { "name": "rooms.7", "type": "presence" }, "events": ["order.updated"] }],
                },
            }),
        );

    assert_eq!(
        inertia::on(&DraftSaved).unwrap_err().to_string(),
        "the `http::inertia::DraftSaved` event broadcasts on no channels, so a live prop can't listen for it: return its channels from `broadcast_on`, or name one with `inertia::on_channel`"
    );
}

#[tokio::test]
async fn inertia_render_returns_page_directly_without_shadowing_response() {
    use laravel::prelude::*;

    async fn show() -> Page {
        inertia::render("Posts/Show", props! { title => "Hello" })
            .flash("toast", "Loaded!")
            .with_header("x-page", "show")
    }

    let app = app_with(|routing| {
        routing.web(|route: &mut Router| {
            route.get("/direct", show);
        });
    });

    let response = app
        .get("/direct")
        .header("x-inertia", "true")
        .header("x-inertia-version", "1")
        .await;
    response.assert_ok().assert_header("x-page", "show");
    response
        .assert_inertia()
        .component("Posts/Show")
        .equals("title", "Hello")
        .flash("toast", "Loaded!");
}

fn with_root_view(dir: &TempDir, middleware: impl inertia::Middleware) -> ApplicationBuilder {
    Application::configure()
        .replace_env(Env::from_iter([("APP_BASE_PATH", dir.to_str().unwrap())]))
        .with_config(|config, _| {
            config.app.name = "Test".to_owned();
            config.app.key = Some(Encrypter::generate_key(Cipher::Aes256Cbc));
            config.session.driver = Driver::Memory;
            config.session.cookie = "test_session".to_owned();
        })
        .with_middleware(move |config, _| {
            config.web(|web| {
                web.append(inertia::middleware(middleware));
            });
        })
}

#[tokio::test]
async fn page_with_status_preserves_page_type_for_document_and_inertia_visits() {
    async fn throttled() -> Page {
        inertia::render("Errors/TooManyAttempts", props! { seconds => 30 }).with_status(429)
    }

    let dir = TempDir::with_files("inertia-with-status", &[("resources/views/app.html", "{{ inertia }}")]);
    let app = with_root_view(&dir, HandleInertiaRequests)
        .with_routing(|routing, _| {
            routing.web(|route: &mut Router| {
                route.get("/throttled", throttled);
            });
        })
        .create();

    app.get("/throttled").await.assert_status(429);

    let response = app
        .get("/throttled")
        .header("x-inertia", "true")
        .header("x-inertia-version", "1")
        .await;
    response.assert_status(429);
    response
        .assert_inertia()
        .component("Errors/TooManyAttempts")
        .equals("seconds", 30);
}

#[tokio::test]
async fn an_expired_inertia_form_redirects_back_without_catching_other_forbidden_errors() {
    use laravel::http::middleware::TokenMismatch;
    use laravel::http::{Redirect, Request};

    struct ShareNotice;

    impl inertia::Middleware for ShareNotice {
        fn version(&self) -> Option<String> {
            Some("1".to_owned())
        }

        async fn share(&self, request: &Request) -> laravel::Result<Props> {
            Ok(props! {
                status => request.session()?.get::<String>("status"),
            })
        }
    }

    let dir = TempDir::with_files("inertia-csrf-expired", &[("resources/views/app.html", "{{ inertia }}")]);
    let app = with_root_view(&dir, ShareNotice)
        .with_errors(|errors, _| {
            errors.render(|_: &TokenMismatch, request, _| {
                if request.header("X-Inertia").is_some() {
                    return Some(
                        Redirect::back()
                            .status(303)
                            .with("status", "The page expired. Please try again."),
                    );
                }

                None
            });
        })
        .with_routing(|routing, _| {
            routing.web(|route: &mut Router| {
                route.inertia("/profile", "Profile");
                route.patch("/profile", async || "saved");
                route.patch("/forbidden", async || -> laravel::Result<&'static str> {
                    laravel::abort!(403, "Denied.");
                });
            });
        })
        .create();

    let expired = app
        .patch("/profile")
        .header("x-inertia", "true")
        .header("x-inertia-version", "1")
        .header("sec-fetch-site", "cross-site")
        .header("referer", "/profile")
        .form([("_token", "stale")])
        .await;
    expired.assert_status(303).assert_redirect_to("/profile");

    app.get("/profile")
        .with_cookies_from(&expired)
        .header("x-inertia", "true")
        .header("x-inertia-version", "1")
        .await
        .assert_ok()
        .assert_inertia()
        .component("Profile")
        .equals("status", "The page expired. Please try again.");

    app.patch("/profile")
        .header("sec-fetch-site", "cross-site")
        .await
        .assert_status(403)
        .assert_header("x-csrf-error", "token-mismatch")
        .assert_see("CSRF token mismatch.");

    app.patch("/forbidden")
        .header("x-inertia", "true")
        .header("x-inertia-version", "1")
        .header("referer", "/profile")
        .await
        .assert_status(403)
        .assert_header_missing("x-csrf-error")
        .assert_see("Denied.");
}
