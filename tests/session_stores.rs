use laravel::Application;
use laravel::config::Env;
use laravel::config::session::Driver;
use laravel::crypt::{Cipher, Encrypter};
use laravel::http::Request;
use laravel::routing::Router;
use laravel::session::Session;
use laravel::testing::{MakesHttpRequests, TestResponse};
use rstest::rstest;
use serde_json::json;
use tokio::sync::Notify;

use crate::support::TempDir;

/// Holds `/slow` requests after they've read the session, until the test releases them.
#[derive(Default)]
pub(super) struct Gate {
    started: Notify,
    release: Notify,
}

fn application(driver: Driver, sessions: &TempDir) -> Application {
    let sessions = sessions.to_path_buf();

    Application::configure()
        .replace_env(Env::default())
        .with_config(move |config, _| {
            config.app.key = Some(Encrypter::generate_key(Cipher::Aes256Cbc));
            config.session.driver = driver;
            config.session.files = sessions;
        })
        .with_services(|app| {
            app.instance(Gate::default());
        })
        .with_routing(|routing, _| {
            routing.web(routes);
        })
        .create()
}

pub(super) fn routes(route: &mut Router) {
    #[derive(serde::Deserialize, laravel::validation::Validate)]
    struct Remembered {
        #[serde(default)]
        name: String,
    }

    route.post("/remember", |session: Session, request: Request| async move {
        session.put("name", request.parse::<Remembered>()?.name);
        Ok::<_, laravel::Error>(session.id())
    });
    route.get("/show", |session: Session| async move {
        laravel::http::Json(json!({ "id": session.id(), "name": session.get::<String>("name") }))
    });
    route.get("/id", |session: Session| async move { session.id() });
    route.get("/slow", |session: Session| async move {
        let gate = laravel::resolve::<Gate>().await?;
        gate.started.notify_one();
        gate.release.notified().await;
        Ok::<_, laravel::Error>(session.id())
    });
    route.post("/login", |session: Session| async move {
        session.regenerate()?;
        Ok::<_, laravel::Error>(session.id())
    });
    route.post("/logout", |session: Session| async move {
        session.invalidate()?;
        Ok::<_, laravel::Error>(session.id())
    });
}

pub(super) async fn assert_logout_during_request(app: &Application, login: &TestResponse) -> String {
    let gate = app.resolve::<Gate>().await;
    let (slow, logout) = tokio::join!(app.get("/slow").with_cookies_from(login), async {
        gate.started.notified().await;
        let logout = app.post("/logout").with_cookies_from(login).await;
        gate.release.notify_one();
        logout
    });

    slow.assert_ok();
    logout.assert_ok();
    let login_id = login.text();
    let new_id = logout.text();
    assert_eq!(slow.text(), login_id);
    assert_ne!(new_id, login_id);

    app.get("/show")
        .with_cookies_from(&slow)
        .await
        .assert_json_path("name", json!(null))
        .assert_json_path_where("id", |fresh: String| fresh != login_id);

    new_id
}

#[rstest]
#[case::file(Driver::File)]
#[case::memory(Driver::Memory)]
#[tokio::test]
async fn a_request_in_flight_during_logout_does_not_store_the_session_again(#[case] driver: Driver) {
    let sessions = TempDir::new("session-stores");
    let app = application(driver, &sessions);
    let first = app.post("/remember").json(json!({ "name": "Taylor" })).await;
    let login = app.post("/login").with_cookies_from(&first).await;
    app.get("/show")
        .with_cookies_from(&login)
        .await
        .assert_json(json!({ "id": login.text(), "name": "Taylor" }));

    assert_logout_during_request(&app, &login).await;
}

#[rstest]
#[case::file(Driver::File)]
#[case::memory(Driver::Memory)]
#[tokio::test]
async fn a_session_id_the_store_does_not_hold_is_replaced(#[case] driver: Driver) {
    let sessions = TempDir::new("session-stores");
    let app = application(driver, &sessions);

    let chosen = "a".repeat(40);
    assert_ne!(app.get("/id").cookie("laravel_session", &chosen).await.text(), chosen);

    let guest = app.get("/id").await;
    app.post("/login").with_cookies_from(&guest).await.assert_ok();
    assert_ne!(app.get("/id").with_cookies_from(&guest).await.text(), guest.text());
}
