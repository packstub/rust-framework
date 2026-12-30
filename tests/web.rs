use crate::support::received_cookie;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use laravel::Application;
use laravel::config::session::Driver;
use laravel::config::{Config, Env};
use laravel::crypt::{Cipher, Encrypter};
use laravel::http::client::Attachment;
use laravel::http::middleware::{LimitBody, PreventRequestForgery, TrimStrings};
use laravel::http::{HeaderValue, Json, Redirect, Request, Response, header};
use laravel::http::{Middleware, Next};
use laravel::routing::{Resource, Router};
use laravel::session::{Identity, MemoryStore, Session, SessionStore, Write};
use laravel::testing::MakesHttpRequests;
use laravel::testing::{TestRequest, TestResponse};
use laravel::validation::{Valid, Validate, ValidatesRequest};
use rstest::rstest;
use serde::Deserialize;
use serde_json::json;

fn key() -> String {
    Encrypter::generate_key(Cipher::Aes256Cbc)
}

fn configure(config: &mut Config, driver: Driver) {
    config.app.key = Some(key());
    config.session.driver = driver;
    config.session.files = std::env::temp_dir().join(format!("laravel-sessions-{}", std::process::id()));
}

#[derive(Deserialize, Validate)]
struct Remember {
    name: String,
}

impl ValidatesRequest for Remember {
    async fn authorize(_: &laravel::http::Request) -> laravel::Result<bool> {
        Ok(true)
    }
}

async fn remember(session: Session, Valid(input): Valid<Remember>) -> Redirect {
    session.put("name", input.name);
    session.flash("status", "Saved!");

    Redirect::to("/show")
}

async fn show(request: Request) -> laravel::Result<Json<serde_json::Value>> {
    let session = request.session()?;

    Ok(Json(json!({
        "name": session.get::<String>("name"),
        "status": session.get::<String>("status"),
    })))
}

async fn set_cookie() -> Response {
    Response::new((
        [(header::SET_COOKIE, HeaderValue::from_static("theme=dark; Path=/"))],
        "set",
    ))
}

async fn read_cookie(request: Request) -> String {
    request.cookie("theme").unwrap_or_else(|| "none".to_owned())
}

async fn response_cookie() -> Response {
    Response::new("set").with_cookie(("theme", "dark"))
}

async fn cookie_then_fail() -> laravel::Result<Response> {
    let _response = Response::new("discarded").with_cookie(("theme", "dark"));
    Err(laravel::abort(422))
}

async fn echo(request: Request) -> Json<serde_json::Value> {
    Json(serde_json::Value::Object(request.parse().unwrap_or_default()))
}

fn routes(route: &mut Router) {
    route.post("/remember", remember);
    route.get("/show", show);
    route.get("/previous", |request: Request| async move {
        Ok::<_, laravel::Error>(request.session()?.previous_url().unwrap_or_default())
    });
    route.post("/go-back", || async { Redirect::back() });
    route.get("/has-session", |request: Request| async move {
        request.session().is_ok().to_string()
    });
    route.post("/logout-twice", |request: Request| async move {
        let session = request.session()?;
        session.invalidate()?;
        session.invalidate()
    });
    route.get("/id", |request: Request| async move {
        Ok::<_, laravel::Error>(request.session()?.id())
    });
    route.post("/login", |request: Request| async move {
        let session = request.session()?;
        session.regenerate()?;
        Ok::<_, laravel::Error>(session.id())
    });
    route.post("/regenerate-then-logout", |request: Request| async move {
        let session = request.session()?;
        session.regenerate()?;
        session.invalidate()
    });
    route.get("/cookie", set_cookie);
    route.get("/theme", read_cookie);
    route.get("/response-cookie", response_cookie);
    route.get("/cookie-then-fail", cookie_then_fail);
    route.get("/cookie-then-panic", || async {
        let _response = Response::new("discarded").with_cookie(("theme", "dark"));
        panic!("the handler failed");
        #[expect(unreachable_code, reason = "the handler's response type")]
        "unreachable"
    });
    route.get("/cookie-unusual", || async {
        Response::new("set").with_cookie(("theme", "dark; café+"))
    });
    route.get("/forget", || async { Response::new("deleted").without_cookie("theme") });
    route.post("/echo", echo);
    route.post("/transform-then-validate", |mut request: Request| async move {
        request.transform_input(|input| {
            input.insert("nickname".to_owned(), json!("transformed"));
        });
        let _: Remember = request.validate().await?;
        Ok::<_, laravel::Error>("valid")
    });
    route.get("/query", |request: Request| async move {
        #[laravel::query]
        #[derive(serde::Serialize)]
        struct Query {
            name: Option<String>,
        }
        request.query::<Query>().await.map(Json)
    });
    route.get("/token", |request: Request| async move {
        Ok::<_, laravel::Error>(request.session()?.token())
    });
    route.post("/webhooks/stripe", || async { "received" });
    route
        .post("/stream", || async { "streamed" })
        .middleware(LimitBody::bytes(10));
    route
        .post("/unlimited", || async { "streamed" })
        .middleware(LimitBody::none());
    route.post("/uploads", |mut multipart: axum::extract::Multipart| async move {
        let mut fields = Vec::new();
        while let Some(field) = multipart.next_field().await? {
            let name = field.name().unwrap_or_default().to_owned();
            fields.push(format!("{name}:{}", field.bytes().await?.len()));
        }
        Ok::<_, laravel::Error>(fields.join(","))
    });
    route.get("/url", || async { laravel::url::to("/home") });
    route.post("/saved", || async {
        Redirect::to("/show").with("status", "Saved with the redirect!")
    });
}

fn app(driver: Driver) -> Application {
    Application::configure()
        .replace_env(Env::default())
        .with_config(move |config, _| configure(config, driver))
        .with_routing(|routing, _| {
            routing.web(routes).api(|route| {
                route.get("/response-cookie", response_cookie);
                route.get("/has-session", |request: Request| async move {
                    request.session().is_ok().to_string()
                });
                route.get("/remember", |request: Request| async move {
                    request.session()?.put("name", "Taylor");
                    Ok::<_, laravel::Error>("remembered")
                });
                route.get("/remember-argument", |session: Session| async move {
                    session.put("name", "Taylor");
                    "remembered"
                });
            });
        })
        .with_middleware(|middleware, _| {
            middleware.replace(PreventRequestForgery::new().except(["webhooks/*"]));
        })
        .create()
}

async fn remember_taylor(app: &Application) -> TestResponse {
    app.post("/remember").json(json!({ "name": "Taylor" })).await
}

#[rstest]
#[case::memory(Driver::Memory)]
#[case::file(Driver::File)]
#[case::cookie(Driver::Cookie)]
#[tokio::test]
async fn sessions_persist_and_flash_data_lasts_one_request(#[case] driver: Driver) {
    let app = app(driver);
    let first = remember_taylor(&app).await;
    let second = app.get("/show").with_cookies_from(&first).await;
    second.assert_json(json!({ "name": "Taylor", "status": "Saved!" }));

    app.get("/show")
        .with_cookies_from(&second)
        .await
        .assert_json(json!({ "name": "Taylor", "status": null }));
}

#[rstest]
#[case::memory(Driver::Memory)]
#[case::file(Driver::File)]
#[case::cookie(Driver::Cookie)]
#[tokio::test]
async fn sessions_expire_after_their_lifetime(#[case] driver: Driver) {
    let app = app(driver);
    let first = remember_taylor(&app).await;

    app.travel(Duration::from_secs(121 * 60));
    app.get("/show")
        .with_cookies_from(&first)
        .await
        .assert_json_path("name", serde_json::Value::Null);
}

#[rstest]
#[case::memory(Driver::Memory)]
#[case::file(Driver::File)]
#[case::cookie(Driver::Cookie)]
#[tokio::test]
async fn sessions_keep_values_with_semicolons_and_non_ascii_text(#[case] driver: Driver) {
    let app = app(driver);
    let first = app.post("/remember").json(json!({ "name": "Café; ¿qué?" })).await;

    app.get("/show")
        .with_cookies_from(&first)
        .await
        .assert_json(json!({ "name": "Café; ¿qué?", "status": "Saved!" }));
}

#[tokio::test]
async fn cookie_sessions_refuse_a_session_cookie_left_unencrypted() {
    let app = Application::configure()
        .replace_env(Env::default())
        .with_config(|config, _| configure(config, Driver::Cookie))
        .with_routing(|routing, _| {
            routing.web(routes);
        })
        .with_middleware(|middleware, _| {
            middleware.replace(laravel::cookie::EncryptCookies::except(["laravel_session"]));
        })
        .create();
    let forged = json!({ "id": "", "data": { "name": "Admin" }, "expires": u64::MAX }).to_string();
    let cookie = cookie::Cookie::new("laravel_session", forged).encoded().to_string();

    let response = app.get("/show").header("cookie", &cookie).await;

    response.assert_status(500);
    assert!(!response.text().contains("Admin"), "{}", response.text());
}

#[tokio::test]
async fn a_semicolon_in_the_url_doesnt_end_a_cookie_session() {
    let app = app(Driver::Cookie);
    let first = remember_taylor(&app).await;
    let visit = app.get("/show?x;y").with_cookies_from(&first).await;

    app.get("/show")
        .with_cookies_from(&visit)
        .await
        .assert_json(json!({ "name": "Taylor", "status": null }));
}

#[tokio::test]
async fn response_cookies_keep_values_with_semicolons_and_non_ascii_text() {
    let app = app(Driver::Memory);
    let response = app.get("/cookie-unusual").await;

    app.get("/theme")
        .with_cookies_from(&response)
        .await
        .assert_see("dark; café+");
}

#[derive(Clone, Default)]
struct CountingStore {
    sessions: MemoryStore,
    writes: Arc<AtomicUsize>,
}

impl SessionStore for CountingStore {
    async fn read(&self, id: &str, lifetime: Duration) -> laravel::Result<Option<String>> {
        self.sessions.read(id, lifetime).await
    }

    async fn write(
        &self,
        id: &str,
        payload: String,
        lifetime: Duration,
        identity: &Identity,
        write: Write,
    ) -> laravel::Result<()> {
        self.writes.fetch_add(1, Ordering::SeqCst);
        self.sessions.write(id, payload, lifetime, identity, write).await
    }

    async fn destroy(&self, id: &str) -> laravel::Result<()> {
        self.sessions.destroy(id).await
    }
}

#[rstest]
#[case::custom_driver("counting", "counting")]
#[case::builtin_driver_replaced("memory", "MEMORY")]
#[tokio::test]
async fn sessions_can_be_kept_in_a_store_of_the_apps_own(#[case] driver: &'static str, #[case] name: &'static str) {
    let store = CountingStore::default();
    let app = Application::configure()
        .replace_env(Env::from_iter([("SESSION_DRIVER", driver)]))
        .with_config(|config, _| config.app.key = Some(key()))
        .with_routing(|routing, _| {
            routing.web(routes);
        })
        .with_services({
            let store = store.clone();
            move |app| {
                app.sessions().extend(name, move |_| {
                    let store = store.clone();
                    async move { Ok(store) }
                });
            }
        })
        .create();

    let first = remember_taylor(&app).await;
    app.get("/show")
        .with_cookies_from(&first)
        .await
        .assert_json(json!({ "name": "Taylor", "status": "Saved!" }));

    assert_eq!(store.writes.load(Ordering::SeqCst), 2);
}

struct SessionProvider(CountingStore);

impl laravel::foundation::ServiceProvider for SessionProvider {
    fn register(&self, services: &mut laravel::container::Registrar) {
        let store = self.0.clone();
        let sessions = store.sessions.clone();
        services.singleton(move |_| {
            let sessions = sessions.clone();
            async move {
                tokio::task::yield_now().await;
                Ok(sessions)
            }
        });
        services.singleton(move |app| {
            let writes = Arc::clone(&store.writes);
            async move {
                assert_eq!(app.config().session.lifetime, Duration::from_secs(90));
                Ok(CountingStore {
                    sessions: app.resolve::<MemoryStore>().await?.as_ref().clone(),
                    writes,
                })
            }
        });

        let sessions = services.sessions();
        sessions.extend("Package", |app| async move { app.resolve::<CountingStore>().await });
        sessions.extend("unused", |_| async {
            Err::<MemoryStore, _>(anyhow::anyhow!("an unselected factory must not run").into())
        });
    }
}

#[rstest]
#[case::package(false)]
#[case::application_override(true)]
#[tokio::test]
async fn named_session_drivers_can_be_registered_by_packages(#[case] override_package: bool) {
    let package = CountingStore::default();
    let application = CountingStore::default();
    let mut builder = Application::configure()
        .replace_env(Env::from_iter([("SESSION_DRIVER", "PACKAGE")]))
        .with_config(|config, _| {
            config.app.key = Some(key());
            config.session.lifetime = Duration::from_secs(90).into();
        })
        .with_providers(|providers| {
            providers.add(SessionProvider(package.clone()));
        })
        .with_routing(|routing, _| {
            routing.web(routes);
        });

    if override_package {
        let store = application.clone();
        builder = builder.with_services(move |app| {
            app.instance(store);
            app.sessions().extend("package", |app| async move {
                assert_eq!(app.config().session.lifetime, Duration::from_secs(90));
                let store = app.resolve::<CountingStore>().await?;
                Ok(store)
            });
        });
    }

    let app = builder.create();
    let (first_boot, second_boot) = tokio::join!(app.boot(), app.boot());
    first_boot.unwrap();
    second_boot.unwrap();
    let first = remember_taylor(&app).await;
    app.get("/show")
        .with_cookies_from(&first)
        .await
        .assert_json(json!({ "name": "Taylor", "status": "Saved!" }));
    app.get("/show")
        .with_cookies_from(&first)
        .await
        .assert_json(json!({ "name": "Taylor", "status": null }));

    assert_eq!(
        package.writes.load(Ordering::SeqCst),
        if override_package { 0 } else { 3 }
    );
    assert_eq!(
        application.writes.load(Ordering::SeqCst),
        if override_package { 3 } else { 0 }
    );

    app.post("/logout-twice").with_cookies_from(&first).await.assert_ok();
    app.get("/show")
        .with_cookies_from(&first)
        .await
        .assert_json_path("name", serde_json::Value::Null);
}

#[tokio::test]
async fn session_driver_errors_stop_startup() {
    let error = Application::configure()
        .replace_env(Env::from_iter([("SESSION_DRIVER", "missing")]))
        .try_create()
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("the session driver `missing` isn't registered")
    );
}

#[tokio::test]
async fn session_driver_factory_errors_fail_the_requests_that_use_sessions() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let app = Application::configure()
        .replace_env(Env::from_iter([("SESSION_DRIVER", "broken"), ("APP_DEBUG", "true")]))
        .with_config(|config, _| config.app.key = Some(key()))
        .with_services({
            let attempts = Arc::clone(&attempts);
            move |app| {
                app.sessions().extend("broken", move |_| {
                    attempts.fetch_add(1, Ordering::SeqCst);
                    async { Err::<MemoryStore, _>(anyhow::anyhow!("session connection failed").into()) }
                });
            }
        })
        .with_routing(|routing, _| {
            routing.web(routes);
        })
        .create();

    app.boot().await.unwrap();
    for _ in 0..2 {
        app.get("/show")
            .header("accept", "application/json")
            .await
            .assert_internal_server_error()
            .assert_see("session connection failed");
    }
    assert_eq!(attempts.load(Ordering::SeqCst), 2, "a failed build is tried again");

    let app = Application::configure()
        .replace_env(Env::from_iter([("SESSION_DRIVER", "unbound"), ("APP_DEBUG", "true")]))
        .with_config(|config, _| config.app.key = Some(key()))
        .with_services(|app| {
            app.sessions()
                .extend("unbound", |app| async move { app.resolve::<CountingStore>().await });
        })
        .with_routing(|routing, _| {
            routing.web(routes);
        })
        .create();
    app.get("/show")
        .header("accept", "application/json")
        .await
        .assert_internal_server_error()
        .assert_see("CountingStore");
}

#[rstest]
#[case::memory(Driver::Memory)]
#[case::cookie(Driver::Cookie)]
#[tokio::test]
async fn redirects_flash_data_to_the_next_request(#[case] driver: Driver) {
    let app = app(driver);
    let saved = app.post("/saved").await;
    saved.assert_redirect_to("/show");

    let next = app.get("/show").with_cookies_from(&saved).await;
    next.assert_json(json!({ "status": "Saved with the redirect!" }));

    app.get("/show")
        .with_cookies_from(&next)
        .await
        .assert_json(json!({ "status": null }));
}

#[tokio::test]
async fn input_a_handler_transforms_is_flashed_when_validation_fails() {
    app(Driver::Memory)
        .post("/transform-then-validate")
        .header("referer", "/form")
        .form([("email", "taylor@laravel.com"), ("password", "secret")])
        .await
        .assert_redirect_to("/form")
        .assert_session_has("_old_input.email", "taylor@laravel.com")
        .assert_session_has("_old_input.nickname", "transformed")
        .assert_session_missing("_old_input.password");
}

#[tokio::test]
async fn redirects_flash_nothing_without_a_session() {
    let app = Application::configure()
        .replace_env(Env::default())
        .with_config(|config, _| configure(config, Driver::Memory))
        .with_routing(|routing, _| {
            routing.api(|route| {
                route.get("/saved", || async { Redirect::to("/").with("status", "Lost") });
            });
        })
        .create();

    app.get("/api/saved").await.assert_redirect_to("/");
}

#[rstest]
#[case::memory(Driver::Memory)]
#[case::file(Driver::File)]
#[case::cookie(Driver::Cookie)]
#[tokio::test]
async fn session_ids_last_until_theyre_regenerated(#[case] driver: Driver) {
    let app = app(driver);
    let first = app.get("/id").await;
    let second = app.get("/id").with_cookies_from(&first).await;
    assert_eq!(second.text(), first.text());

    let login = app.post("/login").with_cookies_from(&second).await;
    assert_ne!(login.text(), first.text());
    assert_eq!(app.get("/id").with_cookies_from(&login).await.text(), login.text());
}

#[rstest]
#[case::invalidated_twice("/logout-twice")]
#[case::regenerated_then_invalidated("/regenerate-then-logout")]
#[tokio::test]
async fn invalidated_sessions_cant_be_used_again(#[case] logout: &str) {
    let app = app(Driver::File);
    let login = remember_taylor(&app).await;

    app.post(logout).with_cookies_from(&login).await.assert_ok();

    app.get("/show")
        .with_cookies_from(&login)
        .await
        .assert_json(json!({ "name": null, "status": null }));
}

#[tokio::test]
async fn the_previous_url_is_the_page_before_this_one() {
    let app = app(Driver::Memory);
    let first = app.get("/show").await;

    let second = app.get("/previous").with_cookies_from(&first).await;
    second.assert_see("http://localhost/show");

    app.post("/go-back")
        .with_cookies_from(&second)
        .await
        .assert_redirect_to("/previous");
    app.post("/go-back")
        .header("referer", "https://evil.example/phish")
        .with_cookies_from(&second)
        .await
        .assert_redirect_to("/previous");
}

#[tokio::test]
async fn sessions_are_there_in_the_web_group_only() {
    let app = app(Driver::Memory);

    app.get("/has-session").await.assert_see("true");
    app.get("/api/has-session").await.assert_see("false");

    for uri in ["/api/remember", "/api/remember-argument"] {
        let response = app.get(uri).await;
        response.assert_internal_server_error();
        let error = response.error().unwrap().to_string();
        assert!(error.contains("only routes in the `web` group have one"), "{error}");
    }
}

#[rstest]
#[case::memory(Driver::Memory)]
#[case::file(Driver::File)]
#[case::cookie(Driver::Cookie)]
#[tokio::test]
async fn tests_start_sessions_with_values_and_assert_what_they_saved(#[case] driver: Driver) {
    let app = app(driver);

    app.get("/show")
        .with_session(json!({ "name": "Abigail", "cart.items": [1, 2] }))
        .await
        .assert_json(json!({ "name": "Abigail", "status": null }))
        .assert_session_has("cart.items.1", 2);

    remember_taylor(&app)
        .await
        .assert_session_has("name", "Taylor")
        .assert_session_has("status", "Saved!")
        .assert_session_missing("cart");
    app.post("/saved")
        .await
        .assert_session_has("status", "Saved with the redirect!");
}

#[tokio::test]
#[should_panic(expected = "the route has no session")]
async fn session_assertions_need_a_session() {
    app(Driver::Memory)
        .get("/api/response-cookie")
        .await
        .assert_session_missing("anything");
}

#[rstest]
#[case::set_cookie_header("/cookie")]
#[case::response_cookie("/response-cookie")]
#[tokio::test]
async fn the_browser_only_sees_encrypted_cookies(#[case] uri: &str) {
    let app = app(Driver::Memory);
    let response = app.get(uri).await;

    assert_ne!(received_cookie(&response, "theme").unwrap(), "dark");
    assert_eq!(response.cookie("theme").as_deref(), Some("dark"));
    app.get("/theme").with_cookies_from(&response).await.assert_see("dark");
}

#[tokio::test]
async fn unencrypted_cookies_are_dropped() {
    app(Driver::Memory)
        .get("/theme")
        .header("cookie", "theme=dark")
        .await
        .assert_see("none");
}

#[tokio::test]
async fn values_encrypted_for_another_cookie_are_dropped() {
    let app = app(Driver::Memory);
    let session = received_cookie(&app.get("/cookie").await, "laravel_session").unwrap();

    app.get("/theme")
        .header("cookie", format!("theme={session}"))
        .await
        .assert_see("none");
}

#[rstest]
#[case::memory(Driver::Memory)]
#[case::file(Driver::File)]
#[case::cookie(Driver::Cookie)]
#[tokio::test]
async fn sessions_continue_from_a_session_cookie_given_as_plain_text(#[case] driver: Driver) {
    let app = app(driver);
    let session = remember_taylor(&app).await.cookie("laravel_session").unwrap();

    app.get("/show")
        .cookie("laravel_session", &session)
        .await
        .assert_json(json!({ "name": "Taylor", "status": "Saved!" }));
}

#[rstest]
#[case::error("/cookie-then-fail", 422)]
#[case::panic("/cookie-then-panic", 500)]
#[tokio::test]
async fn cookies_on_discarded_responses_arent_sent(#[case] uri: &str, #[case] status: u16) {
    let response = app(Driver::Memory).get(uri).await;

    response.assert_status(status);
    assert!(response.cookie("theme").is_none());
}

struct CookieAfterResponse;

impl Middleware for CookieAfterResponse {
    async fn handle(&self, request: Request, next: Next) -> laravel::Result<Response> {
        let response = next.run(request).await;
        Ok(response.with_cookie(("theme", "light")).without_cookie("tour"))
    }
}

#[tokio::test]
async fn cookies_added_by_outer_middleware_are_sent_unencrypted() {
    let app = Application::configure()
        .replace_env(Env::default())
        .with_config(|config, _| configure(config, Driver::Memory))
        .with_routing(|routing, _| {
            routing.web(routes).api(|route| {
                route.get("/response-cookie", response_cookie);
            });
        })
        .with_middleware(|middleware, _| {
            middleware.append(CookieAfterResponse);
        })
        .create();

    let response = app.get("/response-cookie").await;
    assert_eq!(received_cookie(&response, "theme").as_deref(), Some("light"));
    app.get("/theme").with_cookies_from(&response).await.assert_see("none");

    let saved = remember_taylor(&app).await;
    app.get("/show")
        .with_cookies_from(&saved)
        .await
        .assert_json(json!({ "name": "Taylor", "status": "Saved!" }));
    let deleted = saved
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .find(|value| value.starts_with("tour="))
        .unwrap();
    assert!(deleted.starts_with("tour=;"));
    assert!(deleted.contains("Max-Age=0"));

    assert_eq!(
        received_cookie(&app.get("/api/response-cookie").await, "theme").as_deref(),
        Some("light")
    );
}

#[rstest]
#[case(false)]
#[case(true)]
#[tokio::test]
async fn inner_middleware_cookies_follow_encryption_policy(#[case] excepted: bool) {
    let app = Application::configure()
        .replace_env(Env::default())
        .with_config(|config, _| configure(config, Driver::Memory))
        .with_routing(|routing, _| {
            routing.web(routes);
        })
        .with_middleware(move |middleware, _| {
            if excepted {
                middleware.replace(laravel::cookie::EncryptCookies::except(["theme"]));
            }

            middleware.web(|web| {
                web.append(CookieAfterResponse);
            });
        })
        .create();
    let response = app.get("/response-cookie").await;
    let theme = received_cookie(&response, "theme").unwrap();

    if excepted {
        assert_eq!(theme, "light");
    } else {
        assert_ne!(theme, "light");
        app.get("/theme").with_cookies_from(&response).await.assert_see("light");
    }

    assert_eq!(
        response
            .headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .filter(|value| value.to_str().is_ok_and(|value| value.starts_with("theme=")))
            .count(),
        1
    );
}

#[tokio::test]
async fn response_cookies_are_sent_without_the_web_group() {
    let response = app(Driver::Memory).get("/api/response-cookie").await;

    assert_eq!(received_cookie(&response, "theme").as_deref(), Some("dark"));
}

#[tokio::test]
async fn forgotten_cookies_expire() {
    let response = app(Driver::Memory).get("/forget").await;
    let set_cookie = response
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .find(|value| value.starts_with("theme="))
        .unwrap();

    assert!(set_cookie.contains("Max-Age=0"), "{set_cookie}");
}

fn cross_site(app: &Application) -> TestRequest {
    app.post("/echo").header("sec-fetch-site", "cross-site")
}

#[tokio::test]
async fn cross_site_writes_without_the_csrf_token_are_rejected() {
    let app = app(Driver::Memory);
    let page = app.get("/token").await;
    let token = page.text();

    cross_site(&app)
        .await
        .assert_status(403)
        .assert_header("x-csrf-error", "token-mismatch")
        .assert_see("CSRF token mismatch.");
    // A CSRF token in the query string is never accepted...
    app.post(format!("/echo?_token={token}"))
        .with_cookies_from(&page)
        .header("sec-fetch-site", "cross-site")
        .await
        .assert_status(403);
    cross_site(&app)
        .header("accept", "application/json")
        .await
        .assert_status(403)
        .assert_header("x-csrf-error", "token-mismatch")
        .assert_json(serde_json::json!({ "message": "CSRF token mismatch." }));
}

#[tokio::test]
async fn a_long_key_doesnt_make_trimming_json_input_quadratic() {
    // `LimitBody::none()` lifts the JSON key-byte cap, so the request reaches `TrimStrings`...
    // and `ConvertEmptyStringsToNull`...
    let app = Application::configure()
        .replace_env(Env::default())
        .with_config(|config, _| configure(config, Driver::Memory))
        .with_routing(|routing, _| {
            routing.web(|route: &mut Router| {
                route.post("/echo", echo).middleware(LimitBody::none());
            });
        })
        .create();
    let mut body = serde_json::Map::new();
    body.insert("k".repeat(1024 * 1024), json!(vec![0; 256 * 1024]));

    let started = std::time::Instant::now();
    cross_site(&app).json(body).await.assert_status(403);

    assert!(
        started.elapsed() < Duration::from_secs(2),
        "reading the input took {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn cross_site_writes_with_the_xsrf_token_are_allowed() {
    let app = app(Driver::Memory);
    let page = app.get("/show").await;
    let xsrf = received_cookie(&page, "XSRF-TOKEN").unwrap();

    cross_site(&app)
        .with_cookies_from(&page)
        .header("x-xsrf-token", &xsrf)
        .await
        .assert_ok();
}

#[tokio::test]
async fn the_xsrf_header_only_accepts_the_xsrf_cookie() {
    let app = app(Driver::Memory);
    let page = app.get("/show").await;
    let session = received_cookie(&page, "laravel_session").unwrap();

    for forged in ["forged", session.as_str()] {
        cross_site(&app)
            .with_cookies_from(&page)
            .header("x-xsrf-token", forged)
            .await
            .assert_status(403);
    }
}

#[tokio::test]
async fn the_token_field_comes_before_the_headers() {
    let app = app(Driver::Memory);
    let page = app.get("/token").await;
    let token = page.text();

    cross_site(&app)
        .with_cookies_from(&page)
        .header("x-csrf-token", "stale")
        .form([("_token", token.as_str())])
        .await
        .assert_ok();

    cross_site(&app)
        .with_cookies_from(&page)
        .header("x-csrf-token", &token)
        .form([("_token", "")])
        .await
        .assert_ok();
}

#[tokio::test]
async fn raw_bodies_are_left_for_the_route_to_read() {
    let status = post_endless_body("/stream", "application/octet-stream").await;

    assert_eq!(status, 200);
}

#[tokio::test]
async fn bodies_without_a_limit_are_left_for_the_route_to_read() {
    let status = post_endless_body("/unlimited", "application/json").await;

    assert_eq!(status, 200);
}

/// Post a body that never ends, which a middleware that reads it would wait on forever.
async fn post_endless_body(uri: &str, content_type: &str) -> http::StatusCode {
    use futures_util::StreamExt;
    use tower::ServiceExt;

    let app = app(Driver::Memory);
    let page = app.get("/token").await;
    let cookies: Vec<_> = page
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok()?.split(';').next())
        .collect();
    let endless = futures_util::stream::once(async { Ok::<_, std::io::Error>(axum::body::Bytes::from("{")) })
        .chain(futures_util::stream::pending());
    let mut request = http::Request::post(uri)
        .header("host", "localhost")
        .header("sec-fetch-site", "cross-site")
        .header("content-type", content_type)
        .header("cookie", cookies.join("; "))
        .header("x-csrf-token", page.text())
        .body(axum::body::Body::from_stream(endless))
        .unwrap();
    request
        .extensions_mut()
        .insert(axum::extract::ConnectInfo(std::net::SocketAddr::from((
            [127, 0, 0, 1],
            0,
        ))));

    tokio::time::timeout(Duration::from_secs(5), app.into_router().oneshot(request))
        .await
        .expect("the middleware shouldn't wait for the body")
        .unwrap()
        .status()
}

#[tokio::test]
async fn multipart_forms_are_left_for_the_route_to_read() {
    let app = app(Driver::Memory);
    let page = app.get("/token").await;
    let token = page.text();
    let upload = || {
        app.post("/uploads")
            .header("sec-fetch-site", "cross-site")
            .with_cookies_from(&page)
            .attach("photo", Attachment::from_data(vec![1; 1000], "photo.png"))
    };

    upload()
        .form([("_token", token.as_str())])
        .await
        .assert_ok()
        .assert_see(&format!("_token:{},photo:1000", token.len()));
    upload()
        .header("x-csrf-token", &token)
        .await
        .assert_ok()
        .assert_see("photo:1000");
    upload().form([("_token", "forged")]).await.assert_status(403);
}

#[tokio::test]
async fn excepted_paths_skip_forgery_protection() {
    app(Driver::Memory)
        .post("/webhooks/stripe")
        .header("sec-fetch-site", "cross-site")
        .await
        .assert_ok();
}

#[tokio::test]
async fn same_site_writes_need_a_token_unless_allowed() {
    let same_site = |app: &Application| app.post("/echo").header("sec-fetch-site", "same-site");

    same_site(&app(Driver::Memory)).await.assert_status(403);

    let allowing = Application::configure()
        .replace_env(Env::default())
        .with_config(|config, _| configure(config, Driver::Memory))
        .with_routing(|routing, _| {
            routing.web(routes);
        })
        .with_middleware(|middleware, _| {
            middleware.replace(PreventRequestForgery::new().allow_same_site());
        })
        .create();
    same_site(&allowing).await.assert_ok();
    cross_site(&allowing).await.assert_status(403);
}

#[tokio::test]
async fn excepted_cookies_are_sent_as_they_are() {
    let app = Application::configure()
        .replace_env(Env::default())
        .with_config(|config, _| configure(config, Driver::Memory))
        .with_routing(|routing, _| {
            routing.web(routes);
        })
        .with_middleware(|middleware, _| {
            middleware.replace(laravel::cookie::EncryptCookies::except(["theme"]));
        })
        .create();

    assert_eq!(
        received_cookie(&app.get("/response-cookie").await, "theme").as_deref(),
        Some("dark")
    );
    app.get("/theme").cookie("theme", "light").await.assert_see("light");
}

#[tokio::test]
async fn only_routed_pages_are_remembered_as_previous() {
    let app = app(Driver::Memory);

    for request in [
        app.get("/theme").header("x-requested-with", "XMLHttpRequest"),
        app.get("/theme").header("purpose", "prefetch"),
        app.get("/theme").header("sec-purpose", "prefetch;prerender"),
        app.post("/echo"),
        app.get("/no-such-page"),
    ] {
        let first = app.get("/show").await;
        request.with_cookies_from(&first).await;
        app.get("/previous")
            .with_cookies_from(&first)
            .await
            .assert_see("http://localhost/show");
    }
}

fn origin_only_app() -> Application {
    Application::configure()
        .replace_env(Env::default())
        .with_config(|config, _| configure(config, Driver::Memory))
        .with_routing(|routing, _| {
            routing.web(routes);
        })
        .with_middleware(|middleware, _| {
            middleware.replace(PreventRequestForgery::new().origin_only());
        })
        .create()
}

#[tokio::test]
async fn origin_only_protection_rejects_cross_site_requests_and_sets_no_token() {
    let app = origin_only_app();

    cross_site(&app)
        .await
        .assert_forbidden()
        .assert_header_missing("x-csrf-error");
    app.post("/echo").await.assert_ok();
    assert!(app.get("/show").await.cookie("XSRF-TOKEN").is_none());
}

#[tokio::test]
async fn input_is_trimmed_and_empty_strings_become_null() {
    app(Driver::Memory)
        .post("/echo")
        .json(json!({ "name": "  Taylor ", "bio": "", "password": " secret " }))
        .await
        .assert_json(json!({ "name": "Taylor", "bio": null, "password": " secret " }));
}

#[tokio::test]
async fn query_parameters_are_transformed_like_input() {
    let app = app(Driver::Memory);

    app.get("/query?name=%20Taylor%20")
        .await
        .assert_json(json!({ "name": "Taylor" }));
    app.get("/query?name=").await.assert_json(json!({ "name": null }));
}

#[tokio::test]
async fn removed_middleware_doesnt_run() {
    let untrimmed = Application::configure()
        .replace_env(Env::default())
        .with_config(|config, _| configure(config, Driver::Memory))
        .with_routing(|routing, _| {
            routing.web(routes);
        })
        .with_middleware(|middleware, _| {
            middleware.remove::<TrimStrings>();
        })
        .create();

    untrimmed
        .post("/echo")
        .json(json!({ "name": " Taylor " }))
        .await
        .assert_json(json!({ "name": " Taylor " }));
}

#[tokio::test]
async fn forwarded_headers_are_ignored_without_trusted_proxies() {
    app(Driver::Memory)
        .get("/url")
        .header("x-forwarded-proto", "https")
        .header("x-forwarded-host", "evil.example")
        .await
        .assert_see("http://localhost/home");
}

#[tokio::test]
async fn web_routes_need_an_encryption_key() {
    let app = Application::configure()
        .replace_env(Env::default())
        .with_config(|config, _| {
            config.app.key = None;
            config.app.debug = true;
        })
        .with_routing(|routing, _| {
            routing.web(routes);
        })
        .create();

    app.get("/show")
        .header("accept", "application/json")
        .await
        .assert_internal_server_error()
        .assert_json(json!({ "message": "no application encryption key has been specified; run `cargo run -- key:generate` to create one" }));
}

#[tokio::test]
async fn routes_can_opt_out_of_group_middleware() {
    let app = Application::configure()
        .replace_env(Env::default())
        .with_config(|config, _| configure(config, Driver::Memory))
        .with_routing(|routing, _| {
            routing.web(|route: &mut Router| {
                route.post("/protected", || async { "protected" });
                route
                    .post("/webhook", || async { "received" })
                    .without_middleware::<PreventRequestForgery>();
            });
        })
        .create();

    app.post("/protected")
        .header("sec-fetch-site", "cross-site")
        .await
        .assert_status(403);
    app.post("/webhook")
        .header("sec-fetch-site", "cross-site")
        .await
        .assert_ok();
}

#[tokio::test]
async fn groups_opt_their_routes_out_of_middleware() {
    struct Stamp;
    impl Middleware for Stamp {
        async fn handle(&self, request: Request, next: Next) -> laravel::Result<Response> {
            Ok(next.run(request).await.with_header("x-stamp", "yes"))
        }
    }

    let app = Application::configure()
        .replace_env(Env::default())
        .with_config(|config, _| configure(config, Driver::Memory))
        .with_routing(|routing, _| {
            routing.web(|route: &mut Router| {
                route.middleware(Stamp).group(|route| {
                    route.post("/protected", || async { "protected" });
                    route
                        .prefix("/hooks")
                        .without_middleware::<PreventRequestForgery>()
                        .without_middleware::<Stamp>()
                        .group(|route| {
                            route.post("/stripe", || async { "stripe" });
                            route.prefix("/nested").group(|route| {
                                route.post("/", || async { "nested" });
                            });
                            route.resource("events", Resource::new().store(|| async { "stored" }));
                            route.view("/about", "about");
                        });
                });
            });
        })
        .create();

    app.post("/protected")
        .header("sec-fetch-site", "cross-site")
        .await
        .assert_status(403);
    for (uri, body) in [
        ("/hooks/stripe", "stripe"),
        ("/hooks/nested", "nested"),
        ("/hooks/events", "stored"),
    ] {
        app.post(uri)
            .header("sec-fetch-site", "cross-site")
            .await
            .assert_ok()
            .assert_see(body)
            .assert_header_missing("x-stamp");
    }

    app.post("/protected").await.assert_header("x-stamp", "yes");
    app.get("/hooks/about").await.assert_header_missing("x-stamp");
}

#[tokio::test]
async fn fallbacks_handle_the_uris_under_their_groups_prefix() {
    let app = Application::configure()
        .replace_env(Env::default())
        .with_config(|config, _| configure(config, Driver::Memory))
        .with_routing(|routing, _| {
            routing
                .web(|route: &mut Router| {
                    route.get("/", || async { "home" });
                    route.fallback(|| async { "web fallback" });
                    route.prefix("/admin").group(|route| {
                        route.fallback(|| async { "admin fallback" });
                    });
                })
                .api(|route: &mut Router| {
                    route.fallback(|| async { "api fallback" });
                });
        })
        .create();

    app.get("/nowhere").await.assert_see("web fallback");
    app.get("/admin/nowhere/deeper").await.assert_see("admin fallback");
    app.get("/api/nowhere").await.assert_see("api fallback");
    app.get("/api").await.assert_see("api fallback");
    app.get("/").await.assert_see("home");
}

#[tokio::test]
async fn fallback_routes_run_their_groups_middleware() {
    let app = Application::configure()
        .replace_env(Env::default())
        .with_config(|config, _| configure(config, Driver::Memory))
        .with_routing(|routing, _| {
            routing.web(|route: &mut Router| {
                route.fallback(|| async { laravel::abort(404) });
            });
        })
        .create();

    let response = app.get("/nowhere").await;

    response.assert_not_found();
    assert!(
        response.cookie("XSRF-TOKEN").is_some(),
        "the web group should run for the fallback"
    );
}

#[tokio::test]
async fn only_get_and_head_requests_reach_fallbacks() {
    let app = Application::configure()
        .replace_env(Env::default())
        .with_config(|config, _| configure(config, Driver::Memory))
        .with_routing(|routing, _| {
            routing
                .web(|route: &mut Router| {
                    route.fallback(|| async { "web fallback" });
                })
                .api(|route: &mut Router| {
                    route.get("/version", || async { "1" });
                });
        })
        .create();

    // A cross-site form posted to a missing page isn't refused for its CSRF token...
    app.post("/missing")
        .header("sec-fetch-site", "cross-site")
        .await
        .assert_not_found()
        .assert_dont_see("web fallback")
        .assert_cookie_missing("XSRF-TOKEN");
    app.request(laravel::http::Method::HEAD, "/missing").await.assert_ok();

    // Under the API prefix, the framework's fallback answers every method with JSON...
    for response in [
        app.get("/api/missing").await,
        app.post("/api/missing").header("sec-fetch-site", "cross-site").await,
        app.delete("/api").await,
    ] {
        response
            .assert_not_found()
            .assert_json(json!({ "message": "Not Found" }))
            .assert_cookie_missing("laravel_session");
    }
}

#[tokio::test]
async fn api_routes_refuse_other_methods_with_json() {
    let app = |domain: Option<&'static str>| {
        Application::configure()
            .replace_env(Env::from_iter([("APP_ENV", "testing")]))
            .with_config(|config, _| configure(config, Driver::Memory))
            .with_routing(move |routing, _| {
                routing
                    .web(|route: &mut Router| {
                        route.get("/about", || async { "about" });
                    })
                    .api(move |route: &mut Router| {
                        route.get("/version", || async { "1" });
                        if let Some(domain) = domain {
                            route.domain(domain).group(|route| {
                                route.get("/users", || async { "users" });
                            });
                        }
                    });
            })
            .create()
    };

    // One host, where Axum answers the wrong method, and several, where the dispatcher does...
    for (app, host) in [
        (app(None), None),
        (app(Some("admin.example.com")), Some("admin.example.com")),
    ] {
        let with_host = |request: TestRequest| match host {
            Some(host) => request.header("host", host),
            None => request,
        };
        with_host(app.post("/api/version"))
            .await
            .assert_status(405)
            .assert_json(json!({ "message": "Method Not Allowed" }));
        with_host(app.request(laravel::http::Method::OPTIONS, "/api/version"))
            .await
            .assert_ok();
        with_host(app.post("/about"))
            .await
            .assert_status(405)
            .assert_header("content-type", "text/html; charset=utf-8");
    }
}

fn cookie_session_app(env: laravel::config::app::Environment) -> (Application, Arc<std::sync::Mutex<Vec<String>>>) {
    let reported = Arc::new(std::sync::Mutex::new(Vec::new()));
    let reports = Arc::clone(&reported);
    let app = Application::configure()
        .replace_env(Env::default())
        .with_config(move |config, _| {
            configure(config, Driver::Cookie);
            config.app.env = env;
        })
        .with_errors(move |errors, _| {
            errors.report_all(move |error| reports.lock().unwrap().push(error.to_string()));
        })
        .with_routing(|routing, _| {
            routing.web(|route: &mut Router| {
                route.post("/notes", |session: Session, request: Request| async move {
                    #[laravel::query]
                    struct Length {
                        #[default]
                        length: usize,
                    }
                    let length = request.query::<Length>().await.map_or(0, |query| query.length);
                    session.flash("_old_input", json!({ "body": "x".repeat(length) }));
                    "saved"
                });
            });
        })
        .create();

    (app, reported)
}

#[tokio::test]
async fn cookie_sessions_too_large_for_browsers_fail_requests_in_tests() {
    let (app, reported) = cookie_session_app(laravel::config::app::Environment::Testing);

    app.post("/notes?length=1500").await.assert_ok();
    app.post("/notes?length=2000").await.assert_status(500);

    let reported = reported.lock().unwrap();
    assert!(
        reported
            .iter()
            .any(|error| error.contains("browsers ignore cookies over 4096 bytes")),
        "{reported:?}"
    );
}

#[tokio::test]
async fn cookie_sessions_too_large_for_browsers_are_reported_in_production() {
    let (app, reported) = cookie_session_app(laravel::config::app::Environment::Production);

    app.post("/notes?length=2000").await.assert_ok();

    // Payloads whose plaintext alone exceeds 4096 bytes skip encryption and omit the unusable cookie.
    let huge = app.post("/notes?length=10000").await;
    huge.assert_ok();
    assert!(received_cookie(&huge, "laravel_session").is_none());

    let reported = reported.lock().unwrap();
    assert!(
        reported
            .iter()
            .any(|error| error.contains("browsers ignore cookies over 4096 bytes")),
        "{reported:?}"
    );
}

#[tokio::test]
async fn validation_redirects_bound_old_input_and_still_scrub_passwords() {
    #[derive(serde::Deserialize, laravel::validation::Validate)]
    #[validate(anyone)]
    struct Signup {
        #[validate(required, email)]
        email: String,
        password: laravel::hash::Password,
    }

    let app = Application::configure()
        .replace_env(Env::default())
        .with_config(|config, _| configure(config, Driver::Memory))
        .with_routing(|routing, _| {
            routing.web(|route: &mut Router| {
                route.get("/signup", || async { "form" });
                route.post("/signup", |Valid(form): Valid<Signup>| async move { form.email });
            });
        })
        .create();

    let page = app.get("/signup").await;
    let xsrf = received_cookie(&page, "XSRF-TOKEN").unwrap();

    // Build 1,000 deeply nested fields (64 levels deep) alongside a password and invalid email.
    let mut fields = vec![
        ("email".to_owned(), "bad".to_owned()),
        ("password".to_owned(), "super-secret".to_owned()),
    ];
    let chain = "[a]".repeat(60);
    for i in 0..998 {
        fields.push((format!("f{i}{chain}"), "1".to_owned()));
    }

    let redirect = app
        .post("/signup")
        .with_cookies_from(&page)
        .header("x-xsrf-token", &xsrf)
        .form(fields)
        .await;

    redirect
        .assert_redirect_to("http://localhost/signup")
        .assert_session_has("_old_input.email", "bad")
        .assert_session_missing("_old_input.password");
    let old = redirect.session("_old_input").expect("_old_input").to_string();
    assert!(!old.contains("super-secret"));
    assert!(old.len() < 300 * 1024, "old input grew to {} bytes", old.len());
}

#[tokio::test]
async fn flushing_the_session_keeps_its_csrf_token() {
    let app = Application::configure()
        .replace_env(Env::default())
        .with_config(|config, _| configure(config, Driver::Memory))
        .with_routing(|routing, _| {
            routing.web(|route: &mut Router| {
                route.post("/flush", |session: Session| async move {
                    session.flush();
                });
                route.post("/echo", echo);
            });
        })
        .create();
    let flushed = app.post("/flush").await;
    let xsrf = received_cookie(&flushed, "XSRF-TOKEN").unwrap();

    cross_site(&app)
        .with_cookies_from(&flushed)
        .header("x-xsrf-token", &xsrf)
        .await
        .assert_ok();
}
