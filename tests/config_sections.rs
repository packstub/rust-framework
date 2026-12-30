use std::time::Duration;

use laravel::Application;
use laravel::config::app::App;
use laravel::config::cors::Cors;
use laravel::config::server::Server;
use laravel::config::{self, Config, Env, Section};
use laravel::container::{Inject, singleton};
use laravel::foundation::{ApplicationBuilder, ServiceProvider, StartupError};
use laravel::testing::MakesHttpRequests;
use laravel::time::{ExactDuration, ToSpan};

#[derive(Debug, Clone, PartialEq, Section)]
pub struct Services {
    #[env("STRIPE_KEY", required)]
    pub stripe_key: String,
    #[env("MAILGUN_DOMAIN")]
    pub mailgun_domain: Option<String>,
    #[env("SERVICES_TIMEOUT", seconds, default = 10)]
    pub timeout: Duration,
    #[env("SERVICES_CACHE_FOR", minutes)]
    pub cache_for: Option<ExactDuration>,
    #[env("SERVICES_LOG_LEVEL", "LOG_LEVEL", default = "info")]
    pub log_level: String,
    #[env("WEBHOOK_SOURCES", separator = ",", default = vec!["stripe".to_owned()])]
    pub webhook_sources: Vec<String>,
    #[env("WEBHOOK_TAGS", separator = "|")]
    pub webhook_tags: Vec<String>,
    #[env(with = region_from_env, default = "us")]
    pub region: String,
    #[section(default = 3)]
    pub retries: u8,
}

fn region_from_env(env: &Env) -> Option<String> {
    env.get::<String>("SERVICES_REGION").map(|region| region.to_lowercase())
}

#[test]
fn derived_sections_start_from_their_declared_defaults() {
    assert_eq!(
        Services::default(),
        Services {
            stripe_key: String::new(),
            mailgun_domain: None,
            timeout: Duration::from_secs(10),
            cache_for: None,
            log_level: "info".to_owned(),
            webhook_sources: vec!["stripe".to_owned()],
            webhook_tags: Vec::new(),
            region: "us".to_owned(),
            retries: 3,
        }
    );
}

#[test]
fn derived_sections_read_each_variable_over_its_default() {
    let env = Env::from_iter([
        ("STRIPE_KEY", "sk_test"),
        ("MAILGUN_DOMAIN", "mg.example.com"),
        ("SERVICES_TIMEOUT", "30"),
        ("SERVICES_CACHE_FOR", "5"),
        ("LOG_LEVEL", "debug"),
        ("WEBHOOK_SOURCES", "stripe, github,"),
        ("WEBHOOK_TAGS", "a|b"),
        ("SERVICES_REGION", "EU"),
    ]);

    let services = Services::from_env(&env);

    assert_eq!(
        services,
        Services {
            stripe_key: "sk_test".to_owned(),
            mailgun_domain: Some("mg.example.com".to_owned()),
            timeout: Duration::from_secs(30),
            cache_for: Some(5.minutes().into()),
            log_level: "debug".to_owned(),
            webhook_sources: vec!["stripe".to_owned(), "github".to_owned()],
            webhook_tags: vec!["a".to_owned(), "b".to_owned()],
            region: "eu".to_owned(),
            retries: 3,
        }
    );
    env.validate().unwrap();
}

#[test]
fn the_first_variable_set_wins() {
    let env = Env::from_iter([
        ("STRIPE_KEY", "sk"),
        ("SERVICES_LOG_LEVEL", "warn"),
        ("LOG_LEVEL", "debug"),
    ]);

    assert_eq!(Services::from_env(&env).log_level, "warn");
}

fn configure(env: Env) -> ApplicationBuilder {
    Application::configure().replace_env(env).with_providers(|providers| {
        providers.add(DiscoveringProvider);
    })
}

struct DiscoveringProvider;

impl ServiceProvider for DiscoveringProvider {
    fn config(&self, config: &mut Config, env: &Env) {
        config.discover(env!("CARGO_CRATE_NAME"), env);
    }
}

#[test]
fn invalid_and_missing_required_values_stop_the_application_listing_every_one() {
    let error = configure(Env::from_iter([
        ("SERVICES_TIMEOUT", "soon"),
        ("SERVICES_CACHE_FOR", "-1"),
    ]))
    .try_create()
    .unwrap_err();

    let StartupError::Env(error) = error else {
        panic!("expected invalid environment variables, got {error:?}");
    };
    let message = error.to_string();
    for problem in [
        "`STRIPE_KEY` is required, but isn't set",
        "`SERVICES_TIMEOUT` is set to `soon`, which is invalid",
        "`SERVICES_CACHE_FOR` is set to `-1`, which is invalid",
    ] {
        assert!(message.contains(problem), "{problem}\n{message}");
    }
}

#[test]
fn replacing_a_section_drops_the_variables_it_required() {
    let app = configure(Env::default())
        .with_config(|config, _| {
            config.set(Services {
                stripe_key: "sk_config_file".to_owned(),
                ..Services::default()
            });
        })
        .try_create()
        .unwrap();

    assert_eq!(app.config().section::<Services>().stripe_key, "sk_config_file");
}

#[test]
fn changing_one_setting_keeps_the_section_s_missing_variables() {
    let error = configure(Env::default())
        .with_config(|config, _| {
            config.section_mut::<Services>().retries = 5;
        })
        .try_create()
        .unwrap_err();

    let StartupError::Env(error) = error else {
        panic!("expected invalid environment variables, got {error:?}");
    };
    assert!(
        error.to_string().contains("`STRIPE_KEY` is required, but isn't set"),
        "{error}"
    );
}

pub struct Stripe {
    key: String,
}

#[singleton]
async fn stripe(services: Section<Services>) -> laravel::Result<Stripe> {
    Ok(Stripe {
        key: services.stripe_key.clone(),
    })
}

#[tokio::test]
async fn discovered_sections_are_set_before_config_files_and_read_like_any_other() {
    let app = configure(Env::from_iter([("STRIPE_KEY", "sk_env"), ("SERVICES_TIMEOUT", "30")]))
        .with_config(|config, _| {
            config.section_mut::<Services>().stripe_key = "sk_config_file".to_owned();
        })
        .with_services(|app| {
            app.discover(env!("CARGO_CRATE_NAME"));
        })
        .with_routing(|routing, _| {
            routing.routes(|route| {
                route.get(
                    "/services",
                    |services: Section<Services>, stripe: Inject<Stripe>| async move {
                        format!("{} {} {:?}", services.stripe_key, stripe.key, services.timeout)
                    },
                );
            });
        })
        .create();

    app.get("/services")
        .await
        .assert_ok()
        .assert_see("sk_config_file sk_config_file 30s");
}

#[test]
fn sections_are_only_discovered_for_crates_that_opt_in() {
    let app = Application::configure().replace_env(Env::default()).create();

    assert!(app.config().get::<Services>().is_none());
}

#[test]
fn built_in_sections_keep_their_variables_and_defaults() {
    let config = Config::from_env(&Env::from_iter([
        ("APP_URL", "https://example.com/"),
        ("APP_PREVIOUS_KEYS", "base64:a, base64:b"),
        ("SESSION_LIFETIME", "30"),
        ("SERVER_SHUTDOWN_TIMEOUT", "5"),
    ]));

    assert_eq!(config.app.url, "https://example.com");
    assert_eq!(config.app.previous_keys, ["base64:a", "base64:b"]);
    assert_eq!(config.session.lifetime, Duration::from_mins(30));
    assert_eq!(config.server.shutdown_timeout, Duration::from_secs(5));
    assert_eq!(config.session.cookie, "laravel_session");
    assert_eq!(config.server.port, 8000);
    assert_eq!(config.session.files.to_str(), Some("storage/framework/sessions"));

    let named = Config::from_env(&Env::from_iter([("APP_NAME", "My App")]));
    assert_eq!(named.session.cookie, "my_app_session");
}

#[config::section]
fn cors() -> Cors {
    Cors {
        paths: vec!["api/*".to_owned()],
        ..Cors::default()
    }
}

#[test]
fn section_functions_replace_framework_sections_before_config_files() {
    let app = configure(Env::from_iter([("STRIPE_KEY", "sk")]))
        .with_config(|config, _| {
            config.cors.paths.push("webhooks/*".to_owned());
        })
        .create();

    assert_eq!(app.config().cors.paths, ["api/*", "webhooks/*"]);
}

#[tokio::test]
async fn framework_sections_are_read_and_set_like_the_application_s_own() {
    let app = Application::configure()
        .replace_env(Env::from_iter([("APP_NAME", "Shop")]))
        .with_config(|config, _| {
            config.set(Server {
                port: 9000,
                ..Server::default()
            });
            config.section_mut::<App>().name.push_str(" Admin");
        })
        .with_routing(|routing, _| {
            routing.routes(|route| {
                route.get("/name", |app: Section<App>| async move { app.name.clone() });
            });
        })
        .create();

    assert_eq!(app.config().server.port, 9000);
    assert_eq!(app.config().section::<Server>().port, 9000);
    assert_eq!(
        app.config().get::<App>().map(|app| app.name.as_str()),
        Some("Shop Admin")
    );
    app.get("/name").await.assert_ok().assert_see("Shop Admin");
}

#[test]
fn separator_fields_split_string_defaults() {
    #[derive(Debug, PartialEq, Section)]
    struct Proxies {
        #[env("TRUSTED_PROXIES", separator = ",", default = "10.0.0.0/8, 127.0.0.1/32, ")]
        trusted: Vec<String>,
        #[env("OPTIONAL_ORIGINS", separator = "|", default = "https://a.test|https://b.test")]
        origins: Option<Vec<String>>,
    }

    assert_eq!(
        Proxies::default(),
        Proxies {
            trusted: vec!["10.0.0.0/8".to_owned(), "127.0.0.1/32".to_owned()],
            origins: Some(vec!["https://a.test".to_owned(), "https://b.test".to_owned()]),
        }
    );

    let from_empty = Proxies::from_env(&Env::default());
    assert_eq!(from_empty, Proxies::default());

    let from_env = Proxies::from_env(&Env::from_iter([
        ("TRUSTED_PROXIES", "192.168.0.0/16"),
        ("OPTIONAL_ORIGINS", "https://override.test"),
    ]));
    assert_eq!(
        from_env,
        Proxies {
            trusted: vec!["192.168.0.0/16".to_owned()],
            origins: Some(vec!["https://override.test".to_owned()]),
        }
    );
}
