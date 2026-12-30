use laravel::Application;
use laravel::config::Env;
use laravel::config::session::Driver;
use laravel::crypt::{Cipher, Encrypter};
#[cfg(feature = "minijinja")]
use laravel::http::StatusCode;
use laravel::http::{Json, Redirect, Request};
use laravel::routing::{Router, Routing};
use laravel::testing::MakesHttpRequests;
use laravel::validation::{Rule, Rules, Sometimes, Valid, Validate, ValidatesRequest, ValidationError, invalid};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::borrow::Borrow;
use std::sync::{Arc, Mutex};

use crate::support::Invalid;

#[derive(Debug, Deserialize, Serialize, Validate)]
#[validate(anyone)]
struct NewUser {
    #[validate(required, max_length(5))]
    name: String,
    #[validate(required)]
    email: String,
    nickname: Option<String>,
}

#[derive(Debug, Deserialize, Serialize, Validate)]
#[validate(anyone)]
struct Address {
    #[validate(required)]
    city: String,
    country: String,
}

// Without `#[serde(default)]`, so the framework's decoder tells a missing field from an empty one...
#[derive(Deserialize, Validate)]
#[validate(anyone)]
struct EditProfile {
    #[validate(required, max_length(5))]
    name: Sometimes<String>,
    #[validate(max_length(5))]
    bio: Sometimes<Option<String>>,
    nickname: Sometimes<String>,
    age: Sometimes<u8>,
}

async fn store(Valid(user): Valid<NewUser>) -> Json<NewUser> {
    Json(user)
}

async fn manual(request: Request) -> laravel::Result<Redirect> {
    let _: NewUser = request.validate().await?;
    Ok(Redirect::to("/done"))
}

async fn login() -> laravel::Result<Redirect> {
    invalid!(
        email => "These credentials do not match our records.",
        password => ["The password is too common.", "The password appeared in a data breach."],
        email => "Too many attempts.",
        "remember.device" => "Unknown device.",
    );
}

/// An application that registers `routes` as API routes.
fn api_app(routes: impl FnOnce(&mut Router) + 'static) -> Application {
    Application::configure()
        .replace_env(Env::default())
        .with_routing(move |routing, _| {
            routing.api(routes);
        })
        .create()
}

/// An application with an in-memory session, for tests that read flashed old input.
fn session_app(routes: impl FnOnce(&mut Routing) + 'static) -> Application {
    Application::configure()
        .replace_env(Env::default())
        .with_config(|config, _| {
            config.app.key = Some(Encrypter::generate_key(Cipher::Aes256Cbc));
            config.session.driver = Driver::Memory;
        })
        .with_routing(move |routing, _| routes(routing))
        .create()
}

/// How a scrubbing check submits its input: as a form, or as JSON from a browser.
enum Submit<'a> {
    Form(&'a [(&'a str, &'a str)]),
    Json(Value),
}

/// Submits `input` to a web route that validates `T` and expects a redirect back. Asserts that the
/// flashed old input keeps each of `kept`, and that neither it nor the request's `Debug` output
/// contains any of `secrets`.
async fn assert_scrubbed<T: DeserializeOwned + ValidatesRequest + Send + 'static>(
    input: Submit<'_>,
    kept: &[&str],
    secrets: &[&str],
) {
    let debug = Arc::new(Mutex::new(String::new()));
    let captured = debug.clone();
    let app = session_app(move |routing: &mut Routing| {
        routing.web(move |route: &mut Router| {
            route.post("/submit", move |request: Request| {
                let captured = captured.clone();
                async move {
                    let result = request.validate::<T>().await;
                    *captured.lock().unwrap() = format!("{request:?}");
                    result?;
                    Ok::<_, laravel::Error>("ok")
                }
            });
            route.get("/old", |request: Request| async move {
                Ok::<_, laravel::Error>(Json(request.session()?.get::<Value>("_old_input")))
            });
        });
    });
    let request = app.post("/submit").header("referer", "/form");
    let response = match input {
        Submit::Form(fields) => request.form(fields).await,
        Submit::Json(body) => {
            request
                .header("accept", "text/html")
                .header("content-type", "application/json")
                .body(body.to_string())
                .await
        }
    };
    response.assert_status(302);
    let old = app.get("/old").with_cookies_from(&response).await.assert_ok().text();
    let debug = debug.lock().unwrap().clone();
    for value in kept {
        assert!(old.contains(value), "old input dropped `{value}`: {old}");
    }
    for secret in secrets {
        assert!(!old.contains(secret), "old input leaked `{secret}`: {old}");
        assert!(!debug.contains(secret), "Request::Debug leaked `{secret}`: {debug}");
    }
}

fn app() -> Application {
    Application::configure()
        .replace_env(Env::default())
        .with_config(|config, _| {
            config.app.key = Some(Encrypter::generate_key(Cipher::Aes256Cbc));
            config.session.driver = Driver::Memory;
        })
        .with_errors(|errors, _| {
            errors.dont_flash(["ssn", "card.cvc"]);
        })
        .with_routing(|routing, _| {
            routing.api(|route: &mut Router| {
                route.post("/users", store);
                route.get("/users", store);
                route.post("/manual", manual);
                route.post("/login", login);
                route.post("/profile", |Valid(profile): Valid<EditProfile>| async move {
                    let missing: Vec<_> = [
                        ("name", profile.name.is_missing()),
                        ("bio", profile.bio.is_missing()),
                        ("nickname", profile.nickname.is_missing()),
                        ("age", profile.age.is_missing()),
                    ]
                    .into_iter()
                    .filter_map(|(name, missing)| missing.then_some(name))
                    .collect();
                    Json(json!({
                        "missing": missing,
                        "name": profile.name.present(),
                        "bio": profile.bio.present(),
                        "nickname": profile.nickname.present(),
                        "age": profile.age.present(),
                    }))
                });
                route.post(
                    "/addresses",
                    |Valid(address): Valid<Address>| async move { Json(address) },
                );
            });
            routing.web(|route: &mut Router| {
                route.post("/manual", manual);
                route.get("/form", |request: Request| async move {
                    Json(json!({
                        "errors": request.session().unwrap().get::<Value>("errors.default"),
                        "old": request.old::<String>("name"),
                    }))
                });
                route.post("/login", login);
            });
            routing.routes(|route: &mut Router| {
                route.post("/sessionless", store);
            });
        })
        .create()
}

#[tokio::test]
async fn typed_input_normalizes_and_accepts_unicode_and_nullable_fields() {
    app()
        .post("/api/users")
        .json(json!({ "name": " ééééé ", "email": " hi ", "nickname": " " }))
        .await
        .assert_ok()
        .assert_valid(&[])
        .assert_json(json!({ "name": "ééééé", "email": "hi", "nickname": null }));
}

#[tokio::test]
async fn valid_reads_only_the_body_and_ignores_query_parameters() {
    let app = app();
    app.get("/api/users?name=Alice&email=alice&nickname=")
        .await
        .assert_status(422)
        .assert_invalid(&["name", "email"]);
    app.post("/api/users?nickname=from_query")
        .form([("name", "Alice"), ("email", "alice")])
        .await
        .assert_ok()
        .assert_valid(&[])
        .assert_json(json!({ "name": "Alice", "email": "alice", "nickname": null }));
}

#[tokio::test]
async fn rules_and_decoding_errors_are_reported_together() {
    app()
        .post("/api/users")
        .json(json!({ "name": "longer", "email": 123, "nickname": [] }))
        .await
        .assert_status(422)
        .assert_invalid(&["name", "email", "nickname"])
        .assert_nothing_reported()
        .assert_json(json!({
            "message": "The name field must not be greater than 5 characters. (and 2 more errors)",
            "errors": {
                "name": ["The name field must not be greater than 5 characters."],
                "email": ["The email field must be a string."],
                "nickname": ["The nickname field must be a string."],
            }
        }));
}

#[tokio::test]
async fn blank_and_null_strings_without_rules_are_required() {
    let app = app();
    let required = json!({ "country": ["The country field is required."] });

    app.post("/api/addresses")
        .form([("city", "Paris"), ("country", "")])
        .await
        .assert_status(422)
        .assert_json_path("errors", &required);
    app.post("/api/addresses")
        .json(json!({ "city": "Paris", "country": null }))
        .await
        .assert_status(422)
        .assert_json_path("errors", &required);
    app.post("/api/addresses")
        .json(json!({ "city": "Paris", "country": 33 }))
        .await
        .assert_status(422)
        .assert_json_path("errors", json!({ "country": ["The country field must be a string."] }));
}

#[tokio::test]
async fn sometimes_fields_check_only_what_the_request_sends() {
    let app = app();

    app.post("/api/profile")
        .json(json!({}))
        .await
        .assert_ok()
        .assert_exact_json(json!({
            "missing": ["name", "bio", "nickname", "age"],
            "name": null, "bio": null, "nickname": null, "age": null,
        }));
    app.post("/api/profile")
        .json(json!({ "bio": null }))
        .await
        .assert_ok()
        .assert_exact_json(json!({
            "missing": ["name", "nickname", "age"],
            "name": null, "bio": null, "nickname": null, "age": null,
        }));
    app.post("/api/profile")
        .form([("name", "Ann"), ("bio", ""), ("nickname", "Tay"), ("age", "40")])
        .await
        .assert_ok()
        .assert_exact_json(json!({ "missing": [], "name": "Ann", "bio": null, "nickname": "Tay", "age": 40 }));
    app.post("/api/profile")
        .form([("name", ""), ("bio", "too long"), ("nickname", ""), ("age", "forty")])
        .await
        .assert_status(422)
        .assert_json_path(
            "errors",
            json!({
                "name": ["The name field is required."],
                "bio": ["The bio field must not be greater than 5 characters."],
                "nickname": ["The nickname field is required."],
                "age": ["The age field must be an integer."],
            }),
        );
    app.post("/api/profile")
        .json(json!({ "name": null, "nickname": null }))
        .await
        .assert_status(422)
        .assert_json_path(
            "errors",
            json!({
                "name": ["The name field is required."],
                "nickname": ["The nickname field is required."],
            }),
        );
}

#[tokio::test]
async fn nul_bytes_that_skip_rules_as_blank_dont_reach_the_handler() {
    app()
        .post("/api/profile")
        .json(json!({ "bio": "\0\0\0\0\0\0 \0" }))
        .await
        .assert_ok()
        .assert_json_path("bio", Value::Null);
}

#[tokio::test]
async fn browser_forms_redirect_with_errors_and_old_input_for_one_request() {
    let app = app();
    let response = app
        .post("/manual")
        .header("referer", "/form")
        .form([
            ("name", "longer"),
            ("email", ""),
            ("password", "secret"),
            ("password_confirmation", "secret"),
            ("current_password", "secret"),
            ("ssn", "078-05-1120"),
            ("card[name]", "Taylor"),
            ("card[cvc]", "123"),
        ])
        .await;
    response
        .assert_redirect_to("/form")
        .assert_invalid(&["name", "email"])
        .assert_valid(&["nickname"])
        .assert_session_has("_old_input.name", "longer")
        .assert_session_has("_old_input.card", json!({ "name": "Taylor" }))
        .assert_session_missing("_old_input.password")
        .assert_session_missing("_old_input.password_confirmation")
        .assert_session_missing("_old_input.current_password")
        .assert_session_missing("_old_input.ssn");
    let next = app.get("/form").with_cookies_from(&response).await;
    next.assert_json(json!({ "old": "longer", "errors": { "email": ["The email field is required."] } }));
    app.get("/form")
        .with_cookies_from(&next)
        .await
        .assert_json(json!({ "errors": null, "old": null }));
}

#[tokio::test]
async fn invalid_input_from_a_handler_redirects_like_validation_does() {
    let app = app();
    let response = app
        .post("/login")
        .header("referer", "/form")
        .form([("email", "taylor@laravel.com"), ("password", "secret")])
        .await;

    response
        .assert_redirect_to("/form")
        .assert_invalid(&["email"])
        .assert_session_has("_old_input.email", "taylor@laravel.com")
        .assert_session_missing("_old_input.password");
    app.post("/api/login")
        .json(json!({ "email": "taylor@laravel.com", "password": "secret" }))
        .await
        .assert_status(422)
        .assert_json(json!({
            "message": "These credentials do not match our records. (and 4 more errors)",
            "errors": {
                "email": ["These credentials do not match our records.", "Too many attempts."],
                "password": ["The password is too common.", "The password appeared in a data breach."],
                "remember.device": ["Unknown device."],
            },
        }));
    app.post("/api/manual")
        .json(json!({ "name": "longer" }))
        .await
        .assert_status(422);
}

#[tokio::test]
async fn unrelated_headers_do_not_bypass_the_validation_redirect() {
    app()
        .post("/manual")
        .header("referer", "/form")
        .header("hx-request", "true")
        .form([("name", "longer"), ("email", "")])
        .await
        .assert_redirect_to("/form")
        .assert_invalid(&["name", "email"])
        .assert_session_has("_old_input.name", "longer");
}

#[tokio::test]
async fn browser_forms_without_a_session_receive_the_error_page() {
    app()
        .post("/sessionless")
        .form([("name", "longer")])
        .await
        .assert_status(422)
        .assert_header("content-type", "text/html; charset=utf-8")
        .assert_see("Unprocessable Content");
}

#[tokio::test]
async fn rule_semantics_and_messages_match_classic_fixtures() {
    let fixtures: Vec<Value> = serde_json::from_str(include_str!("fixtures/validation.json")).unwrap();
    for fixture in fixtures {
        let mut rules = Vec::new();
        let mut nullable = false;
        for rule in fixture["rules"].as_str().unwrap().split('|') {
            match rule {
                "required" => rules.push(Rule::required()),
                "string" => rules.push(Rule::string()),
                "max:2" => rules.push(Rule::max_length(2)),
                "nullable" => nullable = true,
                _ => unreachable!("fixture rule"),
            }
        }
        let mut rules = Rules::new().field("value", rules);
        if nullable {
            rules = rules.nullable("value");
        }
        let errors = rules
            .validate(fixture["input"].as_object().unwrap())
            .await
            .err()
            .map(|error| error.invalid().clone())
            .unwrap_or_default();
        assert_eq!(
            serde_json::to_value(errors).unwrap(),
            fixture["errors"],
            "{}",
            fixture["name"]
        );
    }
}

#[derive(Debug, Deserialize, Validate)]
#[validate(anyone)]
#[serde(rename_all = "camelCase")]
struct Renamed {
    #[validate(required, max_length(2))]
    first_name: String,
    #[serde(rename(deserialize = "display"), alias = "label")]
    #[validate(required)]
    display_name: String,
    #[serde(default)]
    #[validate(required)]
    defaulted: String,
}

#[tokio::test]
async fn rules_use_serde_names_aliases_and_submitted_values_before_defaults() {
    let mut request = Request::from_http(
        http::Request::post("/")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(laravel::axum::body::Body::from("firstName=long&label=&defaulted=x"))
            .unwrap(),
    );
    request.load_input().await.unwrap();
    let ValidationError::Invalid(errors) = request.validate::<Renamed>().await.unwrap_err() else {
        panic!("expected field errors");
    };
    assert!(errors.errors().contains_key("firstName"));
    assert_eq!(errors.errors()["label"], ["The label field is required."]);
    let mut request = Request::from_http(
        http::Request::post("/")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(laravel::axum::body::Body::from("firstName=ok&display=x"))
            .unwrap(),
    );
    request.load_input().await.unwrap();
    let ValidationError::Invalid(errors) = request.validate::<Renamed>().await.unwrap_err() else {
        panic!("expected field errors");
    };
    assert_eq!(errors.errors()["defaulted"], ["The defaulted field is required."]);
}

#[derive(Debug, Deserialize, Validate)]
#[validate(anyone)]
struct Nested {
    items: Vec<Item>,
}
#[derive(Debug, Deserialize, Validate)]
struct Item {
    #[validate(required, max_length(2))]
    name: String,
}

#[tokio::test]
async fn dotted_rule_and_decoding_paths_share_one_report() {
    let app = api_app(|route: &mut Router| {
        route.post("/items", |Valid(_): Valid<Nested>| async { "ok" });
    });
    app.post("/api/items")
        .json(json!({"items":[{"name":"long"},{}]}))
        .await
        .assert_invalid(&["items.0.name", "items.1.name"])
        .assert_json(json!({"errors": {
            "items.0.name": ["The items.0.name field must not be greater than 2 characters."],
            "items.1.name": ["The items.1.name field is required."]
        }}));
}

#[cfg(feature = "minijinja")]
#[tokio::test]
async fn pages_and_fragments_can_render_the_same_field_errors() {
    use laravel::http::IntoResponse;
    let root = crate::support::TempDir::with_files(
        "validation",
        &[(
            "resources/views/form.html",
            r#"{% block form %}<input value="{{ old('name', 'Guest') }}"><p>{{ error('name') }}</p>{% endblock %}"#,
        )],
    );
    let base = root.to_path_buf();
    let app = Application::configure()
        .replace_env(Env::default())
        .with_config(move |config, _| {
            config.app.base_path = base;
            config.app.key = Some(Encrypter::generate_key(Cipher::Aes256Cbc));
            config.session.driver = Driver::Memory;
        })
        .with_routing(|routing, _| {
            routing.web(|route: &mut Router| {
                route.get("/form", || async { laravel::view("form", ()) });
                route.post("/form", manual);
                route.post("/fragment", |request: Request| async move {
                    match request.validate::<NewUser>().await {
                        Ok(_) => Ok("saved".into_response()),
                        Err(ValidationError::Invalid(errors)) => Ok((
                            StatusCode::UNPROCESSABLE_ENTITY,
                            laravel::view("form", ()).with_errors(&errors).fragment("form"),
                        )
                            .into_response()),
                        Err(ValidationError::Failed(error)) => Err(error),
                    }
                });
            });
        })
        .create();
    app.get("/form").await.assert_see("Guest");
    let invalid = app.post("/form").form([("name", "longer")]).await;
    let page = app.get("/form").with_cookies_from(&invalid).await;
    page.assert_see("longer")
        .assert_see("The name field must not be greater than 5 characters.");
    app.post("/fragment")
        .form([("name", "")])
        .await
        .assert_status(422)
        .assert_fragment_is("form")
        .assert_see("The name field is required.");
}

#[cfg(feature = "inertia")]
#[tokio::test]
async fn inertia_redirects_and_version_reload_preserve_errors() {
    use laravel::inertia::{self, Inertia};
    struct Handle;
    impl inertia::Middleware for Handle {
        fn version(&self) -> Option<String> {
            Some("1".to_owned())
        }
    }
    let app = Application::configure()
        .replace_env(Env::default())
        .with_config(|config, _| {
            config.app.key = Some(Encrypter::generate_key(Cipher::Aes256Cbc));
            config.session.driver = Driver::Memory;
        })
        .with_routing(|routing, _| {
            routing.web(|route: &mut Router| {
                route.get("/form", |inertia: Inertia| async move {
                    inertia.render("Form", inertia::props! {})
                });
                route.put("/form", store);
                route.patch("/form", store);
                route.delete("/form", store);
            });
        })
        .with_middleware(|middleware, _| {
            middleware.web(|web| {
                web.append(inertia::middleware(Handle));
            });
        })
        .create();
    for method in [http::Method::PUT, http::Method::PATCH, http::Method::DELETE] {
        let invalid = app
            .request(method, "/form")
            .header("x-inertia", "true")
            .header("referer", "/form")
            .form([("name", "longer")])
            .await;
        invalid
            .assert_status(303)
            .assert_redirect_to("/form")
            .assert_invalid(&["name", "email"]);
        let reload = app
            .get("/form")
            .header("x-inertia", "true")
            .header("x-inertia-version", "old")
            .with_cookies_from(&invalid)
            .await;
        reload
            .assert_status(409)
            .assert_header("x-inertia-location", "http://localhost/form");
        let page = app
            .get("/form")
            .header("x-inertia", "true")
            .header("x-inertia-version", "1")
            .with_cookies_from(&reload)
            .await;
        page.assert_inertia().equals(
            "errors",
            json!({
                "name":"The name field must not be greater than 5 characters.", "email":"The email field is required."
            }),
        );
        app.get("/form")
            .header("x-inertia", "true")
            .header("x-inertia-version", "1")
            .with_cookies_from(&page)
            .await
            .assert_inertia()
            .equals("errors", json!({}));
    }
}

#[cfg(any(feature = "minijinja", feature = "inertia"))]
#[derive(Debug, Deserialize, Validate)]
#[validate(anyone, form = "login")]
struct Login {
    #[validate(required)]
    email: String,
}

#[cfg(any(feature = "minijinja", feature = "inertia"))]
async fn unknown_login(Valid(_): Valid<Login>) -> laravel::Result<Redirect> {
    invalid!(email => "These credentials do not match our records.");
}

#[tokio::test]
async fn validation_redirect_uses_one_transformed_body_for_errors_and_old_input() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let app = Application::configure()
        .replace_env(Env::default())
        .with_config(|config, _| {
            config.app.key = Some(Encrypter::generate_key(Cipher::Aes256Cbc));
            config.session.driver = Driver::Memory;
        })
        .with_routing(|routing, _| {
            routing.web(|route: &mut Router| {
                route.post("/submit", |mut request: Request| async move {
                    let calls = AtomicUsize::new(0);
                    request.transform_input(move |input| {
                        let n = calls.fetch_add(1, Ordering::Relaxed);
                        input.insert("_form".into(), json!(format!("reply-{n}")));
                    });
                    Err::<(), laravel::Error>(laravel::validation::InvalidInput::new().with("email", "Taken.").into())
                });
            });
        })
        .create();

    for (content_type, body) in [
        ("application/x-www-form-urlencoded", "name=Taylor"),
        ("application/json", r#"{"name":"Taylor"}"#),
    ] {
        app.post("/submit")
            .header("referer", "/account")
            .header("content-type", content_type)
            .body(body)
            .await
            .assert_redirect_to("/account")
            .assert_session_has("_old_input.name", "Taylor")
            .assert_session_has("_old_input._form", "reply-0")
            .assert_invalid_in("reply-0", &["email"]);
    }
}

#[cfg(feature = "minijinja")]
#[tokio::test]
async fn named_forms_keep_each_form_on_a_page_to_its_own_errors() {
    use laravel::validation::InvalidInput;
    let root = crate::support::TempDir::with_files(
        "forms",
        &[(
            "resources/views/account.html",
            r#"login:{{ error('email', form='login') }}|register:{{ error('email') }}|count:{{ errors | length }}|reply:{{ error('email', form='reply-7') }}"#,
        )],
    );
    let base = root.to_path_buf();
    let app = Application::configure()
        .replace_env(Env::default())
        .with_config(move |config, _| {
            config.app.base_path = base;
            config.app.key = Some(Encrypter::generate_key(Cipher::Aes256Cbc));
            config.session.driver = Driver::Memory;
        })
        .with_routing(|routing, _| {
            routing.web(|route: &mut Router| {
                route.get("/account", || async { laravel::view("account", ()) });
                route.post("/login", |Valid(login): Valid<Login>| async move { login.email });
                route.post("/check", unknown_login);
                route.post("/check-redirect", |Valid(_): Valid<Login>| async {
                    Redirect::back().with_errors(InvalidInput::new().with("email", "Unknown."))
                });
                route.post("/check-default", |Valid(_): Valid<Login>| async move {
                    Err::<(), laravel::Error>(InvalidInput::new().with("email", "Taken.").for_form("default").into())
                });
                route.post("/sign-in", login);
                route.post("/both", || async {
                    Redirect::back()
                        .with_errors(InvalidInput::new().with("email", "Taken."))
                        .with_errors(InvalidInput::new().with("email", "Unknown.").for_form("login"))
                        .with_errors(InvalidInput::new().with("email", "Locked.").for_form("login"))
                });
                route.post("/fragment", |request: Request| async move {
                    let errors = request.validate::<Login>().await.unwrap_err();
                    let ValidationError::Invalid(errors) = errors else {
                        unreachable!()
                    };
                    laravel::view("account", ()).with_errors(errors)
                });
            });
        })
        .create();

    let login = app
        .post("/login")
        .header("referer", "/account")
        .form([("email", "")])
        .await;
    login
        .assert_redirect_to("/account")
        .assert_invalid_in("login", &["email"])
        .assert_session_has("_old_input.email", Value::Null)
        .assert_valid(&[]);
    app.get("/account")
        .with_cookies_from(&login)
        .await
        .assert_see("login:The email field is required.|register:|count:0");

    let sign_in = app
        .post("/sign-in")
        .header("referer", "/account")
        .form([("email", "taylor@laravel.com"), ("_form", "sign_in")])
        .await;
    sign_in
        .assert_invalid_in("sign_in", &["email", "password"])
        .assert_valid(&[]);

    app.post("/check")
        .header("referer", "/account")
        .form([("email", "taylor@laravel.com")])
        .await
        .assert_invalid_in("login", &["email"])
        .assert_valid(&[]);
    app.post("/check-redirect")
        .header("referer", "/account")
        .form([("email", "taylor@laravel.com")])
        .await
        .assert_invalid_in("login", &["email"]);
    app.post("/check-default")
        .header("referer", "/account")
        .form([("email", "taylor@laravel.com")])
        .await
        .assert_invalid(&["email"]);

    let both = app.post("/both").header("referer", "/account").await;
    assert_eq!(
        both.session("errors"),
        Some(&json!({ "default": { "email": ["Taken."] }, "login": { "email": ["Locked."] } }))
    );
    app.get("/account")
        .with_cookies_from(&both)
        .await
        .assert_see("login:Locked.|register:Taken.|count:1");

    app.post("/fragment")
        .form([("email", "")])
        .await
        .assert_see("login:The email field is required.|register:|count:0");

    for (path, email, form, message) in [
        ("/login", "", "reply-7", "The email field is required."),
        (
            "/check",
            "taylor@example.com",
            "reply-7",
            "These credentials do not match our records.",
        ),
        ("/check-redirect", "taylor@example.com", "reply-7", "Unknown."),
        ("/check-default", "taylor@example.com", "default", "Taken."),
    ] {
        app.post(path)
            .from("/account")
            .form([("email", email), ("_form", "reply-7")])
            .await
            .assert_session_has("errors", json!({ form: { "email": [message] } }));
    }
    app.post("/fragment")
        .form([("email", ""), ("_form", "reply-7")])
        .await
        .assert_see("login:|register:|count:0|reply:The email field is required.");
}

#[cfg(feature = "inertia")]
#[tokio::test]
async fn inertia_pages_receive_a_forms_errors_under_its_name() {
    use laravel::inertia::{self, Inertia};
    struct Handle;
    impl inertia::Middleware for Handle {}
    let app = Application::configure()
        .replace_env(Env::default())
        .with_config(|config, _| {
            config.app.key = Some(Encrypter::generate_key(Cipher::Aes256Cbc));
            config.session.driver = Driver::Memory;
        })
        .with_routing(|routing, _| {
            routing.web(|route: &mut Router| {
                route.get("/account", |inertia: Inertia| async move {
                    inertia.render("Account", inertia::props! {})
                });
                route.post("/login", |Valid(login): Valid<Login>| async move { login.email });
                route.post("/check", unknown_login);
            });
        })
        .with_middleware(|middleware, _| {
            middleware.web(|web| {
                web.append(inertia::middleware(Handle));
            });
        })
        .create();
    let invalid = app
        .post("/login")
        .header("x-inertia", "true")
        .header("referer", "/account")
        .form([("email", "")])
        .await;
    app.get("/account")
        .header("x-inertia", "true")
        .with_cookies_from(&invalid)
        .await
        .assert_inertia()
        .equals(
            "errors",
            json!({ "login": { "email": "The email field is required." } }),
        );

    let checked = app
        .post("/check")
        .header("x-inertia", "true")
        .header("referer", "/account")
        .form([("email", "taylor@laravel.com")])
        .await;
    app.get("/account")
        .header("x-inertia", "true")
        .with_cookies_from(&checked)
        .await
        .assert_inertia()
        .equals(
            "errors",
            json!({ "login": { "email": "These credentials do not match our records." } }),
        );
}

#[derive(Debug, Deserialize, Validate)]
#[validate(anyone)]
struct ChangePassword {
    #[validate(required, max_length(5))]
    name: String,
    #[validate(required, confirmed)]
    new_password: laravel::hash::Password,
    #[validate]
    vault: Vault,
    #[validate(each(required))]
    pins: Vec<laravel::hash::Password>,
    codes: Vec<laravel::hash::Password>,
    #[validate]
    keys: Vec<Key>,
}

#[derive(Debug, Deserialize, Validate)]
struct Vault {
    label: String,
    secret: laravel::hash::Password,
}

#[derive(Debug, Deserialize, Validate)]
struct Key {
    secret: laravel::hash::Password,
}

const SECRETS: [(&str, &str); 6] = [
    ("new_password", "hunter2-secret"),
    ("new_password_confirmation", "hunter2-secret"),
    ("vault[secret]", "vault-secret"),
    ("pins[0]", "pin-secret"),
    ("codes[0]", "code-secret"),
    ("keys[0][secret]", "key-secret"),
];

fn password_app() -> Application {
    session_app(|routing: &mut Routing| {
        routing.web(|route: &mut Router| {
            route.post("/password", |Valid(_): Valid<ChangePassword>| async {
                Redirect::to("/done")
            });
            route.post("/password/taken", name_taken);
            route.post(
                "/password/debug",
                |input: laravel::validation::ValidRequest<ChangePassword>| async move {
                    format!("{:?}", input.request())
                },
            );
        });
    })
}

async fn name_taken(Valid(_): Valid<ChangePassword>) -> laravel::Result<Redirect> {
    invalid!(name => "That name is taken.");
}

fn password_form(name: &str) -> Vec<(&str, &str)> {
    [("name", name), ("vault[label]", "Home")]
        .into_iter()
        .chain(SECRETS)
        .collect()
}

#[tokio::test]
async fn password_typed_fields_are_never_flashed_whatever_their_names() {
    let app = password_app();
    let old_input =
        json!({ "name": "longer", "vault": { "label": "Home" }, "pins": {}, "codes": {}, "keys": { "0": {} } });

    app.post("/password")
        .header("referer", "/form")
        .form(password_form("longer"))
        .await
        .assert_invalid(&["name"])
        .assert_session_has("_old_input", &old_input);
    app.post("/password/taken")
        .header("referer", "/form")
        .form(password_form("Ann"))
        .await
        .assert_invalid(&["name"])
        .assert_session_has(
            "_old_input",
            json!({ "name": "Ann", "vault": { "label": "Home" }, "pins": {}, "codes": {}, "keys": { "0": {} } }),
        );
}

#[tokio::test]
async fn debug_output_of_a_validated_request_redacts_password_typed_fields() {
    let response = password_app().post("/password/debug").form(password_form("Ann")).await;
    let debug = response.assert_ok().text();

    let leaked: Vec<_> = SECRETS.iter().filter(|(_, secret)| debug.contains(secret)).collect();
    assert!(leaked.is_empty(), "the debug output shows {leaked:?}: {debug}");
    assert!(debug.contains("Home"), "the debug output hides other input: {debug}");
}

#[derive(Clone)]
struct Guest;

impl laravel::auth::Authenticatable for Guest {
    type Id = i64;

    fn auth_id(&self) -> i64 {
        0
    }

    fn auth_password(&self) -> Option<&laravel::hash::PasswordHash> {
        None
    }

    fn remember_token(&self) -> Option<&str> {
        None
    }
}

struct NoUsers;

impl laravel::auth::UserProvider for NoUsers {
    type User = Guest;

    async fn find(&self, _: &i64) -> laravel::Result<Option<Guest>> {
        Ok(None)
    }

    async fn find_for_login(&self, _: &str) -> laravel::Result<Option<Guest>> {
        Ok(None)
    }

    async fn update_password(&self, _: &Guest, _: &laravel::hash::PasswordHash) -> laravel::Result<()> {
        Ok(())
    }

    async fn update_remember_token(&self, _: &Guest, _: &str) -> laravel::Result<()> {
        Ok(())
    }
}

#[derive(Debug, Deserialize, Validate)]
#[validate(anyone)]
struct ConfirmSecret {
    #[validate(required, max_length(5))]
    name: String,
    #[validate(required, current_password)]
    existing_secret: String,
    #[serde(alias = "pass")]
    #[validate(required, confirmed)]
    new_secret: laravel::hash::Password,
}

#[tokio::test]
async fn current_password_alias_and_orphaned_confirmation_fields_are_never_flashed() {
    let app = Application::configure()
        .replace_env(Env::default())
        .with_config(|config, _| {
            config.app.key = Some(Encrypter::generate_key(Cipher::Aes256Cbc));
            config.session.driver = Driver::Memory;
        })
        .with_services(|app| {
            app.instance(NoUsers);
        })
        .with_auth(|auth, _| {
            auth.session::<NoUsers>();
        })
        .with_routing(|routing, _| {
            routing.web(|route: &mut Router| {
                route.post("/confirm", |Valid(_): Valid<ConfirmSecret>| async {
                    Redirect::to("/done")
                });
            });
        })
        .create();

    app.post("/confirm")
        .header("referer", "/form")
        .form([
            ("name", "longer"),
            ("existing_secret", "current-hunter2"),
            ("new_secret_confirmation", "orphan-hunter2"),
        ])
        .await
        .assert_invalid(&["name", "existing_secret", "new_secret"])
        .assert_session_has("_old_input", json!({ "name": "longer" }));

    app.post("/confirm")
        .header("referer", "/form")
        .form([
            ("name", "longer"),
            ("existing_secret", "current-hunter2"),
            ("new_secret", "new-hunter2"),
            ("pass", "alias-hunter2"),
            ("new_secret_confirmation", "new-hunter2"),
        ])
        .await
        .assert_invalid(&["name", "existing_secret"])
        .assert_session_has("_old_input", json!({ "name": "longer" }));
}

#[derive(Debug, Deserialize, Validate)]
#[validate(anyone)]
struct NewPost {
    #[validate(required)]
    author: Author,
    tags: Vec<Tag>,
    reviewer: Option<Author>,
    editors: Option<Vec<Option<Author>>>,
}

#[derive(Debug, Deserialize, Validate)]
struct Author {
    #[validate(required, max_length(5))]
    name: String,
}

#[derive(Debug, Deserialize, Validate)]
struct Tag {
    #[validate(max_length(3))]
    name: String,
}

#[tokio::test]
async fn fields_of_validated_types_apply_their_rules_without_an_attribute() {
    let app = api_app(|route: &mut Router| {
        route.post("/posts", |Valid(post): Valid<NewPost>| async move { post.author.name });
    });

    app.post("/api/posts")
        .json(json!({
            "author": { "name": "Taylor" },
            "tags": [{ "name": "rust" }],
            "reviewer": { "name": "Abigail" },
            "editors": [null, { "name": "Jessica" }],
        }))
        .await
        .assert_status(422)
        .assert_json_path(
            "errors",
            json!({
                "author.name": ["The author.name field must not be greater than 5 characters."],
                "tags.0.name": ["The tags.0.name field must not be greater than 3 characters."],
                "reviewer.name": ["The reviewer.name field must not be greater than 5 characters."],
                "editors.1.name": ["The editors.1.name field must not be greater than 5 characters."],
            }),
        );
    app.post("/api/posts")
        .json(json!({ "author": { "name": "Ann" }, "tags": [], "reviewer": null, "editors": [null] }))
        .await
        .assert_ok()
        .assert_see("Ann");
}

#[derive(Validate)]
struct Wrapper<T> {
    value: T,
}

#[derive(Validate)]
struct Bounded<T: Validate> {
    value: T,
}

#[tokio::test]
async fn a_generic_field_applies_its_types_rules_automatically() {
    let input = serde_json::from_value(json!({ "value": { "name": "Abigail" } })).unwrap();

    for rules in [Wrapper::<Author>::declared_rules(), Bounded::<Author>::declared_rules()] {
        let Err(ValidationError::Invalid(errors)) = rules.validate(&input).await else {
            panic!("a generic field applies its type's rules");
        };
        assert_eq!(
            errors.errors()["value.name"],
            ["The value.name field must not be greater than 5 characters."]
        );
    }
}

#[derive(Debug, Deserialize, Serialize, PartialEq, laravel::Enum)]
#[serde(rename_all = "snake_case")]
enum Priority {
    Low,
    High,
}

#[tokio::test]
async fn conditional_rules_compare_enum_variants_by_their_serde_names() {
    #[derive(Serialize, Deserialize, laravel::Enum)]
    #[serde(rename_all = "snake_case")]
    enum Status {
        Pending,
        #[serde(rename = "in_transit", alias = "sent")]
        Shipped,
        Delivered,
    }

    #[laravel::input]
    #[validate(anyone)]
    struct UpdateOrder {
        status: Status,
        #[validate(prohibited_unless(status, [Status::Shipped, Status::Delivered]))]
        tracking_number: Option<String>,
        #[validate(required_if(status, Status::Delivered))]
        delivered_at: Option<String>,
    }

    let app = api_app(|route| {
        route.post("/orders", |Valid(_): Valid<UpdateOrder>| async { "ok" });
    });

    for status in ["in_transit", "sent"] {
        app.post("/api/orders")
            .json(json!({"status": status, "tracking_number": "123"}))
            .await
            .assert_ok();
    }
    app.post("/api/orders")
        .json(json!({"status": "delivered", "tracking_number": "123"}))
        .await
        .assert_invalid(&["delivered_at"])
        .assert_valid(&["tracking_number"]);
    app.post("/api/orders")
        .json(json!({"status": "pending", "tracking_number": "123"}))
        .await
        .assert_invalid(&["tracking_number"])
        .assert_see("in_transit, delivered");
}

#[tokio::test]
async fn membership_rules_accept_arrays_of_enum_variants() {
    #[derive(Serialize, Deserialize, laravel::Enum)]
    #[serde(rename_all = "snake_case")]
    enum Role {
        #[serde(rename = "author", alias = "writer")]
        Contributor,
        Editor,
        Admin,
    }

    #[laravel::input]
    #[validate(anyone)]
    struct Permissions {
        #[validate(one_of([Role::Contributor, Role::Editor]))]
        primary: Role,
        #[validate(not_one_of([Role::Admin, Role::Contributor]))]
        reviewer: Role,
        #[validate(contains([Role::Contributor, Role::Editor]), doesnt_contain([Role::Admin]))]
        roles: Vec<Role>,
    }

    let app = api_app(|route| {
        route.post("/roles", |Valid(_): Valid<Permissions>| async { "ok" });
    });
    app.post("/api/roles")
        .json(json!({"primary": "writer", "reviewer": "editor", "roles": ["editor", "writer"]}))
        .await
        .assert_ok();
    app.post("/api/roles")
        .json(json!({"primary": "admin", "reviewer": "author", "roles": ["editor"]}))
        .await
        .assert_invalid(&["primary", "reviewer", "roles"]);
    app.post("/api/roles")
        .json(json!({"primary": "editor", "reviewer": "editor", "roles": ["author", "editor", "admin"]}))
        .await
        .assert_valid(&["primary", "reviewer"])
        .assert_invalid(&["roles"]);
}

#[tokio::test]
async fn choice_rules_accept_constant_lists() {
    #[derive(Serialize, Deserialize, laravel::Enum)]
    #[serde(rename_all = "snake_case")]
    enum DocumentKind {
        PurchaseInvoice,
        Receipt,
        Imported,
    }

    const KINDS: [DocumentKind; 2] = [DocumentKind::PurchaseInvoice, DocumentKind::Receipt];

    impl StoreDocument {
        const RESERVED_NAMES: &[&str] = &["admin", "root"];
    }

    #[laravel::input]
    #[validate(anyone)]
    struct StoreDocument {
        #[validate(one_of(KINDS))]
        kind: DocumentKind,
        #[validate(not_one_of(Self::RESERVED_NAMES))]
        name: String,
    }

    let app = api_app(|route| {
        route.post("/documents", |Valid(_): Valid<StoreDocument>| async { "ok" });
    });
    app.post("/api/documents")
        .json(json!({"kind": "purchase_invoice", "name": "march"}))
        .await
        .assert_ok();
    app.post("/api/documents")
        .json(json!({"kind": "imported", "name": "root"}))
        .await
        .assert_invalid(&["kind", "name"]);
}

#[test]
fn enum_lists_its_variants_in_declaration_order() {
    #[derive(Debug, PartialEq, Deserialize, Serialize, laravel::Enum)]
    enum Stage {
        OnHold,
        Finished,
        Open,
    }

    fn variants<E: laravel::Enum>() -> &'static [E] {
        E::VARIANTS
    }
    assert_eq!(variants::<Stage>(), [Stage::OnHold, Stage::Finished, Stage::Open]);
}

#[laravel::query]
#[derive(Serialize)]
struct LenientFilters {
    priority: Option<Priority>,
    assignee: Option<i64>,
    #[default]
    #[validate(max_length(10))]
    q: String,
    #[default = 1]
    #[validate(min_value(1))]
    page: u32,
    #[serde(skip_serializing)]
    status: Sometimes<String>,
    #[default]
    labels: Vec<i64>,
}

#[derive(Deserialize, Serialize, Validate)]
#[validate(anyone)]
struct StrictFilters {
    priority: Option<Priority>,
    assignee: Option<i64>,
}

#[laravel::query]
#[derive(Serialize)]
struct TaggedFilters {
    #[default]
    #[validate(each(max_length(1)))]
    tags: Vec<String>,
    #[validate(max_length(3))]
    q: Option<String>,
}

#[laravel::query]
#[derive(Serialize)]
struct SortedFilters {
    #[serde(alias = "order")]
    #[validate(one_of(["name", "created_at"]))]
    sort: Option<String>,
}

#[laravel::query]
#[derive(Serialize)]
struct CallbackQuery {
    #[validate(min_length(4))]
    code: String,
    #[default = 1]
    #[validate(min_value(1))]
    page: u32,
}

fn filters_app() -> Application {
    use laravel::http::Query;

    session_app(|routing: &mut Routing| {
        routing.web(|route: &mut Router| {
            route.get("/lenient", |Query(filters): Query<LenientFilters>| async move {
                Json(json!({ "filters": filters, "status": filters.status.present() }))
            });
            route.post("/strict", |Valid(filters): Valid<StrictFilters>| async move {
                Json(filters)
            });
            route.get("/tagged", |Query(filters): Query<TaggedFilters>| async move {
                Json(filters)
            });
            route.get("/sorted", |Query(filters): Query<SortedFilters>| async move {
                Json(filters)
            });
            route.get(
                "/callback",
                |Query(query): Query<CallbackQuery>| async move { Json(query) },
            );
        });
        routing.api(|route: &mut Router| {
            route.get(
                "/callback",
                |Query(query): Query<CallbackQuery>| async move { Json(query) },
            );
            route.post(
                "/query-before-body",
                |Query(filters): Query<LenientFilters>, Valid(body): Valid<StrictFilters>| async move {
                    Json(json!({ "query": filters, "body": body }))
                },
            );
        });
    })
}

#[tokio::test]
async fn a_query_struct_leaves_out_lenient_fields_that_fail_and_applies_defaults() {
    let app = filters_app();

    app.get("/lenient?priority=bogus&assignee=abc&q=a+long+search&page=0&status=&labels[]=1&labels[]=x")
        .header("referer", "/projects")
        .await
        .assert_ok()
        .assert_exact_json(json!({
            "filters": { "priority": null, "assignee": null, "q": "", "page": 1, "labels": [] },
            "status": null,
        }));
    app.get("/lenient?q=&page=abc")
        .await
        .assert_ok()
        .assert_exact_json(json!({
            "filters": { "priority": null, "assignee": null, "q": "", "page": 1, "labels": [] },
            "status": null,
        }));
    app.get("/lenient?priority=high&assignee=7&q=crash&page=3&status=open&labels[]=3")
        .await
        .assert_ok()
        .assert_exact_json(json!({
            "filters": { "priority": "high", "assignee": 7, "q": "crash", "page": 3, "labels": [3] },
            "status": "open",
        }));
    app.get("/lenient?priority=bogus&assignee=7")
        .await
        .assert_ok()
        .assert_json_path("filters.assignee", 7);
}

#[tokio::test]
async fn a_query_struct_leaves_out_a_failed_field_under_every_name() {
    let app = filters_app();

    app.get("/sorted?order=name")
        .await
        .assert_ok()
        .assert_exact_json(json!({ "sort": "name" }));
    app.get("/sorted?sort=bogus&order=password")
        .await
        .assert_ok()
        .assert_exact_json(json!({ "sort": null }));
}

#[tokio::test]
async fn a_query_struct_requires_fields_without_a_fallback_and_works_before_valid() {
    let app = filters_app();

    app.post("/strict")
        .header("referer", "/projects")
        .form([("priority", "bogus"), ("assignee", "7")])
        .await
        .assert_redirect_to("/projects")
        .assert_invalid(&["priority"]);

    app.get("/callback?code=abcd&page=abc")
        .await
        .assert_ok()
        .assert_exact_json(json!({ "code": "abcd", "page": 1 }));

    app.get("/callback?code=&page=abc")
        .header("referer", "/login")
        .await
        .assert_status(400);

    app.get("/api/callback?code=ab&page=0")
        .await
        .assert_status(400)
        .assert_json_path(
            "errors",
            json!({ "code": ["The code field must be at least 4 characters."] }),
        );

    app.post("/api/query-before-body?q=freight&page=abc")
        .json(json!({ "priority": "high", "assignee": 42 }))
        .await
        .assert_ok()
        .assert_json_path("query.q", "freight")
        .assert_json_path("query.page", 1)
        .assert_json_path("query.priority", serde_json::Value::Null)
        .assert_json_path("body.priority", "high")
        .assert_json_path("body.assignee", 42);
}

#[tokio::test]
async fn a_query_struct_fails_with_400_when_too_many_fields_fail_to_check_the_rest() {
    let app = filters_app();
    let tags = "tags[]=xx&".repeat(1_000);

    app.get(format!("/tagged?{tags}q=far+too+long"))
        .header("referer", "/projects")
        .await
        .assert_status(400);
    app.get("/tagged?tags[]=xx&tags[]=a&q=far+too+long")
        .await
        .assert_ok()
        .assert_exact_json(json!({ "tags": [], "q": null }));
}

/// The rules' errors for the input as JSON, or `{}` when it passes.
pub(crate) async fn errors(rules: impl Borrow<Rules>, input: impl Borrow<Value>) -> Value {
    match rules.borrow().validate(input.borrow().as_object().unwrap()).await {
        Ok(()) => json!({}),
        Err(error) => serde_json::to_value(error.invalid().errors()).unwrap(),
    }
}

#[derive(Deserialize, Validate)]
#[validate(anyone)]
struct TypedFormats {
    address: std::net::IpAddr,
    v4: Option<std::net::Ipv4Addr>,
    v6: std::net::Ipv6Addr,
    id: laravel::str::Uuid,
    #[validate(uuid(7))]
    v7: laravel::str::Uuid,
    key: laravel::str::Ulid,
    starts_on: laravel::time::civil::Date,
    starts_at: laravel::time::Timestamp,
    #[validate(each(required))]
    ids: Vec<laravel::str::Uuid>,
}

#[tokio::test]
async fn typed_fields_check_their_format_without_a_rule() {
    let input = json!({
        "address": "nowhere",
        "v4": "::1",
        "v6": "10.0.0.1",
        "id": "nope",
        "v7": "018f6b9e-4c3a-4b2d-9e1f-0a1b2c3d4e5f",
        "key": "nope",
        "starts_on": "2024-13-01",
        "starts_at": "tomorrow",
        "ids": ["nope"],
    });

    assert_eq!(
        errors(TypedFormats::declared_rules(), input).await,
        json!({
            "address": ["The address field must be a valid IP address."],
            "v4": ["The v4 field must be a valid IPv4 address."],
            "v6": ["The v6 field must be a valid IPv6 address."],
            "id": ["The id field must be a valid UUID."],
            "v7": ["The v7 field must be a valid UUID."],
            "key": ["The key field must be a valid ULID."],
            "starts_on": ["The starts on field must be a valid date."],
            "starts_at": ["The starts at field must be a valid date."],
            "ids.0": ["The ids.0 field must be a valid UUID."],
        })
    );
}

#[derive(Clone, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
struct ShippingAddress {
    #[serde(alias = "country")]
    country_code: String,
    #[validate(required_if(country_code, "US"))]
    postal_code: Option<String>,
}

#[derive(Deserialize, Validate)]
#[validate(anyone)]
#[serde(rename_all = "camelCase")]
struct CheckoutForm {
    #[serde(alias = "shipping")]
    shipping_address: ShippingAddress,
    #[validate(required_if(shipping_address.country_code, "US"))]
    phone_number: Option<String>,
}

#[tokio::test]
async fn field_references_name_rust_fields_and_reach_renamed_input() {
    let input = json!({ "shippingAddress": { "countryCode": "US" } });

    assert_eq!(
        errors(CheckoutForm::declared_rules(), input).await,
        json!({
            "shippingAddress.postalCode": [
                "The shipping address.postal code field is required when shipping address.country code is US."
            ],
            "phoneNumber": ["The phone number field is required when shipping address.country code is US."],
        })
    );
}

#[tokio::test]
async fn runtime_field_references_can_use_nested_aliases() {
    let rules = CheckoutForm::declared_rules().field(
        "region",
        [Rule::required_if("shipping.country", "US").message("Choose a region for US orders.")],
    );

    assert_eq!(
        errors(
            rules,
            json!({"shippingAddress": {"countryCode": "US", "postalCode": "60601"}, "phoneNumber": "555-0100"}),
        )
        .await,
        json!({"region": ["Choose a region for US orders."]}),
    );
}

mod nested_private_fields {
    use laravel::validation::{Sometimes, Validate};
    use serde::Deserialize;

    #[derive(Deserialize, Validate)]
    #[serde(rename_all = "camelCase")]
    pub struct InnerAddress {
        #[serde(alias = "country")]
        country_code: String,
    }

    #[derive(Deserialize, Validate)]
    #[serde(rename_all = "camelCase")]
    pub struct Wrapper<T: Validate> {
        inner: Option<Box<Sometimes<T>>>,
    }
}

#[tokio::test]
async fn typed_field_paths_step_through_private_nested_wrappers_and_support_per_rule_messages() {
    #[derive(Deserialize, Validate)]
    #[serde(rename_all = "camelCase")]
    struct Order {
        shipping: nested_private_fields::Wrapper<nested_private_fields::InnerAddress>,
        #[validate(
            required_if(shipping.inner.country_code, "US").message("US orders need a phone."),
            required_if(shipping.inner.country_code, "CA").message("Canadian orders need a phone."),
        )]
        phone: Option<String>,
    }

    assert_eq!(
        errors(
            Order::declared_rules(),
            json!({ "shipping": { "inner": { "countryCode": "US" } } }),
        )
        .await,
        json!({ "phone": ["US orders need a phone."] })
    );
    assert_eq!(
        errors(
            Order::declared_rules(),
            json!({ "shipping": { "inner": { "country": "CA" } } }),
        )
        .await,
        json!({ "phone": ["Canadian orders need a phone."] })
    );
    assert_eq!(
        errors(Order::declared_rules(), json!({ "shipping": {} })).await,
        json!({})
    );
}

#[tokio::test]
async fn nested_conditions_use_the_same_fields_as_decoding() {
    let app = api_app(|route: &mut Router| {
        route.post("/checkout", |Valid(order): Valid<CheckoutForm>| async move {
            order.shipping_address.country_code
        });
    });

    for input in [
        json!({"shippingAddress": {"countryCode": "US", "postalCode": "60601"}, "shippingAddress.countryCode": "CA"}),
        json!({"shipping": {"country": "US", "postalCode": "60601"}}),
    ] {
        app.post("/api/checkout")
            .json(input)
            .await
            .assert_status(422)
            .assert_invalid(&["phoneNumber"]);
    }

    app.post("/api/checkout")
        .json(json!({"shipping": {"country": "CA"}, "shipping.countryCode": "US"}))
        .await
        .assert_ok()
        .assert_see("CA");
}

#[derive(Deserialize, Validate)]
#[validate(anyone)]
struct Tickets {
    #[validate(invalid = "Enter a whole number of tickets.")]
    quantity: u32,
    #[validate(invalid = "That event ID isn't valid.")]
    event_id: laravel::str::Uuid,
    #[validate(invalid = "Choose at least one seat.")]
    seats: std::num::NonZeroU32,
    #[validate(uuid(7), invalid = "Not this one.")]
    order_id: laravel::str::Uuid,
    #[validate(ip.message("Enter an IP address."), invalid = "Generic.")]
    address: std::net::IpAddr,
}

#[tokio::test]
async fn invalid_messages_cover_every_check_a_field_gets_from_its_type() {
    let response = app_with_tickets()
        .post("/api/tickets")
        .json(json!({
            "quantity": "two",
            "event_id": "nope",
            "seats": "0",
            "order_id": "018f6b9e-4c3a-4b2d-9e1f-0a1b2c3d4e5f",
            "address": "nowhere",
        }))
        .await;

    response.assert_status(422);
    assert_eq!(
        response.json()["errors"],
        json!({
            "quantity": ["Enter a whole number of tickets."],
            "event_id": ["That event ID isn't valid."],
            "seats": ["Choose at least one seat."],
            "order_id": ["The order id field must be a valid UUID."],
            "address": ["Enter an IP address."],
        })
    );
}

fn app_with_tickets() -> Application {
    api_app(|route: &mut Router| {
        route.post("/tickets", async |Valid(_): Valid<Tickets>| "ok");
    })
}

#[derive(Debug, Deserialize, Validate)]
#[validate(anyone)]
struct Register {
    #[validate(required, password, confirmed)]
    password: laravel::hash::Password,
    #[validate(password(min = 4, numbers).message("The :attribute needs a digit."))]
    pin: Option<String>,
}

#[tokio::test]
async fn passwords_meet_the_applications_defaults_or_the_fields_own_requirements() {
    use laravel::validation::PasswordRule;
    let app = Application::configure()
        .replace_env(Env::default())
        .with_services(|app| {
            app.instance(PasswordRule::min(10).letters().mixed_case().numbers().symbols());
        })
        .with_routing(|routing, _| {
            routing.api(|route: &mut Router| {
                route.post("/register", |Valid(_): Valid<Register>| async { "ok" });
            });
        })
        .create();

    app.post("/api/register")
        .json(json!({ "password": "abc", "password_confirmation": "abc", "pin": "abcd" }))
        .await
        .assert_status(422)
        .assert_json_path(
            "errors",
            json!({
                "password": [
                    "The password field must be at least 10 characters.",
                    "The password field must contain at least one uppercase and one lowercase letter.",
                    "The password field must contain at least one symbol.",
                    "The password field must contain at least one number.",
                ],
                "pin": ["The pin needs a digit."],
            }),
        );
    app.post("/api/register")
        .json(json!({ "password": "١٢٣٤٥٦٧٨٩٠", "password_confirmation": "١٢٣٤٥٦٧٨٩٠", "pin": "ab1" }))
        .await
        .assert_status(422)
        .assert_json_path(
            "errors",
            json!({
                "password": [
                    "The password field must contain at least one uppercase and one lowercase letter.",
                    "The password field must contain at least one letter.",
                    "The password field must contain at least one symbol.",
                ],
                "pin": ["The pin needs a digit."],
            }),
        );
    app.post("/api/register")
        .json(json!({ "password": "Correct horse 9", "password_confirmation": "Correct horse 9", "pin": "1234" }))
        .await
        .assert_ok();

    let rules = Rules::new().field("password", [Rule::password()]);
    let input = serde_json::from_value(json!({ "password": "Short1!" })).unwrap();
    let Err(ValidationError::Invalid(errors)) = rules.validate(&input).await else {
        panic!("expected the default minimum of 8 characters");
    };
    assert_eq!(
        errors.errors()["password"],
        ["The password field must be at least 8 characters."]
    );
}

#[tokio::test]
async fn dotted_map_keys_keep_cross_field_rules_and_confirmation_within_their_entry() {
    #[derive(Debug, Deserialize, Validate)]
    struct ScopedLine {
        kind: String,
        #[validate(prohibited_if(kind, "free"))]
        price: Option<u32>,
        #[validate(confirmed)]
        secret: Option<laravel::hash::Password>,
        #[validate(label = "item code")]
        code: Option<String>,
        #[validate(same(code))]
        repeat_code: Option<String>,
    }

    #[derive(Debug, Deserialize, Validate)]
    #[validate(anyone)]
    struct ScopedOrder {
        lines: std::collections::BTreeMap<String, ScopedLine>,
    }

    let app = api_app(|route: &mut Router| {
        route.post("/scoped", |Valid(_): Valid<ScopedOrder>| async { "ok" });
    });

    app.post("/api/scoped")
        .json(json!({
            "lines": {
                "a.b": {
                    "kind": "free",
                    "price": 100,
                    "secret": "s1",
                    "code": "X",
                    "repeat_code": "Y"
                },
                "a": {
                    "b": {
                        "secret_confirmation": "s1",
                        "code": "Y"
                    }
                }
            }
        }))
        .await
        .assert_status(422)
        .assert_json_path(
            "errors",
            json!({
                "lines.a.b.price": ["The lines.a.b.price field is prohibited when lines.a.b.kind is free."],
                "lines.a.b.secret": ["The lines.a.b.secret field confirmation does not match."],
                "lines.a.b.repeat_code": ["The lines.a.b.repeat code field must match item code."],
                "lines.a.kind": ["The lines.a.kind field is required."],
            }),
        );

    app.post("/api/scoped")
        .form([
            ("lines[a.b][kind]", "free"),
            ("lines[a.b][price]", "100"),
            ("lines[a.b][secret]", "s1"),
            ("lines[a.b][secret_confirmation]", "s1"),
            ("lines[a.b][code]", "X"),
            ("lines[a.b][repeat_code]", "X"),
        ])
        .await
        .assert_status(422)
        .assert_json_path(
            "errors",
            json!({
                "lines.a.b.price": ["The lines.a.b.price field is prohibited when lines.a.b.kind is free."],
            }),
        );
}

#[tokio::test]
async fn dotted_map_keys_and_nested_containers_scrub_passwords_from_old_input_and_debug() {
    #[derive(Debug, Deserialize, Validate)]
    struct Account {
        label: String,
        pin: laravel::hash::Password,
    }

    #[derive(Debug, Deserialize, Validate)]
    #[validate(anyone)]
    struct Vaults {
        #[validate(max_length(3))]
        name: String,
        accounts: std::collections::BTreeMap<String, Account>,
        tokens: std::collections::BTreeMap<String, laravel::hash::Password>,
        matrix: Vec<Vec<laravel::hash::Password>>,
        buckets: std::collections::BTreeMap<String, Vec<laravel::hash::Password>>,
    }

    let app = session_app(|routing: &mut Routing| {
        routing.web(|route: &mut Router| {
            route.post("/vaults", |Valid(_): Valid<Vaults>| async { Redirect::to("/done") });
            route.post(
                "/vaults/debug",
                |input: laravel::validation::ValidRequest<Vaults>| async move { format!("{:?}", input.request()) },
            );
        });
        routing.api(|route: &mut Router| {
            route.post("/vaults", |Valid(_): Valid<Vaults>| async { "ok" });
        });
    });

    app.post("/vaults")
        .header("referer", "/form")
        .form([
            ("name", "longer"),
            ("accounts[foo.bar][label]", "Primary"),
            ("accounts[foo.bar][pin]", "account-secret"),
            ("tokens[x.y]", "token-secret"),
            ("matrix[0][0]", "matrix-secret"),
            ("buckets[p.q][0]", "bucket-secret"),
        ])
        .await
        .assert_invalid(&["name"])
        .assert_session_has(
            "_old_input",
            json!({
                "name": "longer",
                "accounts": { "foo.bar": { "label": "Primary" } },
                "tokens": {},
                "matrix": { "0": {} },
                "buckets": { "p.q": {} },
            }),
        );

    app.post("/vaults")
        .header("referer", "/form")
        .form([("name", "Ann"), ("tokens", "scalar-secret"), ("matrix", "flat-secret")])
        .await
        .assert_invalid(&["tokens", "matrix"])
        .assert_session_has("_old_input", json!({ "name": "Ann" }));

    let debug = app
        .post("/vaults/debug")
        .json(json!({
            "name": "Ann",
            "accounts": { "foo.bar": { "label": "Primary", "pin": "account-secret" } },
            "tokens": { "x.y": "token-secret" },
            "matrix": [["matrix-secret"]],
            "buckets": { "p.q": ["bucket-secret"] },
        }))
        .await
        .assert_ok()
        .text();
    for secret in ["account-secret", "token-secret", "matrix-secret", "bucket-secret"] {
        assert!(!debug.contains(secret), "debug output leaked {secret}: {debug}");
    }
    assert!(debug.contains("Primary"), "debug output hid non-secret input: {debug}");

    let long = "x".repeat(73);
    app.post("/api/vaults")
        .json(json!({
            "name": "Ann",
            "accounts": { "foo.bar": { "label": "Primary", "pin": "ok" } },
            "tokens": { "x.y": long },
            "matrix": [[long]],
            "buckets": { "p.q": ["ok"] },
        }))
        .await
        .assert_status(422)
        .assert_invalid(&["tokens.x.y", "matrix.0.0"]);
}

#[tokio::test]
async fn nested_containers_and_type_aliases_run_child_rules() {
    #[derive(Debug, Deserialize, Validate)]
    struct LineItem {
        #[validate(required, min_length(3))]
        sku: String,
    }

    type LineMap = std::collections::BTreeMap<String, LineItem>;

    #[derive(Debug, Deserialize, Validate)]
    #[validate(anyone)]
    struct NestedShipment {
        groups: Vec<Vec<LineItem>>,
        buckets: std::collections::BTreeMap<String, Vec<Option<LineItem>>>,
        boxed: Option<Box<LineItem>>,
        aliased: LineMap,
    }

    let app = api_app(|route: &mut Router| {
        route.post("/shipments", |Valid(_): Valid<NestedShipment>| async { "ok" });
    });

    app.post("/api/shipments")
        .json(json!({
            "groups": [[{"sku": "ABC"}, {"sku": "x"}]],
            "buckets": { "west": [{"sku": "y"}, null] },
            "boxed": { "sku": "z" },
            "aliased": { "main": { "sku": "w" } },
        }))
        .await
        .assert_status(422)
        .assert_json_path(
            "errors",
            json!({
                "groups.0.1.sku": ["The groups.0.1.sku field must be at least 3 characters."],
                "buckets.west.0.sku": ["The buckets.west.0.sku field must be at least 3 characters."],
                "boxed.sku": ["The boxed.sku field must be at least 3 characters."],
                "aliased.main.sku": ["The aliased.main.sku field must be at least 3 characters."],
            }),
        );
}

#[tokio::test]
async fn middleware_validation_persists_hidden_passwords_through_into_http() {
    #[derive(Debug, Deserialize, Validate)]
    struct InnerSecret {
        label: String,
        pin: laravel::hash::Password,
    }

    #[derive(Debug, Deserialize, Validate)]
    #[validate(anyone)]
    struct MiddlewareSecret {
        accounts: std::collections::BTreeMap<String, InnerSecret>,
    }

    #[laravel::http::middleware]
    async fn check_secrets(
        mut request: Request,
        next: laravel::http::Next,
    ) -> laravel::Result<laravel::http::Response> {
        request.load_input().await?;
        let _: MiddlewareSecret = request.validate().await?;
        Ok(next.run(request).await)
    }

    let app = session_app(|routing: &mut Routing| {
        routing.web(|route: &mut Router| {
            route
                .post("/mw-redirect", |request: Request| async move {
                    Redirect::back().with_input(&request)
                })
                .middleware(check_secrets);
            route
                .post("/mw-debug", |request: Request| async move { format!("{request:?}") })
                .middleware(check_secrets);
        });
    });

    let body = json!({
        "accounts": { "foo.bar": { "label": "Work", "pin": "mw-top-secret" } }
    });

    app.post("/mw-redirect")
        .header("referer", "/form")
        .json(body.clone())
        .await
        .assert_redirect_to("/form")
        .assert_session_has("_old_input", json!({ "accounts": { "foo.bar": { "label": "Work" } } }));

    let debug = app.post("/mw-debug").json(body).await.assert_ok().text();
    assert!(!debug.contains("mw-top-secret"), "debug leaked password: {debug}");
    assert!(debug.contains("Work"), "debug hid non-secret: {debug}");
}

#[tokio::test]
async fn runtime_dotted_rules_and_confirmations_honor_aliases_and_ignore_literal_dots() {
    #[derive(Deserialize, Validate)]
    #[serde(rename_all = "camelCase")]
    struct RestrictedCheckout {
        #[serde(alias = "shipping")]
        shipping_address: ShippingAddress,
        #[validate(required_if(shipping_address.country_code, "US"))]
        phone_number: Option<String>,
    }

    impl ValidatesRequest for RestrictedCheckout {
        async fn authorize(_: &Request) -> laravel::Result<bool> {
            Ok(true)
        }

        async fn rules(&self, _: &Request, rules: Rules) -> laravel::Result<Rules> {
            Ok(rules.field("shippingAddress.countryCode", [Rule::not_one_of(["US"])]))
        }
    }

    let app = api_app(|route: &mut Router| {
        route.post("/checkout", |Valid(order): Valid<RestrictedCheckout>| async move {
            order.shipping_address.country_code
        });
    });

    for blocked in [
        json!({
            "shippingAddress": {"countryCode": "US", "postalCode": "60601"},
            "shippingAddress.countryCode": "CA",
            "phoneNumber": "555-0100"
        }),
        json!({
            "shipping": {"country": "US", "postalCode": "60601"},
            "phoneNumber": "555-0100"
        }),
    ] {
        app.post("/api/checkout").json(blocked).await.assert_status(422);
    }

    app.post("/api/checkout")
        .json(json!({"shipping": {"country": "CA"}, "shippingAddress.countryCode": "US"}))
        .await
        .assert_ok()
        .assert_see("CA");

    let dotted_required = Rules::new().field("a.b", [Rule::required()]);
    assert_eq!(
        errors(&dotted_required, json!({"a.b": "spoof"})).await,
        json!({"a.b": ["The a.b field is required."]})
    );

    let dotted_confirmed = Rules::new().field("user.secret", [Rule::confirmed()]);
    assert_eq!(
        errors(
            &dotted_confirmed,
            json!({"user": {"secret": "pw"}, "user.secret_confirmation": "pw"}),
        )
        .await,
        json!({"user.secret": ["The user.secret field confirmation does not match."]})
    );
    assert_eq!(
        errors(
            &dotted_confirmed,
            json!({"user": {"secret": "pw", "secret_confirmation": "pw"}}),
        )
        .await,
        json!({})
    );
}

#[tokio::test]
async fn submitted_at_resolves_nested_aliases_through_lists_and_maps_and_rejects_noncanonical_indices() {
    #[derive(Deserialize, Validate)]
    struct MultiShipment {
        items: Vec<ShippingAddress>,
        destinations: std::collections::BTreeMap<String, ShippingAddress>,
        items_note: Option<String>,
        map_note: Option<String>,
    }

    impl ValidatesRequest for MultiShipment {
        async fn authorize(_: &Request) -> laravel::Result<bool> {
            Ok(true)
        }

        async fn rules(&self, _: &Request, rules: Rules) -> laravel::Result<Rules> {
            Ok(rules
                .field("items_note", [Rule::required_if("items.0.countryCode", "US")])
                .field(
                    "map_note",
                    [Rule::required_if("destinations.primary.countryCode", "US")],
                ))
        }
    }

    let app = api_app(|route: &mut Router| {
        route.post("/multi", |Valid(_): Valid<MultiShipment>| async { "ok" });
    });

    app.post("/api/multi")
        .json(json!({
            "items": [{"country": "US", "postalCode": "60601"}],
            "destinations": {"primary": {"country": "CA"}}
        }))
        .await
        .assert_status(422)
        .assert_invalid(&["items_note"])
        .assert_valid(&["map_note"]);

    app.post("/api/multi")
        .json(json!({
            "items": {"0": {"country": "US", "postalCode": "60601"}},
            "destinations": {"primary": {"country": "CA"}}
        }))
        .await
        .assert_status(422)
        .assert_invalid(&["items_note"]);

    app.post("/api/multi")
        .json(json!({
            "items": [{"country": "CA"}],
            "destinations": {"primary": {"country": "US", "postalCode": "60601"}}
        }))
        .await
        .assert_status(422)
        .assert_invalid(&["map_note"])
        .assert_valid(&["items_note"]);

    for noncanonical in [
        json!({"items": {"00": {"country": "US", "postalCode": "60601"}}, "destinations": {}}),
        json!({"items": {"+0": {"country": "US", "postalCode": "60601"}}, "destinations": {}}),
    ] {
        app.post("/api/multi")
            .json(noncanonical)
            .await
            .assert_status(422)
            .assert_invalid(&["items"]);
    }
}

#[tokio::test]
async fn unbounded_generic_wrappers_validate_inner_rules_and_nested_aliases() {
    #[derive(Deserialize, Validate)]
    struct UnboundedWrapper<T> {
        inner: T,
    }

    #[derive(Deserialize, Validate)]
    #[validate(anyone)]
    struct WrappedOrder {
        shipping: UnboundedWrapper<ShippingAddress>,
        #[validate(required_if(shipping.inner.country_code, "US"))]
        phone: Option<String>,
    }

    let app = api_app(|route: &mut Router| {
        route.post("/wrapped", |Valid(_): Valid<WrappedOrder>| async { "ok" });
    });

    app.post("/api/wrapped")
        .json(json!({"shipping": {"inner": {"country": "US"}}}))
        .await
        .assert_status(422)
        .assert_invalid(&["shipping.inner.postalCode", "phone"]);

    app.post("/api/wrapped")
        .json(json!({"shipping": {"inner": {"country": "US", "postalCode": "60601"}}, "phone": "555-0100"}))
        .await
        .assert_ok();
}

#[tokio::test]
async fn each_item_rules_compose_with_validate_structs_and_scrub_passwords() {
    #[derive(Debug, Deserialize, Validate)]
    struct SecretLine {
        #[validate(required, max_length(5))]
        sku: String,
        pin: laravel::hash::Password,
    }

    #[derive(Debug, Deserialize, Validate)]
    #[validate(anyone)]
    struct SecretOrder {
        #[validate(each(required))]
        items: Vec<Option<SecretLine>>,
        #[validate(each(required))]
        mapped: std::collections::BTreeMap<String, Option<SecretLine>>,
    }

    #[derive(Debug, Deserialize, Validate)]
    struct PlainOrder {
        items: Vec<Option<SecretLine>>,
    }

    impl ValidatesRequest for PlainOrder {
        async fn authorize(_: &Request) -> laravel::Result<bool> {
            Ok(true)
        }

        async fn rules(&self, _: &Request, rules: Rules) -> laravel::Result<Rules> {
            Ok(rules.each_value("items", [Rule::required()]))
        }
    }

    let app = session_app(|routing: &mut Routing| {
        routing.api(|route: &mut Router| {
            route.post("/orders", |Valid(_): Valid<SecretOrder>| async { "ok" });
            route.post("/runtime-each", |Valid(_): Valid<PlainOrder>| async { "ok" });
        });
        routing.web(|route: &mut Router| {
            route.post("/orders", |Valid(_): Valid<SecretOrder>| async { "ok" });
        });
    });

    let payload = json!({
        "items": [null, {"sku": "toolong", "pin": "each-secret-1"}],
        "mapped": {"primary": {"sku": "alsolong", "pin": "each-secret-2"}}
    });

    app.post("/api/orders")
        .json(payload.clone())
        .await
        .assert_status(422)
        .assert_json_path(
            "errors",
            json!({
                "items.0": ["The items.0 field is required."],
                "items.1.sku": ["The items.1.sku field must not be greater than 5 characters."],
                "mapped.primary.sku": ["The mapped.primary.sku field must not be greater than 5 characters."],
            }),
        );

    app.post("/orders")
        .header("referer", "/form")
        .json(payload)
        .header("accept", "text/html")
        .await
        .assert_redirect_to("/form")
        .assert_session_has(
            "_old_input",
            json!({
                "items": [null, {"sku": "toolong"}],
                "mapped": {"primary": {"sku": "alsolong"}}
            }),
        );

    app.post("/api/runtime-each")
        .json(json!({"items": [null, {"sku": "toolong", "pin": "each-secret-3"}]}))
        .await
        .assert_status(422)
        .assert_invalid(&["items.0", "items.1.sku"]);
}

#[tokio::test]
async fn standard_containers_validate_inner_types_and_scrub_passwords() {
    use std::collections::BTreeSet;

    #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Deserialize, Validate)]
    struct Item {
        #[validate(required, min_length(3))]
        sku: String,
    }

    #[derive(Deserialize, Validate)]
    #[validate(anyone)]
    struct ContainerForm {
        set: BTreeSet<Item>,
        boxed: Box<Item>,
        boxed_addr: Box<ShippingAddress>,
        #[validate(required_if(boxed_addr.country_code, "US"))]
        note: Option<String>,
        boxed_pw: Option<Box<laravel::hash::Password>>,
    }

    let app = session_app(|routing: &mut Routing| {
        routing.api(|route: &mut Router| {
            route.post("/containers", |Valid(_): Valid<ContainerForm>| async { "ok" });
        });
        routing.web(|route: &mut Router| {
            route.post("/containers", |Valid(_): Valid<ContainerForm>| async { "ok" });
        });
    });

    let payload = json!({
        "set": [{"sku": "z"}],
        "boxed": {"sku": "b"},
        "boxed_addr": {"country": "US", "postalCode": "60601"},
        "boxed_pw": null,
        "boxed_pw_confirmation": "orphan-box-secret",
    });

    app.post("/api/containers")
        .json(payload.clone())
        .await
        .assert_status(422)
        .assert_invalid(&["set.0.sku", "boxed.sku", "note"]);

    app.post("/containers")
        .header("referer", "/form")
        .json(payload)
        .header("accept", "text/html")
        .await
        .assert_redirect_to("/form")
        .assert_session_missing("_old_input.boxed_pw")
        .assert_session_missing("_old_input.boxed_pw_confirmation");
}

#[tokio::test]
async fn conditional_rules_distinguish_nested_defaults_from_decode_placeholders() {
    #[derive(Deserialize, Validate)]
    struct Delivery {
        #[serde(default)]
        express: bool,
    }

    #[derive(Deserialize, Validate)]
    #[validate(anyone)]
    struct Order {
        #[serde(alias = "shipping")]
        delivery: Delivery,
        #[validate(required_if(delivery.express, false))]
        reason: Option<String>,
        #[validate(required_if_declined(delivery.express))]
        note: Option<String>,
    }

    let app = api_app(|route| {
        route.post("/order", |Valid(_): Valid<Order>| async { "ok" });
    });

    for (body, field) in [
        (json!({}), "delivery"),
        (json!({"delivery": "bad"}), "delivery"),
        (json!({"shipping": "bad"}), "shipping"),
    ] {
        app.post("/api/order")
            .json(body)
            .await
            .assert_invalid(&[field])
            .assert_valid(&["reason", "note"]);
    }

    app.post("/api/order")
        .json(json!({"delivery": {}}))
        .await
        .assert_invalid(&["reason", "note"]);
}

#[tokio::test]
async fn boolean_decoding_and_accepted_declined_rules_never_disagree() {
    #[derive(Debug, Deserialize, Validate)]
    #[validate(anyone)]
    struct ShippingToggle {
        express: bool,
        #[validate(required_if_accepted(express))]
        tracking: Option<String>,
        #[validate(required_if_declined(express))]
        reason: Option<String>,
    }

    let app = api_app(|route: &mut Router| {
        route.post("/toggle", |Valid(toggle): Valid<ShippingToggle>| async move {
            format!("{}", toggle.express)
        });
    });

    for ambiguous in ["TRUE", "True", "YES", "Yes", "ON", "FALSE", "False", "NO", "No", "OFF"] {
        app.post("/api/toggle")
            .json(json!({"express": ambiguous}))
            .await
            .assert_status(422)
            .assert_invalid(&["express"]);
    }

    app.post("/api/toggle")
        .json(json!({"express": "true"}))
        .await
        .assert_status(422)
        .assert_invalid(&["tracking"]);

    app.post("/api/toggle")
        .json(json!({"express": "yes", "tracking": "1Z999"}))
        .await
        .assert_ok()
        .assert_see("true");

    app.post("/api/toggle")
        .json(json!({"express": "no"}))
        .await
        .assert_status(422)
        .assert_invalid(&["reason"]);

    app.post("/api/toggle")
        .json(json!({"express": "off", "reason": "standard"}))
        .await
        .assert_ok()
        .assert_see("false");
}

#[tokio::test]
async fn typed_coercion_cannot_bypass_comparison_choice_distinct_or_membership_rules() {
    type AccountId = u64;

    #[derive(Debug, Deserialize, Validate)]
    #[validate(anyone)]
    struct CoercionGuard {
        from_id: AccountId,
        #[validate(different(from_id))]
        to_id: AccountId,
        #[validate(not_one_of(["1", "2"]))]
        blocked_id: AccountId,
        #[validate(distinct, doesnt_contain([1]))]
        ids: Vec<AccountId>,
        #[validate(each(not_one_of(["9"])))]
        each_ids: Vec<AccountId>,
        flag_a: bool,
        #[validate(different(flag_a))]
        flag_b: bool,
        #[validate(not_one_of(["true"]))]
        no_true: bool,
        #[validate(distinct, doesnt_contain([true]))]
        flags: Vec<bool>,
        #[validate(each(distinct, doesnt_contain([7])))]
        nested_ids: Vec<Vec<AccountId>>,
    }

    let app = api_app(|route: &mut Router| {
        route.post("/guard", |Valid(_): Valid<CoercionGuard>| async { "ok" });
    });

    let base = || {
        json!({
            "from_id": 42,
            "to_id": 99,
            "blocked_id": 5,
            "ids": [3, 4],
            "each_ids": [5],
            "flag_a": true,
            "flag_b": false,
            "no_true": false,
            "flags": [false],
            "nested_ids": [[3, 4]],
        })
    };

    app.post("/api/guard").json(base()).await.assert_ok();

    for same_as_42 in [json!("42"), json!("042"), json!("+42")] {
        let mut body = base();
        body["to_id"] = same_as_42;
        app.post("/api/guard")
            .json(body)
            .await
            .assert_status(422)
            .assert_invalid(&["to_id"]);
    }

    for blocked in [json!(1), json!("1"), json!("01"), json!("+1")] {
        let mut body = base();
        body["blocked_id"] = blocked;
        app.post("/api/guard")
            .json(body)
            .await
            .assert_status(422)
            .assert_invalid(&["blocked_id"]);
    }

    for bad_ids in [
        json!([3, "3"]),
        json!(["3", "03"]),
        json!(["3", "+3"]),
        json!(["1"]),
        json!(["01"]),
        json!(["+1"]),
    ] {
        let mut body = base();
        body["ids"] = bad_ids;
        app.post("/api/guard")
            .json(body)
            .await
            .assert_status(422)
            .assert_invalid(&["ids"]);
    }

    for bad_each in [json!(["09"]), json!(["+9"]), json!([9])] {
        let mut body = base();
        body["each_ids"] = bad_each;
        app.post("/api/guard")
            .json(body)
            .await
            .assert_status(422)
            .assert_invalid(&["each_ids.0"]);
    }

    for truthy in [json!("true"), json!("yes"), json!("on"), json!(1), json!("1")] {
        let mut body = base();
        body["flag_b"] = truthy.clone();
        app.post("/api/guard")
            .json(body)
            .await
            .assert_status(422)
            .assert_invalid(&["flag_b"]);

        let mut body = base();
        body["no_true"] = truthy.clone();
        app.post("/api/guard")
            .json(body)
            .await
            .assert_status(422)
            .assert_invalid(&["no_true"]);

        let mut body = base();
        body["flags"] = json!([truthy]);
        app.post("/api/guard")
            .json(body)
            .await
            .assert_status(422)
            .assert_invalid(&["flags"]);
    }

    let mut body = base();
    body["flags"] = json!([false, "no"]);
    app.post("/api/guard")
        .json(body)
        .await
        .assert_status(422)
        .assert_invalid(&["flags"]);

    let mut body = base();
    body["nested_ids"] = json!([[7, "07"]]);
    app.post("/api/guard")
        .json(body)
        .await
        .assert_status(422)
        .assert_invalid(&["nested_ids.0"]);
}

#[tokio::test]
async fn query_lenient_fallbacks_revalidate_cross_field_and_required_rules() {
    use laravel::http::Query;

    #[laravel::query]
    #[derive(Serialize)]
    struct ReportQuery {
        #[default = 10]
        #[validate(max_value(100))]
        limit: u32,
        #[validate(required, lte(limit))]
        offset: u32,
    }

    #[laravel::query]
    #[derive(Serialize)]
    struct ConditionalQuery {
        mode: String,
        #[validate(required_if(mode, "custom"))]
        filter: Option<String>,
        #[validate(required)]
        tag: Option<String>,
    }

    #[laravel::query]
    #[derive(Serialize)]
    struct FallbackWithoutQuery {
        #[validate(max_value(100))]
        max: Option<u32>,
        #[validate(required_without(max))]
        fallback: Option<String>,
    }

    let app = api_app(|route: &mut Router| {
        route.get("/report", |Query(query): Query<ReportQuery>| async move { Json(query) });
        route.get("/conditional", |Query(query): Query<ConditionalQuery>| async move {
            Json(query)
        });
        route.get(
            "/fallback-without",
            |Query(query): Query<FallbackWithoutQuery>| async move { Json(query) },
        );
    });

    app.get("/api/report?limit=999999&offset=500")
        .await
        .assert_status(400)
        .assert_json_path(
            "errors.offset",
            json!(["The offset field must be less than or equal to 10."]),
        );
    app.get("/api/report?limit=999999&offset=5")
        .await
        .assert_ok()
        .assert_exact_json(json!({"limit": 10, "offset": 5}));
    app.get("/api/report?limit=50&offset=25")
        .await
        .assert_ok()
        .assert_exact_json(json!({"limit": 50, "offset": 25}));

    for url in [
        "/api/conditional?mode=custom&tag=rust",
        "/api/conditional?mode=custom&filter=&tag=rust",
    ] {
        app.get(url).await.assert_status(400).assert_json_path(
            "errors.filter",
            json!(["The filter field is required when mode is custom."]),
        );
    }
    app.get("/api/conditional?mode=basic")
        .await
        .assert_status(400)
        .assert_json_path("errors.tag", json!(["The tag field is required."]));
    app.get("/api/conditional?mode=basic&tag=rust")
        .await
        .assert_ok()
        .assert_exact_json(json!({"mode": "basic", "filter": null, "tag": "rust"}));
    app.get("/api/conditional?mode=custom&filter=active&tag=rust")
        .await
        .assert_ok()
        .assert_exact_json(json!({"mode": "custom", "filter": "active", "tag": "rust"}));

    app.get("/api/fallback-without?max=abc")
        .await
        .assert_status(400)
        .assert_json_path(
            "errors.fallback",
            json!(["The fallback field is required when max is not present."]),
        );
    app.get("/api/fallback-without?max=50")
        .await
        .assert_ok()
        .assert_exact_json(json!({"max": 50, "fallback": null}));
}

#[tokio::test]
async fn serde_rename_all_lowercase_matches_serde_field_name() {
    #[derive(Deserialize, Validate)]
    #[validate(anyone)]
    #[serde(rename_all = "lowercase")]
    #[expect(
        non_snake_case,
        reason = "exercise serde rename_all lowercase on mixed-case Rust field"
    )]
    struct LowercaseInput {
        #[validate(required, min_length(5))]
        userId: String,
    }

    let app = api_app(|route: &mut Router| {
        route.post(
            "/lower",
            |Valid(input): Valid<LowercaseInput>| async move { input.userId },
        );
    });

    app.post("/api/lower")
        .json(json!({"userId": "ab"}))
        .await
        .assert_status(422)
        .assert_invalid(&["userId"]);

    app.post("/api/lower")
        .json(json!({"userId": "abcdef"}))
        .await
        .assert_ok()
        .assert_see("abcdef");
}

#[tokio::test]
async fn unit_enum_rejects_object_wrapping_type_confusion() {
    #[derive(Debug, PartialEq, Deserialize, serde::Serialize, laravel::Enum)]
    enum Role {
        User,
        Admin,
    }

    #[derive(Deserialize, Validate)]
    #[validate(anyone)]
    struct Payload {
        #[validate(not_one_of(["Admin"]))]
        role: Role,
    }

    let app = api_app(|route: &mut Router| {
        route.post("/role", |Valid(_): Valid<Payload>| async { "ok" });
    });

    for payload in [
        json!({"role": {"Admin": null}}),
        json!({"role": {"Admin": "anything"}}),
        json!({"role": {"User": null}}),
        json!({"role": "Admin"}),
    ] {
        app.post("/api/role").json(payload).await.assert_status(422);
    }

    app.post("/api/role")
        .form([("role[Admin]", "anything")])
        .await
        .assert_status(422)
        .assert_invalid(&["role"]);

    app.post("/api/role").json(json!({"role": "User"})).await.assert_ok();
}

#[tokio::test]
async fn aliased_and_wrapped_passwords_enforce_72_byte_limit_even_with_password_rules() {
    type Secret = laravel::hash::Password;

    #[derive(Deserialize, Validate)]
    #[validate(anyone)]
    struct PasswordForm {
        #[validate(password)]
        aliased: Option<Secret>,
        #[validate(password)]
        boxed: Option<Box<laravel::hash::Password>>,
        #[serde(default)]
        #[validate(each(password))]
        list: Vec<Secret>,
    }

    let app = api_app(|route: &mut Router| {
        route.post("/pw", |Valid(_): Valid<PasswordForm>| async { "ok" });
    });

    let too_long = format!("Aa1!{}", "a".repeat(69));
    assert_eq!(too_long.len(), 73);
    let max_ok = format!("Aa1!{}", "a".repeat(68));
    assert_eq!(max_ok.len(), 72);

    app.post("/api/pw")
        .json(json!({"aliased": too_long, "boxed": too_long, "list": [too_long]}))
        .await
        .assert_status(422)
        .assert_invalid(&["aliased", "boxed", "list.0"]);

    app.post("/api/pw")
        .json(json!({"aliased": max_ok, "boxed": max_ok, "list": [max_ok]}))
        .await
        .assert_ok();
}

#[tokio::test]
async fn query_lenient_defaults_enforce_cross_field_rules_after_stripping() {
    use laravel::http::Query;

    #[laravel::query]
    #[derive(Serialize)]
    struct HardenedQuery {
        #[default = 10]
        #[validate(max_value(100))]
        limit: u32,
        #[validate(different(limit))]
        other_limit: u32,
        #[validate(prohibited_if(limit, 10))]
        prohibited_when_ten: Option<String>,
        #[validate(required_if(limit, 10))]
        required_when_ten: Option<String>,
    }

    let app = api_app(|route: &mut Router| {
        route.get("/q", |Query(query): Query<HardenedQuery>| async move { Json(query) });
    });

    // Stripped `limit=999` falls back to default 10, so `different(limit)` rejects `other_limit=10`...
    app.get("/api/q?limit=999&other_limit=10&required_when_ten=ok")
        .await
        .assert_status(400)
        .assert_invalid(&["other_limit"]);

    // Omitted `limit` also defaults to 10...
    app.get("/api/q?other_limit=10&required_when_ten=ok")
        .await
        .assert_status(400)
        .assert_invalid(&["other_limit"]);

    // Missing `required_when_ten` fails `required_if(limit, 10)` once `limit` strips to 10...
    app.get("/api/q?limit=999&other_limit=20")
        .await
        .assert_status(400)
        .assert_invalid(&["required_when_ten"]);

    // Lenient `prohibited_when_ten` is stripped to `None` when `limit` falls back to 10, never reaching the handler...
    app.get("/api/q?limit=999&other_limit=20&required_when_ten=ok&prohibited_when_ten=YES")
        .await
        .assert_ok()
        .assert_exact_json(json!({
            "limit": 10,
            "other_limit": 20,
            "prohibited_when_ten": null,
            "required_when_ten": "ok"
        }));
}

#[tokio::test]
async fn different_and_same_ignore_object_key_order_on_nested_structs() {
    #[derive(Deserialize, Validate)]
    struct StreetAddress {
        #[validate(required)]
        city: String,
        #[validate(required)]
        zip: String,
    }

    #[derive(Deserialize, Validate)]
    #[validate(anyone)]
    struct Shipment {
        billing: StreetAddress,
        #[validate(different(billing))]
        shipping: StreetAddress,
        #[validate(same(billing))]
        confirm_billing: StreetAddress,
    }

    let app = api_app(|route: &mut Router| {
        route.post("/ship", |Valid(_): Valid<Shipment>| async { "ok" });
    });

    app.post("/api/ship")
        .json(json!({
            "billing": {"city": "Austin", "zip": "78701"},
            "shipping": {"zip": "78701", "city": "Austin"},
            "confirm_billing": {"zip": "78701", "city": "Austin"}
        }))
        .await
        .assert_status(422)
        .assert_invalid(&["shipping"])
        .assert_valid(&["confirm_billing"]);

    app.post("/api/ship")
        .json(json!({
            "billing": {"city": "Austin", "zip": "78701"},
            "shipping": {"zip": "60601", "city": "Chicago"},
            "confirm_billing": {"zip": "78701", "city": "Austin"}
        }))
        .await
        .assert_ok();
}

#[tokio::test]
async fn canonical_form_parity_holds_for_uuid_ulid_ip_and_timestamp() {
    #[derive(Deserialize, Validate)]
    #[validate(anyone)]
    struct CanonicalForm {
        id_a: uuid::Uuid,
        #[validate(different(id_a), not_one_of(["550e8400-e29b-41d4-a716-446655440000"]))]
        id_b: uuid::Uuid,
        #[validate(distinct, doesnt_contain(["550e8400-e29b-41d4-a716-446655440000"]))]
        uuids: Vec<uuid::Uuid>,
        ulid_a: laravel::str::Ulid,
        #[validate(different(ulid_a))]
        ulid_b: laravel::str::Ulid,
        ip_a: std::net::IpAddr,
        #[validate(different(ip_a), not_one_of(["::1"]))]
        ip_b: std::net::IpAddr,
        #[validate(distinct)]
        ips: Vec<std::net::IpAddr>,
        ts_a: laravel::time::Timestamp,
        #[validate(different(ts_a))]
        ts_b: laravel::time::Timestamp,
        #[validate(required_if(ip_a, "::1"))]
        loopback_reason: Option<String>,
    }

    let app = api_app(|route: &mut Router| {
        route.post("/canonical", |Valid(_): Valid<CanonicalForm>| async { "ok" });
    });

    app.post("/api/canonical")
        .json(json!({
            "id_a": "550e8400-e29b-41d4-a716-446655440000",
            "id_b": "550E8400-E29B-41D4-A716-446655440000",
            "uuids": ["550E8400-E29B-41D4-A716-446655440000", "550e8400-e29b-41d4-a716-446655440000"],
            "ulid_a": "01ARZ3NDEKTSV4RRFFQ69G5FAV",
            "ulid_b": "01arz3ndektsv4rrffq69g5fav",
            "ip_a": "0:0:0:0:0:0:0:1",
            "ip_b": "0000:0000:0000:0000:0000:0000:0000:0001",
            "ips": ["::1", "0:0:0:0:0:0:0:1"],
            "ts_a": "2025-01-01T00:00:00Z",
            "ts_b": "2025-01-01T01:00:00+01:00"
        }))
        .await
        .assert_status(422)
        .assert_invalid(&["id_b", "uuids", "ulid_b", "ip_b", "ips", "ts_b", "loopback_reason"]);

    app.post("/api/canonical")
        .json(json!({
            "id_a": "550e8400-e29b-41d4-a716-446655440000",
            "id_b": "660e8400-e29b-41d4-a716-446655440000",
            "uuids": ["660e8400-e29b-41d4-a716-446655440000"],
            "ulid_a": "01ARZ3NDEKTSV4RRFFQ69G5FAV",
            "ulid_b": "01ARZ3NDEKTSV4RRFFQ69G5FAW",
            "ip_a": "0:0:0:0:0:0:0:1",
            "ip_b": "127.0.0.1",
            "ips": ["::1", "127.0.0.1"],
            "ts_a": "2025-01-01T00:00:00Z",
            "ts_b": "2025-01-01T02:00:00+01:00",
            "loopback_reason": "local test"
        }))
        .await
        .assert_ok();
}

#[tokio::test]
async fn floats_validate_decoded_ieee_values_and_bigdecimal_keeps_precision_above_f64_max() {
    #[derive(Deserialize, Validate)]
    #[validate(anyone)]
    struct NumericParity {
        zero64: f64,
        one64: f64,
        #[validate(gt(zero64), different(zero64))]
        tiny64: f64,
        #[validate(lt(one64), different(one64), not_one_of(["1"]))]
        near_one64: f64,
        #[validate(distinct)]
        list64: Vec<f64>,
        zero32: f32,
        one32: f32,
        #[validate(gt(zero32), different(zero32))]
        tiny32: f32,
        #[validate(lt(one32), different(one32))]
        near_one32: f32,
        big_a: laravel::numeric::Decimal,
        #[validate(different(big_a))]
        big_b: laravel::numeric::Decimal,
    }

    let app = api_app(|route: &mut Router| {
        route.post("/num", |Valid(_): Valid<NumericParity>| async { "ok" });
    });

    app.post("/api/num")
        .json(json!({
            "zero64": 0.0,
            "one64": 1.0,
            "tiny64": "1e-400",
            "near_one64": "0.99999999999999999",
            "list64": [1.0, "0.99999999999999999"],
            "zero32": 0.0,
            "one32": 1.0,
            "tiny32": "1e-50",
            "near_one32": "0.99999999",
            "big_a": "1e309",
            "big_b": "10e308"
        }))
        .await
        .assert_status(422)
        .assert_invalid(&["tiny64", "near_one64", "list64", "tiny32", "near_one32", "big_b"]);

    app.post("/api/num")
        .json(json!({
            "zero64": 0.0,
            "one64": 1.0,
            "tiny64": "1e-300",
            "near_one64": "0.5",
            "list64": [1.0, 2.0],
            "zero32": 0.0,
            "one32": 1.0,
            "tiny32": "1e-30",
            "near_one32": "0.5",
            "big_a": "1e309",
            "big_b": "1.000000000000000000000001e309"
        }))
        .await
        .assert_ok();
}

#[tokio::test]
async fn map_key_canonicalization_collisions_and_set_deduplication_are_enforced() {
    use std::collections::{BTreeSet, HashMap, HashSet};

    #[derive(Deserialize, Validate)]
    #[validate(anyone)]
    struct CollectionGuards {
        #[validate(min_items(2))]
        by_u32: HashMap<u32, String>,
        #[validate(min_items(1))]
        by_i32: HashMap<i32, String>,
        #[validate(min_items(2), contains(["required"]))]
        by_uuid: HashMap<uuid::Uuid, String>,
        #[validate(min_items(2), contains(["required"]))]
        by_ip: HashMap<std::net::IpAddr, String>,
        #[validate(min_items(2))]
        tags: HashSet<String>,
        #[validate(min_items(2))]
        ids: BTreeSet<u32>,
    }

    let app = api_app(|route: &mut Router| {
        route.post("/cols", |Valid(_): Valid<CollectionGuards>| async { "ok" });
    });

    app.post("/api/cols")
        .json(json!({
            "by_u32": {"1": "a", "01": "b"},
            "by_i32": {"0": "a", "-0": "b"},
            "by_uuid": {
                "550e8400-e29b-41d4-a716-446655440000": "required",
                "550E8400-E29B-41D4-A716-446655440000": "overwritten"
            },
            "by_ip": {
                "::1": "required",
                "0:0:0:0:0:0:0:1": "overwritten"
            },
            "tags": ["rust", "rust"],
            "ids": [1, "01"]
        }))
        .await
        .assert_status(422)
        .assert_invalid(&["by_u32", "by_i32.-0", "by_uuid", "by_ip", "tags", "ids"]);

    app.post("/api/cols")
        .json(json!({
            "by_u32": {"1": "a", "2": "b"},
            "by_i32": {"0": "a", "-1": "b"},
            "by_uuid": {
                "550e8400-e29b-41d4-a716-446655440000": "required",
                "660e8400-e29b-41d4-a716-446655440000": "other"
            },
            "by_ip": {
                "::1": "required",
                "127.0.0.1": "other"
            },
            "tags": ["rust", "laravel"],
            "ids": [1, "2"]
        }))
        .await
        .assert_ok();
}

#[tokio::test]
async fn sparse_numeric_object_keys_cannot_bypass_index_targeted_rules() {
    #[derive(Deserialize, Validate)]
    struct IndexedOrder {
        items: Vec<String>,
        approval: Option<String>,
    }

    impl ValidatesRequest for IndexedOrder {
        async fn authorize(_: &Request) -> laravel::Result<bool> {
            Ok(true)
        }

        async fn rules(&self, _: &Request, rules: Rules) -> laravel::Result<Rules> {
            Ok(rules
                .field("items.0", [Rule::not_one_of(["admin"])])
                .field("approval", [Rule::required_if("items.0", "vip")]))
        }
    }

    let app = api_app(|route: &mut Router| {
        route.post("/indexed", |Valid(_): Valid<IndexedOrder>| async { "ok" });
    });

    app.post("/api/indexed")
        .json(json!({"items": {"5": "admin"}}))
        .await
        .assert_status(422)
        .assert_invalid(&["items.5"]);

    app.post("/api/indexed")
        .json(json!({"items": {"5": "vip"}}))
        .await
        .assert_status(422)
        .assert_invalid(&["approval"]);

    app.post("/api/indexed")
        .json(json!({"items": {"5": "ok", "10": "admin"}}))
        .await
        .assert_ok();
}

#[tokio::test]
async fn aliased_nested_structs_and_collections_scrub_passwords_under_every_alias() {
    #[derive(Deserialize, Validate)]
    struct Creds {
        #[validate(required, min_length(5))]
        label: String,
        #[serde(alias = "passcode")]
        pin: laravel::hash::Password,
    }

    #[derive(Deserialize, Validate)]
    #[validate(anyone)]
    struct AliasedSecrets {
        #[serde(alias = "creds")]
        credentials: Creds,
        #[serde(alias = "list")]
        items: Vec<Creds>,
    }

    let app = session_app(|routing: &mut Routing| {
        routing.web(|route: &mut Router| {
            route.post("/aliased", |Valid(_): Valid<AliasedSecrets>| async { "ok" });
        });
    });

    let response = app
        .post("/aliased")
        .header("referer", "/form")
        .json(json!({
            "credentials": {"label": "bad", "pin": "leak-1"},
            "creds": {"label": "bad", "pin": "leak-2", "passcode": "leak-3"},
            "items": [{"label": "bad", "pin": "leak-4"}],
            "list": [{"label": "bad", "pin": "leak-5"}]
        }))
        .header("accept", "text/html")
        .await;
    response.assert_redirect_to("/form");
    let old = response.session("_old_input").expect("_old_input").to_string();
    for secret in ["leak-1", "leak-2", "leak-3", "leak-4", "leak-5"] {
        assert!(!old.contains(secret), "leaked {secret} in _old_input: {old}");
    }
}

#[tokio::test]
async fn recursive_schema_aware_equality_and_hashing_cover_nested_containers_and_structs() {
    #[derive(Deserialize, Validate)]
    struct InnerRow {
        #[serde(alias = "item_id")]
        id: u32,
        active: bool,
    }

    #[derive(Deserialize, Validate)]
    #[validate(anyone)]
    struct RecursiveParity {
        #[validate(distinct)]
        matrix: Vec<Vec<u32>>,
        #[validate(distinct)]
        rows: Vec<InnerRow>,
        billing: InnerRow,
        #[validate(different(billing))]
        shipping: InnerRow,
    }

    let app = api_app(|route: &mut Router| {
        route.post("/rec", |Valid(_): Valid<RecursiveParity>| async { "ok" });
    });

    app.post("/api/rec")
        .json(json!({
            "matrix": [[1, 2], ["01", "2"]],
            "rows": [{"id": 1, "active": true}, {"item_id": "01", "active": "yes"}],
            "billing": {"id": 1, "active": true},
            "shipping": {"active": "yes", "item_id": "01"}
        }))
        .await
        .assert_status(422)
        .assert_invalid(&["matrix", "rows", "shipping"]);

    app.post("/api/rec")
        .json(json!({
            "matrix": [[1, 2], [1, 3]],
            "rows": [{"id": 1, "active": true}, {"item_id": "2", "active": "yes"}],
            "billing": {"id": 1, "active": true},
            "shipping": {"active": "no", "item_id": "1"}
        }))
        .await
        .assert_ok();
}

#[tokio::test]
async fn double_wrapped_option_items_still_run_implicit_each_rules_on_null() {
    #[derive(Deserialize, Validate)]
    struct Entry {
        #[validate(required)]
        name: String,
    }

    #[derive(Deserialize, Validate)]
    #[validate(anyone)]
    struct DoubleNullable {
        #[validate(each(required))]
        strings: Vec<Option<Option<String>>>,
        #[validate(each(required))]
        entries: Vec<Option<Option<Entry>>>,
    }

    let app = api_app(|route: &mut Router| {
        route.post("/dbl", |Valid(_): Valid<DoubleNullable>| async { "ok" });
    });

    app.post("/api/dbl")
        .json(json!({"strings": [null], "entries": [null]}))
        .await
        .assert_status(422)
        .assert_invalid(&["strings.0", "entries.0"]);

    app.post("/api/dbl")
        .json(json!({"strings": ["ok"], "entries": [{"name": "ok"}]}))
        .await
        .assert_ok();
}

#[tokio::test]
async fn condition_matches_numeric_zero_and_one_against_bool_fields() {
    #[derive(Deserialize, Validate)]
    #[validate(anyone)]
    struct FlagConditions {
        flag: bool,
        #[validate(required_if(flag, 1))]
        when_one: Option<String>,
        #[validate(required_if(flag, 0))]
        when_zero: Option<String>,
    }

    let app = api_app(|route: &mut Router| {
        route.post("/flags", |Valid(_): Valid<FlagConditions>| async { "ok" });
    });

    for truthy in [json!(true), json!("yes"), json!("on"), json!(1), json!("1")] {
        app.post("/api/flags")
            .json(json!({"flag": truthy}))
            .await
            .assert_status(422)
            .assert_invalid(&["when_one"])
            .assert_valid(&["when_zero"]);
    }

    for falsy in [json!(false), json!("no"), json!("off"), json!(0), json!("0")] {
        app.post("/api/flags")
            .json(json!({"flag": falsy}))
            .await
            .assert_status(422)
            .assert_invalid(&["when_zero"])
            .assert_valid(&["when_one"]);
    }
}

#[tokio::test]
async fn nested_maps_sets_and_enum_collections_preserve_canonical_schemas() {
    use std::collections::{HashMap, HashSet};
    use std::net::IpAddr;

    #[derive(Deserialize, PartialEq, Eq, Hash, serde::Serialize, laravel::Enum)]
    #[serde(rename_all = "snake_case")]
    enum Role {
        Admin,
        Member,
    }

    #[derive(Deserialize, Validate)]
    struct Member {
        #[validate(required)]
        #[serde(alias = "n")]
        name: String,
    }

    #[derive(Deserialize, Validate)]
    #[validate(anyone)]
    struct DeepSchemas {
        #[validate(distinct)]
        uuid_maps: Vec<HashMap<uuid::Uuid, String>>,
        member_maps: Vec<HashMap<uuid::Uuid, Member>>,
        ip_maps: HashMap<String, HashMap<IpAddr, String>>,
        str_set_a: HashSet<String>,
        #[validate(different(str_set_a))]
        str_set_b: HashSet<String>,
        #[validate(distinct)]
        nested_str_sets: Vec<HashSet<String>>,
        #[validate(distinct)]
        nested_role_sets: Vec<HashSet<Role>>,
        #[validate(min_items(2))]
        set_of_lists: HashSet<Vec<String>>,
    }

    let app = api_app(|route: &mut Router| {
        route.post("/deep", |Valid(_): Valid<DeepSchemas>| async { "ok" });
    });

    app.post("/api/deep")
        .json(json!({
            "uuid_maps": [
                { "550e8400-e29b-41d4-a716-446655440000": "a" },
                { "550E8400-E29B-41D4-A716-446655440000": "a" }
            ],
            "member_maps": [
                {
                    "550e8400-e29b-41d4-a716-446655440000": { "name": "Alice" },
                    "550E8400-E29B-41D4-A716-446655440000": { "n": "Bob" }
                }
            ],
            "ip_maps": {
                "prod": {
                    "::1": "primary",
                    "0:0:0:0:0:0:0:1": "duplicate"
                }
            },
            "str_set_a": ["a", "b"],
            "str_set_b": ["b", "a", "a"],
            "nested_str_sets": [["x", "y"], ["y", "x", "y"]],
            "nested_role_sets": [["admin", "member"], ["member", "admin"]],
            "set_of_lists": [["a"], { "0": "a" }]
        }))
        .await
        .assert_status(422)
        .assert_invalid(&[
            "uuid_maps",
            "member_maps.0",
            "ip_maps.prod",
            "str_set_b",
            "nested_str_sets",
            "nested_role_sets",
            "set_of_lists",
        ]);

    app.post("/api/deep")
        .json(json!({
            "uuid_maps": [
                { "550e8400-e29b-41d4-a716-446655440000": "a" },
                { "660e8400-e29b-41d4-a716-446655440000": "a" }
            ],
            "member_maps": [
                { "550e8400-e29b-41d4-a716-446655440000": { "name": "Alice" } }
            ],
            "ip_maps": {
                "prod": { "::1": "primary", "127.0.0.1": "secondary" }
            },
            "str_set_a": ["a", "b"],
            "str_set_b": ["a", "c"],
            "nested_str_sets": [["x", "y"], ["x", "z"]],
            "nested_role_sets": [["admin"], ["member"]],
            "set_of_lists": [["a"], ["b"]]
        }))
        .await
        .assert_ok();
}

#[tokio::test]
async fn password_scrubbing_covers_mismatched_shapes_cycles_and_aliased_dotted_rules() {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    use laravel::hash::Password;

    #[derive(Deserialize, Validate)]
    struct Account {
        secret: Password,
    }

    #[derive(Deserialize, Validate)]
    struct CycleNode {
        next: Option<Box<CycleNode>>,
    }

    #[derive(Deserialize, Validate)]
    struct Profile {
        #[serde(alias = "pass")]
        secret: String,
    }

    #[derive(Deserialize, Validate)]
    struct ScrubbingInput {
        #[validate(required)]
        label: String,
        creds: Account,
        accounts: HashMap<String, Account>,
        direct: Account,
        cycle: Option<CycleNode>,
        #[serde(alias = "acct")]
        profile: Profile,
    }

    impl ValidatesRequest for ScrubbingInput {
        async fn authorize(_: &Request) -> laravel::Result<bool> {
            Ok(true)
        }

        async fn rules(&self, _: &Request, rules: Rules) -> laravel::Result<Rules> {
            Ok(rules.field("profile.secret", [Rule::password()]))
        }
    }

    let debug_output = Arc::new(Mutex::new(String::new()));
    let captured = debug_output.clone();

    let app = session_app(|routing: &mut Routing| {
        routing.web(move |route: &mut Router| {
            route.post("/scrub", move |request: Request| {
                let captured = captured.clone();
                async move {
                    let result = request.validate::<ScrubbingInput>().await;
                    *captured.lock().unwrap() = format!("{request:?}");
                    result?;
                    Ok::<_, laravel::Error>("ok")
                }
            });
            route.get("/old", |request: Request| async move {
                let session = request.session()?;
                Ok::<_, laravel::Error>(Json(session.get::<Value>("_old_input").unwrap_or(Value::Null)))
            });
        });
    });

    let overlong = "X".repeat(73);

    let response = app
        .post("/scrub")
        .header("referer", "/form")
        .form([
            ("label", ""),
            ("creds[secret]", overlong.as_str()),
            ("accounts[][secret]", "S_MAP_MISMATCH"),
            ("direct[]", "S_OBJECT_MISMATCH"),
            ("profile[secret]", "S_DOTTED_PRIMARY"),
            ("acct[secret]", "S_DOTTED_ALIAS"),
            ("profile[pass]", "S_INNER_ALIAS"),
            ("acct[pass]", "S_BOTH_ALIASES"),
            ("acct[pass_confirmation]", "S_ALIAS_CONFIRM"),
        ])
        .await;
    response.assert_status(302);

    let old_input = app.get("/old").with_cookies_from(&response).await.json();
    let serialized_old = old_input.to_string();
    let debug = debug_output.lock().unwrap().clone();

    for secret in [
        overlong.as_str(),
        "S_MAP_MISMATCH",
        "S_OBJECT_MISMATCH",
        "S_DOTTED_PRIMARY",
        "S_DOTTED_ALIAS",
        "S_INNER_ALIAS",
        "S_BOTH_ALIASES",
        "S_ALIAS_CONFIRM",
    ] {
        assert!(
            !serialized_old.contains(secret),
            "old input leaked {secret}: {serialized_old}"
        );
        assert!(!debug.contains(secret), "Debug output leaked {secret}: {debug}");
    }

    let api_app = api_app(|route: &mut Router| {
        route.post("/scrub", |Valid(_): Valid<ScrubbingInput>| async { "ok" });
    });

    api_app
        .post("/api/scrub")
        .json(json!({
            "label": "ok",
            "creds": { "secret": overlong },
            "accounts": { "main": { "secret": "short-secret" } },
            "direct": { "secret": "short-secret" },
            "cycle": { "next": null },
            "profile": { "secret": "Str0ng!Pass123" }
        }))
        .await
        .assert_status(422)
        .assert_invalid(&["creds.secret"]);
}

#[tokio::test]
async fn multiple_of_handles_large_digit_strings_in_linear_time() {
    let not_divisible = format!("1{}", "2".repeat(1_800_000));
    let divisible = format!("3{}", "0".repeat(1_800_000));
    let rules = Rules::new().field("amount", [Rule::multiple_of(3)]);

    let started = std::time::Instant::now();
    let bad: serde_json::Map<String, Value> = serde_json::from_value(json!({ "amount": not_divisible })).unwrap();
    assert!(rules.validate(&bad).await.is_err());

    let good: serde_json::Map<String, Value> = serde_json::from_value(json!({ "amount": divisible })).unwrap();
    rules.validate(&good).await.unwrap();

    assert!(
        started.elapsed() < std::time::Duration::from_secs(2),
        "multiple_of took {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn query_defaults_materialize_struct_default_options_sometimes_and_custom_default_fn() {
    use laravel::http::Query;

    #[laravel::query]
    #[serde(default)]
    struct StructDefaultQuery {
        mode: Option<String>,
        scope: Sometimes<String>,
        #[validate(prohibited_if(mode, "public"), prohibited_if(scope, "internal"))]
        secret: Option<String>,
    }

    impl Default for StructDefaultQuery {
        fn default() -> Self {
            Self {
                mode: Some("public".to_owned()),
                scope: Sometimes::Present("internal".to_owned()),
                secret: None,
            }
        }
    }

    #[laravel::query]
    #[serde(default = "custom_query_default")]
    struct CustomDefaultQuery {
        mode: Option<String>,
        #[validate(prohibited_if(mode, "public"))]
        secret: Option<String>,
    }

    fn custom_query_default() -> CustomDefaultQuery {
        CustomDefaultQuery {
            mode: Some("public".to_owned()),
            secret: None,
        }
    }

    let app = api_app(|route: &mut Router| {
        route.get("/struct-default", |Query(q): Query<StructDefaultQuery>| async move {
            Json(json!({ "mode": q.mode, "scope": q.scope.present(), "secret": q.secret }))
        });
        route.get("/custom-default", |Query(q): Query<CustomDefaultQuery>| async move {
            Json(json!({ "mode": q.mode, "secret": q.secret }))
        });
    });

    assert_eq!(
        app.get("/api/struct-default?secret=leaked").await.json(),
        json!({ "mode": "public", "scope": "internal", "secret": null })
    );
    assert_eq!(
        app.get("/api/struct-default?mode=private&scope=external&secret=ok")
            .await
            .json(),
        json!({ "mode": "private", "scope": "external", "secret": "ok" })
    );
    assert_eq!(
        app.get("/api/custom-default?secret=leaked").await.json(),
        json!({ "mode": "public", "secret": null })
    );
    assert_eq!(
        app.get("/api/custom-default?mode=private&secret=ok").await.json(),
        json!({ "mode": "private", "secret": "ok" })
    );
}

#[tokio::test]
async fn canonical_form_parity_covers_civil_datetime_time_and_zoned_datetime() {
    #[derive(Deserialize, Validate)]
    #[validate(anyone)]
    struct ExtendedCanonical {
        dt_a: laravel::time::civil::DateTime,
        #[validate(different(dt_a))]
        dt_b: laravel::time::civil::DateTime,
        time_a: laravel::time::civil::Time,
        #[validate(different(time_a))]
        time_b: laravel::time::civil::Time,
        zoned_a: laravel::time::ZonedDateTime,
        #[validate(different(zoned_a))]
        zoned_b: laravel::time::ZonedDateTime,
    }

    let app = api_app(|route: &mut Router| {
        route.post("/ext-canonical", |Valid(_): Valid<ExtendedCanonical>| async { "ok" });
    });

    app.post("/api/ext-canonical")
        .json(json!({
            "dt_a": "2025-01-01T12:00:00",
            "dt_b": "2025-01-01 12:00:00.000",
            "time_a": "12:00:00",
            "time_b": "12:00:00.000",
            "zoned_a": "2025-01-01T12:00:00Z[UTC]",
            "zoned_b": "2025-01-01T07:00:00-05:00[America/New_York]"
        }))
        .await
        .assert_status(422)
        .assert_invalid(&["dt_b", "time_b", "zoned_b"]);

    app.post("/api/ext-canonical")
        .json(json!({
            "dt_a": "2025-01-01T12:00:00",
            "dt_b": "2025-01-01T13:00:00",
            "time_a": "12:00:00",
            "time_b": "13:00:00",
            "zoned_a": "2025-01-01T12:00:00Z[UTC]",
            "zoned_b": "2025-01-01T08:00:00-05:00[America/New_York]"
        }))
        .await
        .assert_ok();
}

#[tokio::test]
async fn conditional_presence_rules_compare_array_and_object_expectations_canonically() {
    use std::collections::HashSet;

    #[derive(Deserialize, Validate)]
    struct Filter {
        #[serde(alias = "c")]
        code: u32,
    }

    #[derive(Deserialize, Validate)]
    #[validate(anyone)]
    struct CompositeConditions {
        ids: Vec<u32>,
        #[validate(required_if(ids, json!([1, 2])))]
        reason: Option<String>,
        tags: HashSet<String>,
        #[validate(prohibited_if(tags, json!(["a", "b"])))]
        blocked: Option<String>,
        filter: Filter,
        #[validate(required_if(filter, json!({"code": 7})))]
        note: Option<String>,
    }

    let app = api_app(|route: &mut Router| {
        route.post("/cond", |Valid(_): Valid<CompositeConditions>| async { "ok" });
    });

    app.post("/api/cond")
        .json(json!({
            "ids": ["1", "2"],
            "tags": ["b", "a", "a"],
            "blocked": "nope",
            "filter": { "c": "7" }
        }))
        .await
        .assert_status(422)
        .assert_invalid(&["reason", "blocked", "note"]);

    app.post("/api/cond")
        .json(json!({
            "ids": ["1", "2"],
            "reason": "matched",
            "tags": ["a", "c"],
            "blocked": "allowed",
            "filter": { "c": "7" },
            "note": "present"
        }))
        .await
        .assert_ok();
}

#[tokio::test]
async fn text_rules_on_typed_numeric_fields_validate_canonical_decoded_text() {
    #[derive(Deserialize, Validate)]
    #[validate(anyone)]
    struct NumericText {
        #[validate(doesnt_start_with("9"))]
        account_id: u64,
        #[validate(not_regex(r"\A9"))]
        code: u64,
        #[validate(min_digits(4))]
        pin_num: u32,
        #[validate(digits(4))]
        pin_str: String,
        #[validate(doesnt_end_with("0"))]
        ratio: f64,
    }

    let app = api_app(|route: &mut Router| {
        route.post("/num-text", |Valid(_): Valid<NumericText>| async { "ok" });
    });

    app.post("/api/num-text")
        .json(json!({
            "account_id": "+91234",
            "code": "091234",
            "pin_num": "0001",
            "pin_str": "0001",
            "ratio": "10."
        }))
        .await
        .assert_status(422)
        .assert_invalid(&["account_id", "code", "pin_num", "ratio"])
        .assert_valid(&["pin_str"]);

    app.post("/api/num-text")
        .json(json!({
            "account_id": "12345",
            "code": "12345",
            "pin_num": "1234",
            "pin_str": "0001",
            "ratio": "10.5"
        }))
        .await
        .assert_ok();
}

#[tokio::test]
async fn runtime_dotted_rules_inherit_nested_comparison_and_collection_schemas() {
    use std::collections::HashSet;

    #[derive(Deserialize, Validate)]
    struct UserCreds {
        #[serde(alias = "u")]
        username: String,
        id: u32,
    }

    #[derive(Deserialize, Validate)]
    struct RuntimeDotted {
        items: Vec<UserCreds>,
        groups: Vec<HashSet<u32>>,
    }

    impl ValidatesRequest for RuntimeDotted {
        async fn authorize(_: &Request) -> laravel::Result<bool> {
            Ok(true)
        }

        async fn rules(&self, _: &Request, rules: Rules) -> laravel::Result<Rules> {
            Ok(rules
                .field("items.0", [Rule::different("items.1")])
                .field("groups.0", [Rule::min_items(2)]))
        }
    }

    let app = api_app(|route: &mut Router| {
        route.post("/runtime-dotted", |Valid(_): Valid<RuntimeDotted>| async { "ok" });
    });

    app.post("/api/runtime-dotted")
        .json(json!({
            "items": [
                { "username": "alice", "id": 1 },
                { "u": "alice", "id": "1" }
            ],
            "groups": [[1, "1"]]
        }))
        .await
        .assert_status(422)
        .assert_invalid(&["items.0", "groups.0"]);

    app.post("/api/runtime-dotted")
        .json(json!({
            "items": [
                { "username": "alice", "id": 1 },
                { "u": "bob", "id": "2" }
            ],
            "groups": [[1, 2]]
        }))
        .await
        .assert_ok();
}

#[tokio::test]
async fn wrapped_and_keyed_ulids_reject_values_exceeding_128_bits() {
    use std::collections::HashMap;

    #[derive(Deserialize, Validate)]
    #[validate(anyone)]
    struct UlidContainers {
        ids: Vec<laravel::str::Ulid>,
        wrapped: Option<Box<laravel::str::Ulid>>,
        by_id: HashMap<laravel::str::Ulid, String>,
    }

    let app = api_app(|route: &mut Router| {
        route.post("/ulids", |Valid(_): Valid<UlidContainers>| async { "ok" });
        route.post("/ulids-parse", |request: Request| async move {
            let _ids: Vec<laravel::str::Ulid> = request.json()?;
            Ok::<_, laravel::Error>("ok")
        });
    });

    let overflow = "80000000000000000000000000";
    let valid = "01ARZ3NDEKTSV4RRFFQ69G5FAV";

    app.post("/api/ulids")
        .json(json!({
            "ids": [overflow],
            "wrapped": overflow,
            "by_id": { overflow: "a" }
        }))
        .await
        .assert_status(422)
        .assert_invalid(&["ids.0", "wrapped", &format!("by_id.{overflow}")]);

    app.post("/api/ulids-parse")
        .json(json!([overflow]))
        .await
        .assert_status(422);

    app.post("/api/ulids")
        .json(json!({
            "ids": [valid],
            "wrapped": valid,
            "by_id": { valid: "a" }
        }))
        .await
        .assert_ok();

    app.post("/api/ulids-parse").json(json!([valid])).await.assert_ok();
}

#[tokio::test]
async fn confirmed_containers_and_nested_structs_with_passwords_scrub_confirmations() {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    use laravel::hash::Password;

    #[derive(Deserialize, Validate)]
    struct Creds {
        username: String,
        secret: Password,
    }

    #[derive(Deserialize, Validate)]
    #[validate(anyone)]
    struct ConfirmedContainers {
        #[validate(required)]
        label: String,
        #[validate(confirmed)]
        creds: Creds,
        #[validate(confirmed)]
        bad_shape: Creds,
        #[validate(confirmed)]
        list: Vec<Password>,
        #[validate(confirmed)]
        map: HashMap<String, Password>,
    }

    let debug_output = Arc::new(Mutex::new(String::new()));
    let captured = debug_output.clone();

    let app = session_app(|routing: &mut Routing| {
        routing.web(move |route: &mut Router| {
            route.post("/confirm", move |request: Request| {
                let captured = captured.clone();
                async move {
                    let result = request.validate::<ConfirmedContainers>().await;
                    *captured.lock().unwrap() = format!("{request:?}");
                    result?;
                    Ok::<_, laravel::Error>("ok")
                }
            });
            route.get("/old", |request: Request| async move {
                let session = request.session()?;
                Ok::<_, laravel::Error>(Json(session.get::<Value>("_old_input").unwrap_or(Value::Null)))
            });
        });
    });

    let response = app
        .post("/confirm")
        .header("referer", "/form")
        .form([
            ("label", ""),
            ("creds[username]", "alice"),
            ("creds[secret]", "S_CREDS_MAIN"),
            ("creds_confirmation[username]", "alice"),
            ("creds_confirmation[secret]", "S_CREDS_CONFIRM"),
            ("bad_shape[username]", "bob"),
            ("bad_shape[secret]", "S_BAD_MAIN"),
            ("bad_shape_confirmation", "S_BAD_SHAPE_CONFIRM"),
            ("list[0]", "S_LIST_MAIN"),
            ("list_confirmation[0]", "S_LIST_CONFIRM"),
            ("map[primary]", "S_MAP_MAIN"),
            ("map_confirmation[primary]", "S_MAP_CONFIRM"),
        ])
        .await;
    response.assert_status(302);

    let old_input = app.get("/old").with_cookies_from(&response).await.json();
    let serialized_old = old_input.to_string();
    let debug = debug_output.lock().unwrap().clone();

    for secret in [
        "S_CREDS_MAIN",
        "S_CREDS_CONFIRM",
        "S_BAD_MAIN",
        "S_BAD_SHAPE_CONFIRM",
        "S_LIST_MAIN",
        "S_LIST_CONFIRM",
        "S_MAP_MAIN",
        "S_MAP_CONFIRM",
    ] {
        assert!(
            !serialized_old.contains(secret),
            "old input leaked {secret}: {serialized_old}"
        );
        assert!(!debug.contains(secret), "Debug output leaked {secret}: {debug}");
    }
    assert_eq!(old_input["creds"]["username"], "alice");
    assert_eq!(old_input["creds_confirmation"]["username"], "alice");
}

#[tokio::test]
async fn request_validate_hides_declared_passwords_before_authorize_and_rules_fail() {
    use std::sync::{Arc, Mutex};

    use laravel::hash::Password;

    #[derive(Deserialize, Validate)]
    struct DeniedForm {
        secret_phrase: Password,
    }

    impl ValidatesRequest for DeniedForm {
        async fn authorize(request: &Request) -> laravel::Result<bool> {
            let inside_debug = format!("{request:?}");
            assert!(
                !inside_debug.contains("S_DENIED_SECRET"),
                "Debug inside authorize leaked secret: {inside_debug}"
            );
            assert!(
                !inside_debug.contains("S_DENIED_CONFIRM"),
                "Debug inside authorize leaked confirmation: {inside_debug}"
            );
            Ok(false)
        }
    }

    #[derive(Deserialize, Validate)]
    struct BrokenRulesForm {
        passcode: Password,
    }

    impl ValidatesRequest for BrokenRulesForm {
        async fn authorize(_: &Request) -> laravel::Result<bool> {
            Ok(true)
        }

        async fn rules(&self, _: &Request, _: Rules) -> laravel::Result<Rules> {
            Err(laravel::Error::msg("rules lookup failed"))
        }
    }

    let captured_403 = Arc::new(Mutex::new(String::new()));
    let captured_500 = Arc::new(Mutex::new(String::new()));
    let c403 = captured_403.clone();
    let c500 = captured_500.clone();

    let app = api_app(move |route: &mut Router| {
        route.post("/denied", move |request: Request| {
            let c403 = c403.clone();
            async move {
                let result = request.validate::<DeniedForm>().await;
                *c403.lock().unwrap() = format!("{request:?}");
                result?;
                Ok::<_, laravel::Error>("ok")
            }
        });
        route.post("/broken", move |request: Request| {
            let c500 = c500.clone();
            async move {
                let result = request.validate::<BrokenRulesForm>().await;
                *c500.lock().unwrap() = format!("{request:?}");
                result?;
                Ok::<_, laravel::Error>("ok")
            }
        });
    });

    app.post("/api/denied")
        .json(json!({
            "secret_phrase": "S_DENIED_SECRET",
            "secret_phrase_confirmation": "S_DENIED_CONFIRM"
        }))
        .await
        .assert_status(403);

    let debug_403 = captured_403.lock().unwrap().clone();
    assert!(!debug_403.contains("S_DENIED_SECRET"), "403 Debug leaked: {debug_403}");
    assert!(
        !debug_403.contains("S_DENIED_CONFIRM"),
        "403 Debug leaked confirmation: {debug_403}"
    );

    app.post("/api/broken")
        .json(json!({ "passcode": "S_BROKEN_SECRET" }))
        .await
        .assert_status(500);

    let debug_500 = captured_500.lock().unwrap().clone();
    assert!(!debug_500.contains("S_BROKEN_SECRET"), "500 Debug leaked: {debug_500}");
}

#[tokio::test]
async fn peel_wrappers_preserves_set_deduplication_and_map_key_kind_under_and() {
    use std::collections::{HashMap, HashSet};

    #[derive(Deserialize, Validate)]
    struct WrappedCollections {
        #[validate(each(min_items(2)))]
        sets: Vec<HashSet<u32>>,
        #[validate(each(min_items(2)))]
        set_map: HashMap<String, HashSet<u32>>,
        #[validate(each(min_items(2)))]
        uuid_maps: Vec<HashMap<uuid::Uuid, String>>,
        #[validate(each(required))]
        dotted_sets: Vec<HashSet<u32>>,
    }

    impl ValidatesRequest for WrappedCollections {
        async fn authorize(_: &Request) -> laravel::Result<bool> {
            Ok(true)
        }

        async fn rules(&self, _: &Request, rules: Rules) -> laravel::Result<Rules> {
            Ok(rules.field("dotted_sets.0", [Rule::min_items(2)]))
        }
    }

    let app = api_app(|route: &mut Router| {
        route.post("/wrapped-colls", |Valid(_): Valid<WrappedCollections>| async { "ok" });
    });

    app.post("/api/wrapped-colls")
        .json(json!({
            "sets": [[1, "1"]],
            "set_map": { "a": [2, "2"] },
            "uuid_maps": [{
                "550e8400-e29b-41d4-a716-446655440000": "a",
                "550E8400-E29B-41D4-A716-446655440000": "b"
            }],
            "dotted_sets": [[3, "3"]]
        }))
        .await
        .assert_status(422)
        .assert_invalid(&["sets.0", "set_map.a", "uuid_maps.0", "dotted_sets.0"]);

    app.post("/api/wrapped-colls")
        .json(json!({
            "sets": [[1, "2"]],
            "set_map": { "a": [2, "3"] },
            "uuid_maps": [{
                "550e8400-e29b-41d4-a716-446655440000": "a",
                "660e8400-e29b-41d4-a716-446655440000": "b"
            }],
            "dotted_sets": [[3, "4"]]
        }))
        .await
        .assert_ok();
}

#[tokio::test]
async fn generic_structs_preserve_nested_map_key_kinds_and_set_schemas() {
    use std::collections::HashMap;

    #[derive(Deserialize, Validate)]
    struct Member {
        #[validate(required)]
        name: String,
    }

    #[derive(Deserialize, Validate)]
    #[validate(anyone)]
    struct Matrix<T> {
        grid: Vec<HashMap<uuid::Uuid, T>>,
        #[validate(each(min_items(2)))]
        checked: Vec<HashMap<uuid::Uuid, T>>,
    }

    let app = api_app(|route: &mut Router| {
        route.post("/matrix", |Valid(_): Valid<Matrix<Member>>| async { "ok" });
    });

    app.post("/api/matrix")
        .json(json!({
            "grid": [{
                "550e8400-e29b-41d4-a716-446655440000": { "name": "Alice" },
                "550E8400-E29B-41D4-A716-446655440000": { "name": "Bob" }
            }],
            "checked": [{
                "550e8400-e29b-41d4-a716-446655440000": { "name": "Alice" },
                "550E8400-E29B-41D4-A716-446655440000": { "name": "Bob" }
            }]
        }))
        .await
        .assert_status(422)
        .assert_invalid(&["grid.0", "checked.0"]);

    app.post("/api/matrix")
        .json(json!({
            "grid": [{
                "550e8400-e29b-41d4-a716-446655440000": { "name": "Alice" }
            }],
            "checked": [{
                "550e8400-e29b-41d4-a716-446655440000": { "name": "Alice" },
                "660e8400-e29b-41d4-a716-446655440000": { "name": "Bob" }
            }]
        }))
        .await
        .assert_ok();
}

#[tokio::test]
async fn query_nested_defaulted_struct_merges_missing_fields_for_cross_field_rules() {
    fn default_mode() -> String {
        "public".to_owned()
    }

    #[derive(Deserialize, serde::Serialize, Validate)]
    struct Filter {
        #[serde(default = "default_mode", alias = "m")]
        mode: String,
        #[serde(default)]
        unused: Option<String>,
    }

    impl Default for Filter {
        fn default() -> Self {
            Self {
                mode: default_mode(),
                unused: None,
            }
        }
    }

    #[laravel::query]
    struct Search {
        #[default]
        #[serde(alias = "f")]
        filter: Filter,
        #[validate(prohibited_if(filter.mode, "public"))]
        secret: String,
    }

    let app = api_app(|route: &mut Router| {
        route.get("/search", |request: Request| async move {
            let search: Search = request.query().await?;
            Ok::<_, laravel::Error>(format!("{}:{}", search.filter.mode, search.secret))
        });
    });

    app.get("/api/search?filter[unused]=1&secret=top")
        .await
        .assert_status(400);

    app.get("/api/search?f[unused]=1&secret=top").await.assert_status(400);

    app.get("/api/search?filter[mode]=private&secret=top")
        .await
        .assert_ok()
        .assert_see("private:top");

    app.get("/api/search?f[m]=private&secret=top")
        .await
        .assert_ok()
        .assert_see("private:top");
}

#[tokio::test]
async fn canonical_form_parity_holds_for_signed_and_exact_durations() {
    use std::collections::{HashMap, HashSet};

    use laravel::time::{ExactDuration, SignedDuration};

    #[derive(Deserialize, Validate)]
    #[validate(anyone)]
    struct CanonicalExtra {
        #[validate(min_items(2))]
        signed_set: HashSet<SignedDuration>,
        signed_map: HashMap<SignedDuration, String>,
        signed_a: SignedDuration,
        #[validate(different(signed_a), not_one_of(["PT1M"]))]
        signed_b: SignedDuration,
        #[validate(distinct)]
        exact_list: Vec<ExactDuration>,
        exact_a: ExactDuration,
        #[validate(different(exact_a))]
        exact_b: ExactDuration,
    }

    let app = api_app(|route: &mut Router| {
        route.post("/canonical-extra", |Valid(_): Valid<CanonicalExtra>| async { "ok" });
    });

    app.post("/api/canonical-extra")
        .json(json!({
            "signed_set": ["PT60S", "PT1M"],
            "signed_map": { "PT60S": "1", "PT1M": "2" },
            "signed_a": "PT60S",
            "signed_b": "PT1M",
            "exact_list": [
                { "secs": 2, "nanos": 0 },
                { "secs": "1", "nanos": "1000000000" }
            ],
            "exact_a": { "secs": 5, "nanos": 0 },
            "exact_b": { "secs": "5", "nanos": "0" }
        }))
        .await
        .assert_status(422)
        .assert_invalid(&["signed_set", "signed_map", "signed_b", "exact_list", "exact_b"]);

    app.post("/api/canonical-extra")
        .json(json!({
            "signed_set": ["PT60S", "PT61S"],
            "signed_map": { "PT60S": "1", "PT2M": "2" },
            "signed_a": "PT60S",
            "signed_b": "PT2M",
            "exact_list": [
                { "secs": 1, "nanos": 0 },
                { "secs": 2, "nanos": 0 }
            ],
            "exact_a": { "secs": 5, "nanos": 0 },
            "exact_b": { "secs": 6, "nanos": 0 }
        }))
        .await
        .assert_ok();
}

#[tokio::test]
async fn decimal_rejects_underscore_spellings_across_rules_sets_maps_and_conditionals() {
    use std::collections::{HashMap, HashSet};

    use laravel::numeric::Decimal;

    #[derive(Deserialize, laravel::Newtype)]
    struct Price(Decimal);

    #[derive(Deserialize, Validate)]
    #[validate(anyone)]
    struct DecimalPayload {
        #[validate(not_one_of(["1000"]))]
        amount: Decimal,
        #[validate(min_items(2), distinct)]
        set: HashSet<Decimal>,
        map: HashMap<Decimal, String>,
        trigger: Decimal,
        #[validate(prohibited_if(trigger, "1000"))]
        secret: Option<String>,
        opt: Option<Decimal>,
        boxed: Box<Decimal>,
        list: Vec<Decimal>,
        price: Price,
    }

    let app = api_app(|route: &mut Router| {
        route.post("/decimal", |Valid(_): Valid<DecimalPayload>| async { "ok" });
    });

    app.post("/api/decimal")
        .json(json!({
            "amount": "1_000",
            "set": ["1_000", "1000"],
            "map": { "1_000": "a", "1000": "b" },
            "trigger": "1_000",
            "secret": "top",
            "opt": "2_500.50",
            "boxed": "3_000",
            "list": ["4_000"],
            "price": "5_000"
        }))
        .await
        .assert_status(422)
        .assert_invalid(&[
            "amount",
            "set.0",
            "map.1_000",
            "trigger",
            "opt",
            "boxed",
            "list.0",
            "price",
        ]);

    app.post("/api/decimal")
        .json(json!({
            "amount": "1000.00",
            "set": ["1000", "1000.0"],
            "map": { "1000": "a", "1000.0": "b" },
            "trigger": "1000.0",
            "secret": "top",
            "opt": null,
            "boxed": "3000",
            "list": ["4000.25"],
            "price": "5000"
        }))
        .await
        .assert_status(422)
        .assert_invalid(&["amount", "set", "map", "secret"]);

    app.post("/api/decimal")
        .json(json!({
            "amount": "999.99",
            "set": ["1000", "2000"],
            "map": { "1000": "a", "2000": "b" },
            "trigger": "500",
            "secret": "top",
            "opt": "2500.50",
            "boxed": "3000",
            "list": ["4000.25"],
            "price": "5000"
        }))
        .await
        .assert_ok();
}

#[tokio::test]
async fn query_partial_map_and_nested_struct_defaults_match_serde_decoding() {
    use std::collections::HashMap;

    #[derive(Deserialize, Serialize, Validate)]
    struct Bounds {
        min: u32,
        #[serde(default)]
        max: u32,
    }

    #[derive(Deserialize, Serialize, Validate)]
    #[serde(default)]
    struct StructDefaultFilter {
        mode: String,
    }

    impl Default for StructDefaultFilter {
        fn default() -> Self {
            Self {
                mode: "public".to_owned(),
            }
        }
    }

    #[laravel::query]
    struct SearchBounds {
        #[default = Bounds { min: 1, max: 50 }]
        bounds: Bounds,
        #[validate(prohibited_if(bounds.max, 0))]
        flag: String,
    }

    #[laravel::query]
    struct SearchMap {
        #[default = HashMap::from([("role".to_owned(), "admin".to_owned()), ("env".to_owned(), "prod".to_owned())])]
        #[validate(min_items(2), required_keys("role"))]
        tags: HashMap<String, String>,
    }

    #[laravel::query]
    struct SearchStructDefault {
        filter: StructDefaultFilter,
        #[validate(prohibited_if(filter.mode, "public"))]
        secret: String,
    }

    let app = api_app(|route: &mut Router| {
        route.get("/bounds", |request: Request| async move {
            let search: SearchBounds = request.query().await?;
            Ok::<_, laravel::Error>(format!("{}:{}:{}", search.bounds.min, search.bounds.max, search.flag))
        });
        route.get("/map", |request: Request| async move {
            let search: SearchMap = request.query().await?;
            Ok::<_, laravel::Error>(format!(
                "len={}:has_role={}:role={:?}",
                search.tags.len(),
                search.tags.contains_key("role"),
                search.tags.get("role")
            ))
        });
        route.get("/struct-default", |request: Request| async move {
            let search: SearchStructDefault = request.query().await?;
            Ok::<_, laravel::Error>(format!("{}:{}", search.filter.mode, search.secret))
        });
    });

    // Partial `bounds[min]=5` uses `Bounds`'s own default `max = 0`, not `SearchBounds`'s `50`...
    app.get("/api/bounds?bounds[min]=5&flag=yes").await.assert_status(400);

    app.get("/api/bounds?flag=yes").await.assert_ok().assert_see("1:50:yes");

    app.get("/api/bounds?bounds[min]=5&bounds[max]=10&flag=yes")
        .await
        .assert_ok()
        .assert_see("5:10:yes");

    // Partial maps don't inherit default entries from the parent struct, so failing `tags` strips to the default...
    app.get("/api/map?tags[only]=1")
        .await
        .assert_ok()
        .assert_see("len=2:has_role=true:role=Some(\"admin\")");

    app.get("/api/map?tags[a]=1&tags[b]=2")
        .await
        .assert_ok()
        .assert_see("len=2:has_role=true:role=Some(\"admin\")");

    app.get("/api/map?tags[role]=guest&tags[b]=2")
        .await
        .assert_ok()
        .assert_see("len=2:has_role=true:role=Some(\"guest\")");

    app.get("/api/struct-default?filter[unused]=1&secret=top")
        .await
        .assert_status(400);
    app.get("/api/struct-default?filter[mode]=private&secret=top")
        .await
        .assert_ok()
        .assert_see("private:top");
}

#[tokio::test]
async fn query_with_serde_default_and_deny_unknown_fields_rejects_unknown_params() {
    #[laravel::query]
    #[serde(default, deny_unknown_fields)]
    struct StrictSearch {
        #[serde(alias = "p")]
        page: u32,
        q: String,
    }

    impl Default for StrictSearch {
        fn default() -> Self {
            Self {
                page: 1,
                q: String::new(),
            }
        }
    }

    let app = api_app(|route: &mut Router| {
        route.get("/strict", |request: Request| async move {
            let search: StrictSearch = request.query().await?;
            Ok::<_, laravel::Error>(format!("{}:{}", search.page, search.q))
        });
    });

    app.get("/api/strict?extra=1")
        .await
        .assert_status(400)
        .assert_invalid(&["extra"]);

    app.get("/api/strict?page=abc&q=rust")
        .await
        .assert_ok()
        .assert_see("1:rust");
    app.get("/api/strict?p=abc&q=go").await.assert_ok().assert_see("1:go");
}

#[tokio::test]
async fn runtime_each_value_on_map_without_derive_each_preserves_map_schema() {
    use std::collections::HashMap;

    #[derive(Deserialize, Validate)]
    struct LineItem {
        #[validate(required, min_length(3))]
        sku: String,
    }

    type AliasedMap = HashMap<u32, LineItem>;

    #[derive(Deserialize, Validate)]
    struct RuntimeMapRules {
        items: HashMap<u32, LineItem>,
        labels: HashMap<String, String>,
        aliased: AliasedMap,
    }

    impl laravel::validation::ValidatesRequest for RuntimeMapRules {
        async fn authorize(_: &Request) -> laravel::Result<bool> {
            Ok(true)
        }

        async fn rules(&self, _: &Request, rules: Rules) -> laravel::Result<Rules> {
            Ok(rules
                .each_value("items", [Rule::required()])
                .each_value("labels", [Rule::required(), Rule::max_length(5)])
                .each_value("aliased", [Rule::required()]))
        }
    }

    let app = api_app(|route: &mut Router| {
        route.post("/runtime-maps", |Valid(_): Valid<RuntimeMapRules>| async { "ok" });
    });

    app.post("/api/runtime-maps")
        .json(json!({
            "items": { "1": { "sku": "ab" } },
            "labels": { "home": "too-long-label" },
            "aliased": { "1": { "sku": "abc" } }
        }))
        .await
        .assert_status(422)
        .assert_invalid(&["items.1.sku", "labels.home"]);
    app.post("/api/runtime-maps")
        .json(json!({
            "items": { "1": { "sku": "ab" } },
            "labels": { "home": "ok" },
            "aliased": { "1": { "sku": "abc" }, "01": { "sku": "def" } }
        }))
        .await
        .assert_status(422)
        .assert_invalid(&["items.1.sku", "aliased.01"]);

    app.post("/api/runtime-maps")
        .json(json!({
            "items": { "1": { "sku": "abc" }, "01": { "sku": "def" } },
            "labels": { "home": "ok" },
            "aliased": { "1": { "sku": "abc" } }
        }))
        .await
        .assert_status(422)
        .assert_invalid(&["items.01"]);

    app.post("/api/runtime-maps")
        .json(json!({
            "items": { "1": { "sku": "abc" } },
            "labels": { "home": "ok" },
            "aliased": { "2": { "sku": "xyz" } }
        }))
        .await
        .assert_ok();
}

#[tokio::test]
async fn request_json_scrubs_nested_password_confirmations_from_debug_and_form_input() {
    use std::sync::{Arc, Mutex};

    use laravel::hash::Password;

    #[derive(Deserialize, Validate)]
    struct Creds {
        secret: Password,
    }

    #[derive(Deserialize, Validate)]
    struct Payload {
        email: String,
        creds: Creds,
    }

    let debug_output = Arc::new(Mutex::new(String::new()));
    let captured = debug_output.clone();

    let app = session_app(|routing: &mut Routing| {
        routing.web(move |route: &mut Router| {
            route.post("/json-pw", move |request: Request| {
                let captured = captured.clone();
                async move {
                    let result = request.json::<Payload>();
                    *captured.lock().unwrap() = format!("{request:?}");
                    let _ = result?;
                    laravel::validation::invalid!("email" => "Taken.");
                    #[expect(unreachable_code, reason = "`invalid!` returns early")]
                    Ok::<_, laravel::Error>("ok")
                }
            });
            route.get("/old", |request: Request| async move {
                let session = request.session()?;
                Ok::<_, laravel::Error>(Json(session.get::<Value>("_old_input").unwrap_or(Value::Null)))
            });
        });
    });

    let response = app
        .post("/json-pw")
        .header("referer", "/form")
        .header("accept", "text/html")
        .header("content-type", "application/json")
        .body(
            json!({
                "email": "user@example.com",
                "creds": { "secret": "json-primary-secret" },
                "creds_confirmation": { "secret": "json-nested-confirm-secret" }
            })
            .to_string(),
        )
        .await;
    response.assert_status(302);

    let debug = debug_output.lock().unwrap().clone();
    assert!(
        !debug.contains("json-primary-secret"),
        "debug leaked primary password: {debug}"
    );
    assert!(
        !debug.contains("json-nested-confirm-secret"),
        "debug leaked nested confirmation password: {debug}"
    );

    let old: Value = app.get("/old").with_cookies_from(&response).await.assert_ok().json();
    let old_text = old.to_string();
    assert!(
        old_text.contains("user@example.com"),
        "old input kept email: {old_text}"
    );
    assert!(
        !old_text.contains("json-primary-secret"),
        "old input leaked primary password: {old_text}"
    );
    assert!(
        !old_text.contains("json-nested-confirm-secret"),
        "old input leaked nested confirmation password: {old_text}"
    );
}

#[tokio::test]
async fn generic_maps_and_sets_preserve_canonical_value_kind_without_extra_bounds() {
    use std::collections::{BTreeMap, HashMap, HashSet};

    #[derive(Deserialize, Validate, PartialEq, Eq, Hash)]
    struct Item {
        #[validate(required)]
        name: String,
    }

    #[derive(Deserialize, PartialEq, Eq, Hash, laravel::Newtype)]
    struct CustomKey(String);

    #[derive(Deserialize, Validate)]
    #[validate(anyone)]
    struct GenericMap<K, V>
    where
        K: Eq + std::hash::Hash,
    {
        #[validate(min_items(2))]
        items: HashMap<K, V>,
    }

    #[derive(Deserialize, Validate)]
    #[validate(anyone)]
    struct GenericOrderedMap<K, V>
    where
        K: Ord,
    {
        #[validate(min_items(2))]
        items: BTreeMap<K, V>,
    }

    #[derive(Deserialize, Validate)]
    #[validate(anyone)]
    struct GenericScalarMap<K>
    where
        K: Eq + std::hash::Hash,
    {
        #[validate(min_items(2), each(required))]
        items: HashMap<K, String>,
    }

    #[derive(Deserialize, Validate, PartialEq, Eq, Hash)]
    struct UuidEntry {
        id: uuid::Uuid,
    }

    #[derive(Deserialize, Validate)]
    #[validate(anyone)]
    struct GenericSet<T>
    where
        T: Eq + std::hash::Hash,
    {
        #[validate(min_items(2))]
        items: HashSet<T>,
    }

    let app = api_app(|route: &mut Router| {
        route.post("/hash-uuid", |Valid(_): Valid<GenericMap<uuid::Uuid, Item>>| async {
            "ok"
        });
        route.post("/hash-custom", |Valid(_): Valid<GenericMap<CustomKey, Item>>| async {
            "ok"
        });
        route.post(
            "/btree-uuid",
            |Valid(_): Valid<GenericOrderedMap<uuid::Uuid, Item>>| async { "ok" },
        );
        route.post("/scalar-uuid", |Valid(_): Valid<GenericScalarMap<uuid::Uuid>>| async {
            "ok"
        });
        route.post("/set-entry", |Valid(_): Valid<GenericSet<UuidEntry>>| async { "ok" });
    });

    let u1_lower = "550e8400-e29b-41d4-a716-446655440000";
    let u1_upper = "550E8400-E29B-41D4-A716-446655440000";
    let u2 = "660e8400-e29b-41d4-a716-446655440000";

    for path in ["/api/hash-uuid", "/api/btree-uuid"] {
        app.post(path)
            .json(json!({ "items": { u1_lower: { "name": "a" }, u1_upper: { "name": "b" } } }))
            .await
            .assert_status(422)
            .assert_invalid(&["items"]);
        app.post(path)
            .json(json!({ "items": { u1_lower: { "name": "a" }, u2: { "name": "b" } } }))
            .await
            .assert_ok();
    }

    app.post("/api/scalar-uuid")
        .json(json!({ "items": { u1_lower: "a", u1_upper: "b" } }))
        .await
        .assert_status(422)
        .assert_invalid(&["items"]);
    app.post("/api/scalar-uuid")
        .json(json!({ "items": { u1_lower: "a", u2: "b" } }))
        .await
        .assert_ok();

    app.post("/api/hash-custom")
        .json(json!({ "items": { "alpha": { "name": "a" }, "beta": { "name": "b" } } }))
        .await
        .assert_ok();

    app.post("/api/set-entry")
        .json(json!({ "items": [{ "id": u1_lower }, { "id": u1_upper }] }))
        .await
        .assert_status(422)
        .assert_invalid(&["items"]);
    app.post("/api/set-entry")
        .json(json!({ "items": [{ "id": u1_lower }, { "id": u2 }] }))
        .await
        .assert_ok();
}

#[tokio::test]
async fn canonical_object_equality_respects_serde_defaults_and_sometimes_option() {
    use std::collections::HashSet;

    use laravel::validation::Sometimes;

    fn default_role() -> String {
        "member".to_owned()
    }

    #[derive(Deserialize, Default, PartialEq, Eq, Hash, serde::Serialize, laravel::Enum)]
    #[serde(rename_all = "snake_case")]
    enum Tier {
        #[default]
        Guest,
        Admin,
    }

    #[derive(Deserialize, Validate, PartialEq, Eq, Hash)]
    struct DefaultedItem {
        id: u32,
        #[serde(default)]
        count: u32,
        #[serde(default = "default_role")]
        role: String,
        #[serde(default)]
        tier: Tier,
    }

    #[derive(Deserialize, Validate, PartialEq, Eq, Hash)]
    #[serde(default)]
    struct StructDefaultedItem {
        id: u32,
        count: u32,
    }

    impl Default for StructDefaultedItem {
        fn default() -> Self {
            Self { id: 0, count: 7 }
        }
    }

    #[derive(Deserialize, Validate, PartialEq, Eq)]
    struct PatchItem {
        #[serde(default)]
        note: Sometimes<Option<String>>,
        opt: Option<String>,
    }

    #[derive(Deserialize, Validate)]
    #[validate(anyone)]
    struct DefaultEqualityPayload {
        #[validate(min_items(2))]
        set: HashSet<DefaultedItem>,
        #[validate(distinct)]
        list: Vec<DefaultedItem>,
        first: DefaultedItem,
        #[validate(different(first))]
        second: DefaultedItem,
        #[validate(min_items(2))]
        struct_default_set: HashSet<StructDefaultedItem>,
    }

    #[derive(Deserialize, Validate)]
    #[validate(anyone)]
    struct SometimesEqualityPayload {
        #[validate(distinct)]
        patches: Vec<PatchItem>,
        a: PatchItem,
        #[validate(different(a))]
        b: PatchItem,
        #[validate(same(a))]
        c: PatchItem,
    }

    let app = api_app(|route: &mut Router| {
        route.post("/defaults", |Valid(_): Valid<DefaultEqualityPayload>| async { "ok" });
        route.post("/sometimes", |Valid(_): Valid<SometimesEqualityPayload>| async { "ok" });
    });

    app.post("/api/defaults")
        .json(json!({
            "set": [{ "id": 1 }, { "id": 1, "count": 0, "role": "member", "tier": "guest" }],
            "list": [{ "id": 1 }, { "id": "1", "count": "0", "role": "member", "tier": "guest" }],
            "first": { "id": 2 },
            "second": { "id": 2, "count": 0, "role": "member", "tier": "guest" },
            "struct_default_set": [{ "id": 3 }, { "id": 3, "count": 7 }]
        }))
        .await
        .assert_status(422)
        .assert_invalid(&["set", "list", "second", "struct_default_set"]);

    app.post("/api/defaults")
        .json(json!({
            "set": [{ "id": 1 }, { "id": 1, "count": 1, "role": "member", "tier": "admin" }],
            "list": [{ "id": 1 }, { "id": 1, "count": 0, "role": "admin", "tier": "guest" }],
            "first": { "id": 2 },
            "second": { "id": 2, "count": 1, "role": "member", "tier": "admin" },
            "struct_default_set": [{ "id": 3 }, { "id": 3, "count": 8 }]
        }))
        .await
        .assert_ok();

    app.post("/api/sometimes")
        .json(json!({
            "patches": [{}, { "note": null }],
            "a": {},
            "b": { "note": null },
            "c": { "opt": null }
        }))
        .await
        .assert_ok();

    app.post("/api/sometimes")
        .json(json!({
            "patches": [{ "note": null }, { "note": null, "opt": null }],
            "a": {},
            "b": { "opt": null },
            "c": { "note": null }
        }))
        .await
        .assert_status(422)
        .assert_invalid(&["patches", "b", "c"]);
}

#[tokio::test]
async fn decimal_extreme_exponents_and_malformed_spellings_return_422_without_aborting() {
    use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

    use laravel::numeric::Decimal;

    #[derive(Deserialize, laravel::Newtype)]
    struct Money(Decimal);

    #[derive(Deserialize, Validate)]
    #[validate(anyone)]
    struct HardenedDecimalPayload {
        #[validate(not_one_of(["1000"]))]
        amount: Decimal,
        #[validate(min_items(1))]
        hash_set: HashSet<Decimal>,
        hash_map: HashMap<Decimal, String>,
        #[validate(min_items(1))]
        btree_set: BTreeSet<Decimal>,
        btree_map: BTreeMap<Decimal, String>,
        money: Money,
    }

    let app = api_app(|route: &mut Router| {
        route.post("/decimal", |Valid(_): Valid<HardenedDecimalPayload>| async { "ok" });
    });

    let extreme_json = r#"{
        "amount": 1e9223372036854775807,
        "hash_set": ["1e9223372036854775807", 1e9223372036854775807],
        "hash_map": { "1e9223372036854775807": "a" },
        "btree_set": ["1e9223372036854775807", 1e9223372036854775807],
        "btree_map": { "1e9223372036854775807": "b" },
        "money": "1e9223372036854775807"
    }"#;
    app.post("/api/decimal")
        .header("content-type", "application/json")
        .body(extreme_json)
        .await
        .assert_status(422)
        .assert_invalid(&[
            "amount",
            "hash_set.0",
            "hash_set.1",
            "hash_map.1e9223372036854775807",
            "btree_set.0",
            "btree_set.1",
            "btree_map.1e9223372036854775807",
            "money",
        ]);

    app.post("/api/decimal")
        .json(json!({
            "amount": ".+5",
            "hash_set": [".-5"],
            "hash_map": { "1e9223372036854775808": "a" },
            "btree_set": ["1e-9223372036854775808"],
            "btree_map": { "1e1001": "b" },
            "money": "1_000"
        }))
        .await
        .assert_status(422)
        .assert_invalid(&[
            "amount",
            "hash_set.0",
            "hash_map.1e9223372036854775808",
            "btree_set.0",
            "btree_map.1e1001",
            "money",
        ]);

    app.post("/api/decimal")
        .json(json!({
            "amount": "999.99",
            "hash_set": ["1.5", "2.5"],
            "hash_map": { "10.0": "a", "20.0": "b" },
            "btree_set": ["1e309"],
            "btree_map": { "1e-1000": "tiny" },
            "money": "42.50"
        }))
        .await
        .assert_ok();
}

#[tokio::test]
async fn password_failure_paths_before_the_password_scrub_old_input_and_request_debug() {
    use laravel::hash::Password;

    #[derive(Deserialize, Validate)]
    struct Account {
        username: String,
        secret_pass: Password,
    }

    #[derive(Deserialize, Validate)]
    #[validate(anyone)]
    struct Signup {
        email: String,
        account: Account,
    }

    #[derive(Deserialize, Validate)]
    #[validate(anyone)]
    struct Login {
        #[validate(required, email)]
        email: String,
        secret_pass: Password,
    }

    assert_scrubbed::<Signup>(
        Submit::Form(&[
            ("email", "keep3a@example.com"),
            ("account[secret_pass]", "LeakMissing3a!"),
            ("account[secret_pass_confirmation]", "LeakMissingConfirm3a!"),
        ]),
        &["keep3a@example.com"],
        &["LeakMissing3a!", "LeakMissingConfirm3a!"],
    )
    .await;

    assert_scrubbed::<Signup>(
        Submit::Json(json!({
            "email": "keep3b@example.com",
            "account": {
                "username": 123,
                "secret_pass": "LeakMistyped3b!",
                "secret_pass_confirmation": "LeakMistypedConfirm3b!"
            }
        })),
        &["keep3b@example.com"],
        &["LeakMistyped3b!", "LeakMistypedConfirm3b!"],
    )
    .await;

    assert_scrubbed::<Login>(
        Submit::Form(&[
            ("email", "not-an-email"),
            ("secret_pass", ""),
            ("secret_pass_confirmation", "LeakEmptyConfirm3c!"),
        ]),
        &["not-an-email"],
        &["LeakEmptyConfirm3c!"],
    )
    .await;
}

#[tokio::test]
async fn type_aliases_preserve_structural_schemas() {
    use std::collections::{HashMap, HashSet};
    use std::sync::{Arc, Mutex};

    use laravel::hash::Password;
    use uuid::Uuid;

    #[derive(Deserialize, PartialEq, Eq, Hash, serde::Serialize, laravel::Enum)]
    enum Role {
        Admin,
        User,
    }

    #[derive(Deserialize, Validate, PartialEq, Eq, Hash)]
    struct Grant {
        role: Role,
        id: Uuid,
    }

    #[derive(Deserialize, Validate)]
    struct Cred {
        role: Role,
        secret: Password,
    }

    type NestedUuidMap = HashMap<String, HashMap<Uuid, Role>>;
    type RolePair = Grant;
    type CredPair = Cred;

    #[derive(Deserialize, Validate)]
    #[validate(anyone)]
    struct AliasPayload {
        nested: NestedUuidMap,
        pair: RolePair,
        #[validate(different(pair))]
        other_pair: RolePair,
        #[validate(distinct)]
        pairs: Vec<RolePair>,
        #[validate(min_items(2))]
        pair_set: HashSet<RolePair>,
        cred: CredPair,
    }

    let debug_log = Arc::new(Mutex::new(String::new()));
    let captured = debug_log.clone();

    let app = session_app(|routing: &mut Routing| {
        routing.api(|route: &mut Router| {
            route.post("/alias", |Valid(_): Valid<AliasPayload>| async { "ok" });
        });
        routing.web(move |route: &mut Router| {
            route.post("/alias-web", move |request: Request| {
                let captured = captured.clone();
                async move {
                    let result = request.validate::<AliasPayload>().await;
                    *captured.lock().unwrap() = format!("{request:?}");
                    result?;
                    Ok::<_, laravel::Error>("ok")
                }
            });
            route.get("/old", |request: Request| async move {
                let session = request.session()?;
                Ok::<_, laravel::Error>(Json(session.get::<Value>("_old_input").unwrap_or(Value::Null)))
            });
        });
    });

    let lower = "550e8400-e29b-41d4-a716-446655440000";
    let upper = "550E8400-E29B-41D4-A716-446655440000";
    let other_uuid = "660e8400-e29b-41d4-a716-446655440000";

    let response = app
        .post("/api/alias")
        .json(json!({
            "nested": { "team": { (lower): "Admin", (upper): "User" } },
            "pair": {"role": "Admin", "id": lower},
            "other_pair": {"role": "Admin", "id": upper},
            "pairs": [{"role": "Admin", "id": lower}, {"role": "Admin", "id": upper}],
            "pair_set": [{"role": "Admin", "id": lower}, {"role": "Admin", "id": upper}],
            "cred": {"role": "Admin", "secret": "X".repeat(73)}
        }))
        .await;
    response
        .assert_status(422)
        .assert_invalid(&["nested.team", "other_pair", "pairs", "pair_set", "cred.secret"]);

    let response = app
        .post("/alias-web")
        .header("referer", "/form")
        .header("accept", "text/html")
        .header("content-type", "application/json")
        .body(
            json!({
                "nested": { "team": { (lower): "Admin" } },
                "pair": {"role": "Admin", "id": lower},
                "other_pair": {"role": "Admin", "id": upper},
                "pairs": [{"role": "Admin", "id": lower}],
                "pair_set": [{"role": "Admin", "id": lower}, {"role": "User", "id": other_uuid}],
                "cred": {"role": "Admin", "secret": "AliasSecretPass!"}
            })
            .to_string(),
        )
        .await;
    response.assert_status(302);
    let old: Value = app.get("/old").with_cookies_from(&response).await.assert_ok().json();
    assert!(
        !old.to_string().contains("AliasSecretPass!"),
        "old input leaked CredPair password: {old}"
    );
    assert!(
        !debug_log.lock().unwrap().contains("AliasSecretPass!"),
        "Request::Debug leaked CredPair password"
    );

    app.post("/api/alias")
        .json(json!({
            "nested": { "team": { (lower): "Admin", (other_uuid): "User" } },
            "pair": {"role": "Admin", "id": lower},
            "other_pair": {"role": "Admin", "id": other_uuid},
            "pairs": [{"role": "Admin", "id": lower}, {"role": "User", "id": lower}],
            "pair_set": [{"role": "Admin", "id": lower}, {"role": "Admin", "id": other_uuid}],
            "cred": {"role": "Admin", "secret": "valid-secret"}
        }))
        .await
        .assert_ok();
}

#[tokio::test]
async fn query_top_level_sometimes_option_preserves_present_none_vs_missing() {
    use laravel::http::Query;
    use laravel::validation::Sometimes;

    fn present_none() -> Sometimes<Option<String>> {
        Sometimes::Present(None)
    }

    #[laravel::query]
    struct PresentNoneQuery {
        #[serde(default = "present_none")]
        #[validate(present)]
        present_note: Sometimes<Option<String>>,
        #[serde(default = "present_none")]
        #[validate(missing_with(other))]
        conflict_note: Sometimes<Option<String>>,
        #[serde(default)]
        #[validate(missing_with(other))]
        absent_note: Sometimes<Option<String>>,
        #[serde(default = "present_none")]
        trigger: Sometimes<Option<String>>,
        #[validate(missing_with(trigger))]
        blocked: Option<String>,
        other: Option<String>,
    }

    let app = api_app(|route: &mut Router| {
        route.get("/sometimes", |Query(q): Query<PresentNoneQuery>| async move {
            Json(json!({
                "present_note_is_present": q.present_note.present().is_some(),
                "absent_note_is_present": q.absent_note.present().is_some(),
            }))
        });
    });

    let ok = app.get("/api/sometimes").await.assert_ok().json();
    assert_eq!(
        ok,
        json!({ "present_note_is_present": true, "absent_note_is_present": false })
    );

    let response = app.get("/api/sometimes?other=yes").await;
    response.assert_status(400);
    let errors = response.json()["errors"].clone();
    assert!(
        errors.get("conflict_note").is_some(),
        "expected conflict_note error: {errors}"
    );
    assert!(
        errors.get("absent_note").is_none(),
        "unexpected absent_note error: {errors}"
    );

    #[laravel::query]
    struct RequiredBlockedQuery {
        #[serde(default = "present_none")]
        trigger: Sometimes<Option<String>>,
        #[validate(missing_with(trigger))]
        blocked: String,
    }

    let app2 = api_app(|route: &mut Router| {
        route.get("/blocked", |Query(_): Query<RequiredBlockedQuery>| async { "ok" });
    });

    let response = app2.get("/api/blocked?blocked=forbidden").await;
    response.assert_status(400);
    assert!(
        response.json()["errors"].get("blocked").is_some(),
        "expected blocked error: {}",
        response.json()
    );
}

#[tokio::test]
async fn query_nested_enum_and_newtype_defaults_enforce_cross_field_rules() {
    use laravel::http::Query;

    #[derive(Default, Deserialize, serde::Serialize, laravel::Enum)]
    #[serde(rename_all = "snake_case")]
    enum Scope {
        #[default]
        Public,
        Private,
    }

    #[derive(Default, Deserialize, laravel::Newtype)]
    struct Extra(String);

    #[derive(Deserialize, Validate)]
    struct InnerWithRule {
        #[serde(default)]
        scope: Scope,
        #[validate(prohibited_if(scope, "public"))]
        admin_only: Option<String>,
    }

    #[laravel::query]
    struct SearchWithInnerRule {
        inner: InnerWithRule,
    }

    #[derive(Deserialize, Validate)]
    struct InnerUnreferenced {
        #[serde(default)]
        extra: Extra,
        name: String,
    }

    #[laravel::query]
    struct SearchUnreferenced {
        inner: InnerUnreferenced,
    }

    let app = api_app(|route: &mut Router| {
        route.get("/guarded", |Query(_): Query<SearchWithInnerRule>| async { "ok" });
        route.get("/unreferenced", |Query(_): Query<SearchUnreferenced>| async { "ok" });
    });

    app.get("/api/guarded?inner[admin_only]=secret")
        .await
        .assert_status(400)
        .assert_json(json!({"errors": {
            "inner.admin_only": ["The inner.admin only field is prohibited when inner.scope is public."]
        }}));

    app.get("/api/unreferenced?inner[name]=hello").await.assert_ok();
}

#[tokio::test]
async fn spoofed_serde_json_private_number_maps_are_rejected() {
    use laravel::numeric::Decimal;

    #[derive(Deserialize, Validate)]
    #[validate(anyone)]
    struct DirectDecimal {
        #[validate(min_value(10))]
        amount: Decimal,
    }

    let app = api_app(|route: &mut Router| {
        route.post("/direct", |Valid(d): Valid<DirectDecimal>| async move {
            d.amount.to_string()
        });
    });

    let raw_spoof = r#"{"amount":{"$serde_json::private::Number":"19.99"}}"#;
    let escaped_spoof = r#"{"amount":{"\u0024serde_json::private::Number":"19.99"}}"#;

    for body in [raw_spoof, escaped_spoof] {
        app.post("/api/direct")
            .header("content-type", "application/json")
            .body(body)
            .await
            .assert_status(422);
    }

    app.post("/api/direct")
        .form([("amount[$serde_json::private::Number]", "19.99")])
        .await
        .assert_status(422);

    app.post("/api/direct")
        .json(json!({ "amount": "19.99" }))
        .await
        .assert_ok();
    app.post("/api/direct")
        .json(json!({ "amount": 19.99 }))
        .await
        .assert_ok();
}

#[tokio::test]
async fn missing_or_null_password_fields_still_scrub_confirmation_from_old_input_and_debug() {
    use laravel::hash::Password;

    #[derive(Deserialize, Validate)]
    #[validate(anyone)]
    struct NestedSecrets {
        secret: Password,
        opt_secret: Option<Password>,
    }

    #[derive(Deserialize, Validate)]
    #[validate(anyone)]
    struct ConfirmSecretsForm {
        #[validate(required)]
        label: String,
        #[validate(confirmed)]
        secret: Password,
        #[validate(confirmed)]
        opt_secret: Option<Password>,
        nested: NestedSecrets,
    }

    assert_scrubbed::<ConfirmSecretsForm>(
        Submit::Form(&[
            ("label", ""),
            ("secret_confirmation", "LEAK_MISSING_PRIMARY"),
            ("opt_secret", ""),
            ("opt_secret_confirmation", "LEAK_NULL_OPT"),
            ("nested[secret_confirmation]", "LEAK_NESTED_MISSING"),
            ("nested[opt_secret_confirmation]", "LEAK_NESTED_OPT"),
        ]),
        &[],
        &[
            "LEAK_MISSING_PRIMARY",
            "LEAK_NULL_OPT",
            "LEAK_NESTED_MISSING",
            "LEAK_NESTED_OPT",
        ],
    )
    .await;
}

#[tokio::test]
async fn query_enum_defaults_enforce_self_and_cross_field_rules() {
    use laravel::http::Query;

    #[derive(Deserialize, Default, PartialEq, Eq, serde::Serialize, laravel::Enum)]
    #[serde(rename_all = "snake_case")]
    enum Mode {
        #[default]
        Public,
        Private,
    }

    #[laravel::query]
    struct StrictDefaultQuery {
        #[default]
        #[validate(one_of(["private"]))]
        mode: Mode,
    }

    #[laravel::query]
    struct CrossFieldQuery {
        #[default]
        mode: Mode,
        #[validate(prohibited_if(mode, "public"))]
        secret_filter: Option<String>,
    }

    let app = api_app(|route: &mut Router| {
        route.get("/strict-default", |Query(_): Query<StrictDefaultQuery>| async { "ok" });
        route.get("/cross-default", |Query(q): Query<CrossFieldQuery>| async move {
            format!("{:?}", q.secret_filter)
        });
    });

    app.get("/api/strict-default")
        .await
        .assert_status(400)
        .assert_invalid(&["mode"]);
    app.get("/api/strict-default?mode=private").await.assert_ok();

    let resp = app.get("/api/cross-default?secret_filter=admin").await;
    resp.assert_ok();
    assert_eq!(resp.text(), "None");
    let resp = app.get("/api/cross-default?mode=private&secret_filter=admin").await;
    resp.assert_ok();
    assert_eq!(resp.text(), "Some(\"admin\")");
}

#[tokio::test]
async fn validates_request_rules_can_inspect_decoded_self_fields() {
    #[derive(Deserialize, Validate)]
    struct WebhookInput {
        #[validate(required, one_of(["http", "queue"]))]
        kind: String,
        #[validate(required)]
        target: String,
        port: Option<u16>,
    }

    impl laravel::validation::ValidatesRequest for WebhookInput {
        async fn authorize(_: &Request) -> laravel::Result<bool> {
            Ok(true)
        }

        async fn rules(&self, _: &Request, rules: Rules) -> laravel::Result<Rules> {
            if self.kind == "http" {
                Ok(rules
                    .field("target", [Rule::url(["https"])])
                    .field("port", [Rule::required(), Rule::min_value(1)]))
            } else {
                Ok(rules.field("target", [Rule::alpha_dash()]))
            }
        }
    }

    let app = api_app(|route: &mut Router| {
        route.post("/webhooks", |Valid(w): Valid<WebhookInput>| async move { w.target });
    });

    app.post("/api/webhooks")
        .json(json!({ "kind": "http", "target": "http://insecure.example.com" }))
        .await
        .assert_status(422)
        .assert_invalid(&["target", "port"]);

    let resp = app
        .post("/api/webhooks")
        .json(json!({ "kind": "http", "target": "https://hooks.example.com", "port": 443 }))
        .await;
    resp.assert_ok();
    assert_eq!(resp.text(), "https://hooks.example.com");

    app.post("/api/webhooks")
        .json(json!({ "kind": "queue", "target": "not a queue!" }))
        .await
        .assert_status(422)
        .assert_invalid(&["target"]);

    let resp = app
        .post("/api/webhooks")
        .json(json!({ "kind": "queue", "target": "billing-events" }))
        .await;
    resp.assert_ok();
    assert_eq!(resp.text(), "billing-events");
}

mod decode_first_projection {
    use std::collections::{HashMap, HashSet};

    use super::session_app;

    use laravel::http::{Json, Request};
    use laravel::routing::{Router, Routing};
    use laravel::testing::MakesHttpRequests;
    use laravel::validation::{Validate, ValidatesRequest};
    use serde::Deserialize;
    use serde::de::DeserializeOwned;
    use serde_json::{Value, json};

    async fn submit<T: DeserializeOwned + ValidatesRequest + Send + 'static>(body: Value) -> (u16, Value) {
        let app = session_app(|routing: &mut Routing| {
            routing.api(|route: &mut Router| {
                route.post("/check", |request: Request| async move {
                    request.validate::<T>().await?;
                    Ok::<_, laravel::Error>(Json(json!("ok")))
                });
            });
        });
        let response = app.post("/api/check").json(&body).await;
        (response.status().as_u16(), response.json())
    }

    #[derive(Debug, Deserialize, serde::Serialize, laravel::Enum)]
    #[serde(rename_all = "snake_case")]
    enum Unordered {
        #[serde(alias = "r")]
        Red,
    }

    #[derive(Deserialize, Validate)]
    #[validate(anyone)]
    struct Compared {
        #[validate(distinct)]
        colors: Option<Vec<Unordered>>,
        #[validate(not_one_of(["red"]))]
        color: Option<Unordered>,
        other: Option<Unordered>,
        #[validate(different(other))]
        pair: Option<Unordered>,
    }

    #[derive(Debug, Deserialize, laravel::Newtype)]
    struct Tag(String);

    #[derive(Debug, Deserialize, PartialEq, Eq, Hash, laravel::Newtype)]
    struct Code(String);

    #[derive(Debug, Deserialize, PartialEq, laravel::Newtype)]
    struct Amount(u32);

    #[derive(Deserialize, Validate)]
    #[validate(anyone)]
    struct Opaque {
        #[validate(each(min_length(3)))]
        tags: Vec<Tag>,
        #[validate(each(min_length(3)))]
        named: HashMap<String, Tag>,
        #[validate(min_length(3), one_of(["abc", "abcd"]))]
        code: Code,
        #[validate(each(min_length(3)))]
        codes: HashSet<Code>,
    }

    #[derive(Deserialize, Validate)]
    #[validate(anyone)]
    struct Amounts {
        #[validate(distinct)]
        amounts: Vec<Amount>,
    }

    #[derive(Deserialize, Validate)]
    #[validate(anyone)]
    struct Groups {
        #[validate(distinct)]
        sets: Vec<HashSet<u32>>,
        #[validate(distinct)]
        maps: Vec<HashMap<String, u32>>,
        set: HashSet<u32>,
    }

    fn errors(body: &Value) -> Vec<String> {
        let mut keys: Vec<String> = body["errors"]
            .as_object()
            .map(|e| e.keys().cloned().collect())
            .unwrap_or_default();
        keys.sort();
        keys
    }

    #[tokio::test]
    async fn newtype_items_keep_their_container_shape_and_text_rules_read_their_input() {
        let valid = json!({
            "tags": ["abcd"],
            "named": {"x": "abcd"},
            "code": "abc",
            "codes": ["abcd", "efgh"],
        });
        assert_eq!(submit::<Opaque>(valid).await, (200, json!("ok")));

        let (status, body) = submit::<Opaque>(json!({
            "tags": ["ab"],
            "named": {"x": "ab"},
            "code": "ab",
            "codes": ["abcd", "ab"],
        }))
        .await;
        assert_eq!(status, 422);
        assert_eq!(errors(&body), ["code", "codes.1", "named.x", "tags.0"]);
        assert_eq!(
            body["errors"]["code"],
            json!([
                "The code field must be at least 3 characters.",
                "The selected code is invalid."
            ])
        );
    }

    #[tokio::test]
    async fn distinct_compares_newtypes_by_their_inner_value() {
        let (status, body) = submit::<Amounts>(json!({"amounts": [1, "1"]})).await;
        assert_eq!((status, errors(&body)), (422, vec!["amounts".to_owned()]));
        assert_eq!(submit::<Amounts>(json!({"amounts": [1, 2]})).await, (200, json!("ok")));
    }

    #[tokio::test]
    async fn rules_compare_enums_by_their_decoded_serde_name() {
        // An alias such as "r" decodes to the same value as "red", so every rule sees "red"...
        for (body, failed) in [
            (json!({"colors": ["red", "r"]}), "colors"),
            (json!({"color": "r"}), "color"),
            (json!({"other": "red", "pair": "r"}), "pair"),
        ] {
            let (status, body) = submit::<Compared>(body).await;
            assert_eq!((status, errors(&body)), (422, vec![failed.to_owned()]));
        }
    }

    #[tokio::test]
    async fn large_sets_and_maps_validate_in_linear_time() {
        let items: Vec<u32> = (0..20_000).collect();
        let map: serde_json::Map<String, Value> = items.iter().map(|i| (format!("k{i}"), json!(i))).collect();
        let started = std::time::Instant::now();
        let (status, body) = submit::<Groups>(json!({
            "sets": [items, items],
            "maps": [map, map],
            "set": items,
        }))
        .await;
        assert_eq!(status, 422);
        assert_eq!(errors(&body), ["maps", "sets"]);
        assert!(started.elapsed().as_secs() < 10, "took {:?}", started.elapsed());
    }

    #[derive(Debug, Deserialize, Validate)]
    struct Shipment {
        method: String,
        weight: u32,
        notes: Option<String>,
    }

    impl ValidatesRequest for Shipment {
        async fn authorize(_: &Request) -> laravel::Result<bool> {
            Ok(true)
        }

        async fn rules(
            &self,
            _: &Request,
            rules: laravel::validation::Rules,
        ) -> laravel::Result<laravel::validation::Rules> {
            // A placeholder `0` or `""` for a field that failed would add this rule...
            let unusual = self.weight == 0 || self.method.is_empty();
            Ok(if unusual {
                rules.field("notes", [laravel::validation::Rule::required()])
            } else {
                rules
            })
        }
    }

    #[tokio::test]
    async fn request_rules_never_read_a_field_that_failed_to_decode() {
        for (body, failed) in [
            (json!({"method": "air", "weight": "heavy"}), "weight"),
            (json!({"method": 5, "weight": 3}), "method"),
            (json!({"weight": 3}), "method"),
        ] {
            let (status, response) = submit::<Shipment>(body).await;
            assert_eq!(status, 422);
            assert_eq!(errors(&response), [failed]);
        }
        let (status, response) = submit::<Shipment>(json!({"method": "air", "weight": 0})).await;
        assert_eq!((status, errors(&response)), (422, vec!["notes".to_owned()]));
    }

    #[tokio::test]
    async fn validate_method_checks_structs_directly_without_a_request() {
        use std::collections::BTreeMap;

        use laravel::numeric::Decimal;
        use laravel::validation::{Field, RuleError, Sometimes, ValidationError, ValidationRule};

        struct Lowercase;

        impl ValidationRule for Lowercase {
            async fn validate(&self, field: &Field<'_>) -> Result<(), RuleError> {
                match field.value.and_then(|v| v.as_str()) {
                    Some(text) if text == text.to_lowercase() => Ok(()),
                    _ => Err(field.reject("The :attribute field must be lowercase.")),
                }
            }
        }

        #[derive(Deserialize, Validate)]
        struct Address {
            #[validate(required)]
            city: String,
        }

        #[derive(Validate)]
        #[validate(form = "import")]
        struct ImportedPost {
            #[validate(required, max_length(10))]
            title: String,
            #[validate(required, Lowercase)]
            slug: String,
            #[validate(min_length(5))]
            subtitle: Option<String>,
            #[validate(required)]
            published_on: Option<jiff::civil::Date>,
            #[validate(required)]
            nickname: Sometimes<String>,
            #[validate(decimal(2))]
            price: Decimal,
            #[validate(after(starts_on))]
            ends_on: jiff::civil::Date,
            starts_on: jiff::civil::Date,
            address: Address,
        }

        let bad = ImportedPost {
            title: String::new(),
            slug: "Bad-Slug".into(),
            subtitle: None,
            published_on: None,
            nickname: Sometimes::Missing,
            price: "12.5".parse().unwrap(),
            starts_on: "2026-06-10".parse().unwrap(),
            ends_on: "2026-06-01".parse().unwrap(),
            address: Address { city: String::new() },
        };

        let err = bad.validate().await.unwrap_err();
        let ValidationError::Invalid(invalid) = err else {
            panic!("expected Invalid, got {err:?}");
        };
        assert_eq!(invalid.form(), "import");
        let keys: Vec<&str> = invalid.errors().keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            vec!["title", "slug", "published_on", "price", "ends_on", "address.city"]
        );
        assert_eq!(invalid.errors()["slug"], vec!["The slug field must be lowercase."]);

        let good = ImportedPost {
            title: "Hello".into(),
            slug: "hello-world".into(),
            subtitle: None,
            published_on: Some("2026-06-01".parse().unwrap()),
            nickname: Sometimes::Present("tay".into()),
            price: "12.50".parse().unwrap(),
            starts_on: "2026-06-01".parse().unwrap(),
            ends_on: "2026-06-10".parse().unwrap(),
            address: Address { city: "Austin".into() },
        };
        good.validate().await.unwrap();

        let boxed = Box::new(Address { city: String::new() });
        assert!(matches!(boxed.validate().await, Err(ValidationError::Invalid(e)) if e.errors().contains_key("city")));

        let opt_some = Some(Address { city: String::new() });
        assert!(
            matches!(opt_some.validate().await, Err(ValidationError::Invalid(e)) if e.errors().contains_key("city"))
        );
        let opt_none: Option<Address> = None;
        opt_none.validate().await.unwrap();

        let list = vec![Address { city: "Austin".into() }, Address { city: String::new() }];
        assert!(matches!(list.validate().await, Err(ValidationError::Invalid(e)) if e.errors().contains_key("1.city")));

        let mut map = BTreeMap::new();
        map.insert("home".to_owned(), Address { city: String::new() });
        assert!(
            matches!(map.validate().await, Err(ValidationError::Invalid(e)) if e.errors().contains_key("home.city"))
        );
    }

    #[tokio::test]
    async fn validate_method_propagates_to_422_response_in_a_handler() {
        #[derive(Validate)]
        struct ImportedPost {
            #[validate(required)]
            title: String,
        }

        let app = super::api_app(|route: &mut Router| {
            route.post("/import", || async {
                let post = ImportedPost { title: String::new() };
                post.validate().await?;
                Ok::<_, laravel::Error>("ok")
            });
        });

        app.post("/api/import")
            .await
            .assert_status(422)
            .assert_invalid(&["title"]);
    }
}

#[tokio::test]
async fn colliding_map_keys_reject_without_amplifying_stored_values() {
    use std::collections::{BTreeMap, HashMap};

    use laravel::numeric::Decimal;
    use uuid::Uuid;

    fn colliding_json_map(keys: impl IntoIterator<Item = String>, payload: &str) -> serde_json::Map<String, Value> {
        let keys: Vec<String> = keys.into_iter().collect();
        let last = keys.len().saturating_sub(1);
        keys.into_iter()
            .enumerate()
            .map(|(i, k)| (k, Value::String(if i == last { payload } else { "a" }.to_owned())))
            .collect()
    }

    #[derive(Deserialize, Validate)]
    #[validate(anyone)]
    struct CollidingMaps {
        uuids: HashMap<Uuid, String>,
        decimals: BTreeMap<Decimal, String>,
        #[validate(confirmed)]
        confirmed_uuids: HashMap<Uuid, String>,
        #[validate(contains(["payload"]))]
        checked_uuids: HashMap<Uuid, String>,
    }

    let app = api_app(|route: &mut Router| {
        route.post("/maps", |Valid(_): Valid<CollidingMaps>| async { "ok" });
    });

    let uuid = "abcdef01-abcd-4bcd-abcd-abcdefabcdef";
    let uuid_variants = |n: usize| {
        let letters: Vec<usize> = uuid
            .bytes()
            .enumerate()
            .filter_map(|(i, b)| b.is_ascii_alphabetic().then_some(i))
            .collect();
        (0..n).map(move |mask| {
            let mut bytes = uuid.as_bytes().to_vec();
            for (bit, &pos) in letters.iter().enumerate() {
                if bit < usize::BITS as usize && (mask >> bit) & 1 == 1 {
                    bytes[pos] = bytes[pos].to_ascii_uppercase();
                }
            }
            String::from_utf8(bytes).unwrap()
        })
    };
    let dec_variants = (0..1_000).map(|i| format!("{}1", "0".repeat(i)));
    let large = "x".repeat(256 * 1024);

    app.post("/api/maps")
        .json(json!({
            "uuids": colliding_json_map(uuid_variants(1_000), &large),
            "decimals": colliding_json_map(dec_variants, &large),
            "confirmed_uuids": { (uuid): &large },
            "confirmed_uuids_confirmation": colliding_json_map(uuid_variants(1_000), &large),
            "checked_uuids": {
                "550E8400-E29B-41D4-A716-446655440000": "ignored",
                "550e8400-e29b-41d4-a716-446655440000": "payload",
            },
        }))
        .await
        .assert_status(422)
        .assert_invalid(&["uuids", "decimals", "checked_uuids"]);

    app.post("/api/maps")
        .json(json!({
            "uuids": { (uuid): "ok" },
            "decimals": { "1.50": "ok" },
            "confirmed_uuids": { (uuid): "ok" },
            "confirmed_uuids_confirmation": { (uuid): "ok" },
            "checked_uuids": { (uuid): "payload" },
        }))
        .await
        .assert_ok();
}

#[tokio::test]
async fn duplicate_set_items_walk_once_and_scrub_passwords() {
    use std::collections::{BTreeMap, HashSet};
    use std::hash::{Hash, Hasher};
    use std::sync::atomic::{AtomicUsize, Ordering};

    use laravel::hash::Password;
    use laravel::numeric::Decimal;
    use laravel::validation::{Field, RuleError, ValidationRule};

    static CHECKS: AtomicUsize = AtomicUsize::new(0);

    struct CountCheck;

    impl ValidationRule for CountCheck {
        async fn validate(&self, _: &Field<'_>) -> Result<(), RuleError> {
            CHECKS.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
    }

    #[derive(Debug, Deserialize, Validate)]
    struct Item {
        id: u64,
        #[validate(alpha_num, CountCheck)]
        body: String,
        #[serde(default)]
        tags: BTreeMap<Decimal, String>,
    }

    impl PartialEq for Item {
        fn eq(&self, other: &Self) -> bool {
            self.id == other.id
        }
    }
    impl Eq for Item {}
    impl Hash for Item {
        fn hash<H: Hasher>(&self, state: &mut H) {
            self.id.hash(state);
        }
    }

    #[derive(Deserialize, Validate)]
    #[validate(anyone)]
    struct ItemSetForm {
        items: HashSet<Item>,
        #[serde(default)]
        nums: HashSet<u32>,
    }

    #[derive(Deserialize, Validate)]
    struct Account {
        id: u64,
        secret: Password,
    }

    impl PartialEq for Account {
        fn eq(&self, other: &Self) -> bool {
            self.id == other.id
        }
    }
    impl Eq for Account {}
    impl Hash for Account {
        fn hash<H: Hasher>(&self, state: &mut H) {
            self.id.hash(state);
        }
    }

    #[derive(Deserialize, Validate)]
    #[validate(anyone)]
    struct SecretForm {
        #[validate(required)]
        label: String,
        accounts: HashSet<Account>,
    }

    let app = session_app(|routing: &mut Routing| {
        routing.api(|route: &mut Router| {
            route.post("/items", |Valid(_): Valid<ItemSetForm>| async { "ok" });
        });
        routing.web(|route: &mut Router| {
            route.post("/secrets", |Valid(_): Valid<SecretForm>| async { "ok" });
            route.get("/old", |request: Request| async move {
                let session = request.session()?;
                Ok::<_, laravel::Error>(Json(session.get::<Value>("_old_input").unwrap_or(Value::Null)))
            });
        });
    });

    let mut entries = vec![json!({ "id": 1, "body": "a".repeat(64 * 1024), "tags": { "1": "ok" } })];
    entries.extend((0..1_000).map(|_| json!({ "id": 1, "body": "b", "tags": { "1": "a", "01": "b" } })));
    CHECKS.store(0, Ordering::Relaxed);
    app.post("/api/items")
        .json(json!({ "items": entries }))
        .await
        .assert_ok();
    assert_eq!(CHECKS.load(Ordering::Relaxed), 1);

    let response = app
        .post("/api/items")
        .json(json!({
            "items": [
                { "id": 1, "body": "ok", "tags": { "1": "a", "01": "b" } },
                { "id": 1, "body": "ok", "tags": { "1": "c" } },
            ],
            "nums": ["bad-1", "bad-2"],
        }))
        .await;
    response
        .assert_status(422)
        .assert_invalid(&["items.0.tags", "nums.0", "nums.1"]);

    let redirect = app
        .post("/secrets")
        .header("referer", "/form")
        .header("accept", "text/html")
        .header("content-type", "application/json")
        .body(
            json!({
                "label": "",
                "accounts": [
                    { "id": 1, "secret": "DupSecretZero!" },
                    { "id": 1, "secret": "DupSecretOne!" },
                ],
            })
            .to_string(),
        )
        .await;
    redirect.assert_status(302);
    let old = app
        .get("/old")
        .with_cookies_from(&redirect)
        .await
        .assert_ok()
        .json()
        .to_string();
    assert!(!old.contains("DupSecretZero!"));
    assert!(!old.contains("DupSecretOne!"));
}

#[tokio::test]
async fn transformed_sets_reject_entries_that_merge_during_transform() {
    use std::collections::{BTreeMap, BTreeSet};

    use laravel::numeric::Decimal;

    #[derive(Debug, Deserialize, Validate)]
    struct Coded {
        #[transform(lowercase)]
        code: String,
        #[validate(decimal(0, 2))]
        price: Decimal,
    }

    impl PartialEq for Coded {
        fn eq(&self, other: &Self) -> bool {
            self.code == other.code
        }
    }
    impl Eq for Coded {}
    impl PartialOrd for Coded {
        fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
            Some(self.cmp(other))
        }
    }
    impl Ord for Coded {
        fn cmp(&self, other: &Self) -> std::cmp::Ordering {
            self.code.cmp(&other.code)
        }
    }

    #[derive(Deserialize, Validate)]
    #[validate(anyone)]
    struct CodedForm {
        items: BTreeSet<Coded>,
    }

    #[derive(Deserialize, Validate)]
    #[validate(anyone)]
    struct CompositeForm {
        #[transform(lowercase)]
        maps: BTreeSet<BTreeMap<Decimal, String>>,
        #[transform(uppercase)]
        regions: BTreeSet<String>,
    }

    let app = api_app(|route: &mut Router| {
        route.post("/coded", |Valid(form): Valid<CodedForm>| async move {
            Json(
                form.items
                    .into_iter()
                    .map(|i| format!("{}={}", i.code, i.price))
                    .collect::<Vec<_>>(),
            )
        });
        route.post("/composite", |Valid(form): Valid<CompositeForm>| async move {
            Json(form.regions.into_iter().collect::<Vec<_>>())
        });
    });

    app.post("/api/coded")
        .json(json!({ "items": [{ "code": "a", "price": "1.00" }, { "code": "A", "price": "9.999" }] }))
        .await
        .assert_status(422)
        .assert_invalid(&["items"]);

    // The set discards duplicate codes before validation, so only the first price matters...
    app.post("/api/coded")
        .json(json!({ "items": [{ "code": "a", "price": "1.00" }, { "code": "a", "price": "9.999" }] }))
        .await
        .assert_ok()
        .assert_json(json!(["a=1.00"]));

    app.post("/api/coded")
        .json(json!({ "items": [{ "code": "A", "price": "9.999" }, { "code": "A", "price": "1.00" }] }))
        .await
        .assert_status(422)
        .assert_invalid(&["items.0.price"]);

    // A transform can merge plain strings, but merging maps could hide invalid entries...
    app.post("/api/composite")
        .json(json!({ "maps": [{ "1": "a" }, { "1": "A", "01": "A" }], "regions": ["us-east", "US-EAST"] }))
        .await
        .assert_status(422)
        .assert_invalid(&["maps"]);

    app.post("/api/composite")
        .json(json!({ "maps": [{ "1": "a" }], "regions": ["us-east", "US-EAST"] }))
        .await
        .assert_ok()
        .assert_json(json!(["US-EAST"]));
}
