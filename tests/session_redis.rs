//! The Redis session driver, against the server in `LARAVEL_TEST_REDIS_URL`.

use laravel::Application;
use laravel::config::Env;
use laravel::config::redis::ConnectionConfig;
use laravel::config::session::Driver;
use laravel::crypt::{Cipher, Encrypter};
use laravel::redis::{Commands, RedisManager, client};
use laravel::testing::MakesHttpRequests;
use serde_json::json;

use crate::session_stores::{self, Gate};
use crate::support::redis::{key, server};

fn application(prefix: &str) -> Application {
    let (url, prefix) = (server(), prefix.to_owned());

    Application::configure()
        .replace_env(Env::default())
        .with_config(move |config, _| {
            config.app.key = Some(Encrypter::generate_key(Cipher::Aes256Cbc));
            config.cache.prefix = prefix;
            config
                .redis
                .add_connection("default", ConnectionConfig::new(url.clone()).database(15));
            config
                .redis
                .add_connection("sessions", ConnectionConfig::new(url).database(14));
            config.session.driver = Driver::Redis;
            config.session.connection = Some("sessions".into());
        })
        .with_services(|app| {
            app.instance(Gate::default());
        })
        .with_routing(|routing, _| {
            routing.web(session_stores::routes);
        })
        .create()
}

#[tokio::test]
#[ignore = "requires LARAVEL_TEST_REDIS_URL pointing to a disposable Redis server"]
async fn sessions_are_kept_on_the_session_connection_for_their_lifetime() -> laravel::Result<()> {
    let prefix = key("sessions");
    let app = application(&prefix);
    let redis = app.resolve::<RedisManager>().await;
    let (mut sessions, mut default) = (redis.connection("sessions")?, redis.connection("default")?);

    let first = app.post("/remember").json(json!({ "name": "Taylor" })).await;
    let id = first.text();
    let stored = format!("{prefix}{id}");

    app.get("/show")
        .with_cookies_from(&first)
        .await
        .assert_json(json!({ "id": id, "name": "Taylor" }));
    assert!(sessions.exists(stored.as_str()).await?);
    assert!(!default.exists(stored.as_str()).await?);
    let expires_in: i64 = client::cmd("PTTL")
        .arg(stored.as_str())
        .query_async(&mut sessions)
        .await?;
    assert!(
        (119 * 60 * 1000..=120 * 60 * 1000).contains(&expires_in),
        "{expires_in}"
    );

    let login = app.post("/login").with_cookies_from(&first).await;
    let login_id = login.text();
    assert_ne!(login_id, id);
    assert!(
        !sessions.exists(stored.as_str()).await?,
        "regenerating destroys the old ID's session"
    );
    app.get("/show")
        .with_cookies_from(&login)
        .await
        .assert_json(json!({ "id": login_id, "name": "Taylor" }));

    session_stores::assert_logout_during_request(&app, &login).await;
    assert!(
        !sessions.exists(format!("{prefix}{login_id}").as_str()).await?,
        "a request in flight during logout doesn't store the invalidated session again"
    );
    app.get("/show")
        .with_cookies_from(&first)
        .await
        .assert_json_path("name", json!(null))
        .assert_json_path_where("id", |fresh: String| fresh != id);

    Ok(())
}
