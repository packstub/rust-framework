use laravel::Application;
use laravel::config::{Config, Env};
use laravel::crypt::{Cipher, Encrypter};
use laravel::foundation::StartupError;
use laravel::http::Request;
use laravel::routing::{Router, Routing};
use laravel::testing::MakesHttpRequests;

use crate::support::TempDir;

struct Billing {
    currency: String,
}

fn billing(config: &mut Config, env: &Env) {
    config.set(Billing {
        currency: env.get("BILLING_CURRENCY").unwrap_or_else(|| "usd".to_owned()),
    });
}

fn session_routes(routing: &mut Routing, _: &Config) {
    routing.web(|route: &mut Router| {
        route.get("/remember", |request: Request| async move {
            request.session()?.put("name", "Taylor");
            Ok::<_, laravel::Error>(())
        });
    });
}

#[tokio::test]
async fn testing_applications_fill_unset_defaults_with_their_own_key() {
    let dir = TempDir::new("config-empty");

    let configure = || Application::configure().for_testing(&dir).with_routing(session_routes);
    let app = configure().create();
    let other = configure().create();

    assert!(app.config().app.debug);
    assert_eq!(app.config().app.base_path, *dir);
    assert_eq!(app.config().hashing.rounds, 4);
    assert_ne!(app.config().app.key, other.config().app.key);
    app.get("/remember").await.assert_ok();
}

#[test]
fn testing_applications_read_dotenv_and_prefer_env_testing_with_code_overrides() {
    let dir = TempDir::new("config-dotenv");

    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    std::fs::write(
        dir.join(".env"),
        format!(
            "APP_NAME=Acme\n\
             APP_ENV=local\n\
             APP_KEY={key}\n\
             BCRYPT_ROUNDS=12\n\
             CACHE_STORE=database\n\
             BILLING_CURRENCY=eur\n"
        ),
    )
    .unwrap();

    let app = Application::configure()
        .for_testing(&dir)
        .with_envs([("CACHE_STORE", "memory"), ("BCRYPT_ROUNDS", "4")])
        .with_config(billing)
        .create();

    assert_eq!(app.config().app.name, "Acme");
    assert_eq!(app.config().app.env, laravel::config::app::Environment::Testing);
    assert_eq!(app.config().app.key.as_deref(), Some(key.as_str()));
    assert_eq!(app.config().cache.default, "memory");
    assert_eq!(app.config().hashing.rounds, 4);
    assert_eq!(app.config().section::<Billing>().currency, "eur");

    let from_dotenv = Application::configure().for_testing(&dir).create();
    assert_eq!(from_dotenv.config().cache.default, "database");
    assert_eq!(from_dotenv.config().hashing.rounds, 12);

    // `.env.testing` replaces `.env` when present, and blank `APP_KEY=` falls back to a fresh key...
    std::fs::write(
        dir.join(".env.testing"),
        "APP_NAME=\"Acme Testing\"\nAPP_KEY=\nBILLING_CURRENCY=gbp\n",
    )
    .unwrap();
    let from_env_testing = Application::configure().for_testing(&dir).with_config(billing).create();

    assert_eq!(from_env_testing.config().app.name, "Acme Testing");
    assert_eq!(from_env_testing.config().section::<Billing>().currency, "gbp");
    assert!(from_env_testing.config().app.key.is_some());
    assert_ne!(from_env_testing.config().app.key.as_deref(), Some(key.as_str()));
    assert_eq!(from_env_testing.config().hashing.rounds, 4);
}

#[test]
fn extra_variables_replace_the_environment_in_any_order() {
    let app = Application::configure()
        .with_envs([("APP_NAME", "Bookings"), ("BCRYPT_ROUNDS", "10")])
        .for_testing(".")
        .with_env("APP_DEBUG", "false")
        .create();

    assert_eq!(app.config().app.name, "Bookings");
    assert_eq!(app.config().hashing.rounds, 10);
    assert!(!app.config().app.debug);

    let error = Application::configure()
        .for_testing(".")
        .with_env("APP_DEBUG", "maybe")
        .try_create()
        .expect_err("an invalid variable stops the application");
    assert!(matches!(error, StartupError::Env(_)));
}

#[tokio::test]
async fn the_configuration_is_read_from_anywhere_in_the_application() {
    fn currency() -> String {
        laravel::config().section::<Billing>().currency.clone()
    }

    let app = Application::configure()
        .replace_env(Env::from_iter([("APP_NAME", "Billing"), ("BILLING_CURRENCY", "eur")]))
        .with_config(billing)
        .with_routing(|routing, _| {
            routing.routes(|route: &mut Router| {
                route.get("/", || async {
                    format!("{} in {}", laravel::config().app.name, currency())
                });
            });
        })
        .create();

    app.get("/").await.assert_see("Billing in eur");
    assert_eq!(app.scope(async || { currency() }).await, "eur");
}

#[test]
#[should_panic(expected = "`laravel::config()` can only be used inside the application")]
fn the_configuration_isnt_there_outside_the_application() {
    let _ = laravel::config();
}

#[test]
fn invalid_variables_stop_the_application_listing_every_one() {
    let error = Application::configure()
        .replace_env(Env::from_iter([
            ("APP_DEBUG", "maybe"),
            ("SESSION_LIFETIME", "forever"),
        ]))
        .try_create()
        .expect_err("creating the application should fail");

    assert!(matches!(error, StartupError::Env(_)), "{error:?}");

    let message = error.to_string();
    assert!(message.starts_with("the environment is invalid:"), "{message}");
    assert!(message.contains("`APP_DEBUG` is set to `maybe`"), "{message}");
    assert!(message.contains("`SESSION_LIFETIME` is set to `forever`"), "{message}");
}

#[test]
fn missing_required_variables_stop_the_application_with_the_invalid_ones() {
    let error = Application::configure()
        .replace_env(Env::from_iter([("APP_DEBUG", "maybe")]))
        .with_config(|config, env| {
            config.set(Billing {
                currency: env.require("BILLING_CURRENCY"),
            });
        })
        .try_create()
        .expect_err("creating the application should fail");

    let message = error.to_string();
    assert!(message.contains("`APP_DEBUG` is set to `maybe`"), "{message}");
    assert!(
        message.contains("`BILLING_CURRENCY` is required, but isn't set"),
        "{message}"
    );
}

#[tokio::test]
async fn quotes_a_container_passes_along_are_removed() {
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let app = Application::configure()
        .replace_env(Env::from_iter([
            ("APP_NAME", "\"My App\"".to_owned()),
            ("APP_URL", "\"https://example.com\"".to_owned()),
            ("APP_KEY", format!("\"{key}\"")),
        ]))
        .with_routing(session_routes)
        .create();

    assert_eq!(app.config().app.name, "My App");
    assert_eq!(app.config().app.url, "https://example.com");
    assert!(app.encrypter().is_ok());

    let response = app.get("/remember").await;
    response.assert_ok();
    for name in ["my_app_session=", "XSRF-TOKEN="] {
        let cookie = response
            .headers()
            .get_all("set-cookie")
            .iter()
            .filter_map(|cookie| cookie.to_str().ok())
            .find(|cookie| cookie.starts_with(name))
            .unwrap_or_else(|| panic!("missing cookie: {name}"));
        assert!(cookie.contains("; Secure"), "{cookie}");
    }
}

#[test]
fn invalid_keys_dont_stop_the_application() {
    let app = Application::configure()
        .replace_env(Env::from_iter([("APP_KEY", "base64:not-a-key")]))
        .try_create()
        .expect("key:generate can repair the key");

    assert!(app.encrypter().is_err());
}
