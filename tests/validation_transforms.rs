use std::collections::{BTreeSet, HashMap, HashSet};

use laravel::http::{Json, Next, Request, Response, middleware};
use laravel::prelude::*;
use laravel::testing::prelude::*;
use laravel::validation::{
    Field, Rule, RuleError, Rules, Sometimes, Valid, ValidRequest, ValidatesRequest, ValidationRule,
};
use serde::{Deserialize, Serialize};
use serde_json::json;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, laravel::Newtype)]
struct Email(String);

#[laravel::input]
#[derive(Serialize)]
#[validate(anyone)]
struct NestedContact {
    #[transform(lowercase)]
    #[validate(required, email)]
    email: String,
}

#[laravel::input]
#[validate(anyone)]
struct TransformShapes {
    #[transform(lowercase)]
    #[validate(required, email, lowercase)]
    email: String,
    #[transform(uppercase)]
    #[validate(required, min_length(2), max_length(2), uppercase, one_of(["US", "CA"]))]
    country: String,
    #[transform(lowercase)]
    nickname: Option<String>,
    #[transform(uppercase)]
    code: Sometimes<String>,
    #[transform(lowercase)]
    optional_code: Sometimes<Option<String>>,
    #[transform(lowercase)]
    #[validate(each(email), distinct)]
    invites: Vec<String>,
    #[transform(lowercase)]
    #[validate(distinct)]
    tags: HashSet<String>,
    #[transform(uppercase)]
    regions: BTreeSet<String>,
    #[transform(lowercase)]
    aliases: HashMap<String, String>,
    #[transform(lowercase)]
    #[validate(required, email)]
    typed_email: Email,
    contact: NestedContact,
}

#[tokio::test]
async fn transforms_apply_to_string_fields_wrappers_collections_newtypes_and_nested_structs() {
    let app = Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_routing(|routing, _| {
            routing.api(|r| {
                r.post("/shapes", |Valid(form): Valid<TransformShapes>| async move {
                    let mut tags: Vec<String> = form.tags.into_iter().collect();
                    tags.sort();
                    Json(json!({
                        "email": form.email,
                        "country": form.country,
                        "nickname": form.nickname,
                        "code": form.code.present(),
                        "optional_code": form.optional_code.present().and_then(|v| v.as_ref()),
                        "invites": form.invites,
                        "tags": tags,
                        "regions": form.regions,
                        "aliases": form.aliases,
                        "typed_email": form.typed_email,
                        "contact": form.contact,
                    }))
                });
            });
        })
        .create();

    let response = app
        .post("/api/shapes")
        .json(json!({
            "email": "  Taylor@Example.COM  ",
            "country": "us",
            "nickname": "ÜBER",
            "code": "ab-1",
            "optional_code": "XyZ",
            "invites": ["Alice@Example.com", "BOB@EXAMPLE.COM"],
            "tags": ["Rust", "Go"],
            "regions": ["us-east", "eu-west"],
            "aliases": {"Primary": "Admin@Example.com"},
            "typed_email": "NewType@Example.com",
            "contact": {"email": "Nested@Example.com"}
        }))
        .await;

    response.assert_ok();
    let body = response.json();
    assert_eq!(body["email"], "taylor@example.com");
    assert_eq!(body["country"], "US");
    assert_eq!(body["nickname"], "über");
    assert_eq!(body["code"], "AB-1");
    assert_eq!(body["optional_code"], "xyz");
    assert_eq!(body["invites"], json!(["alice@example.com", "bob@example.com"]));
    assert_eq!(body["tags"], json!(["go", "rust"]));
    assert_eq!(body["regions"], json!(["EU-WEST", "US-EAST"]));
    assert_eq!(body["aliases"], json!({"Primary": "admin@example.com"}));
    assert_eq!(body["typed_email"], "newtype@example.com");
    assert_eq!(body["contact"]["email"], "nested@example.com");

    let duplicate = app
        .post("/api/shapes")
        .json(json!({
            "email": "taylor@example.com",
            "country": "us",
            "invites": ["Alice@Example.com", "alice@example.com"],
            "tags": ["Rust", "rust"],
            "regions": [],
            "aliases": {},
            "typed_email": "a@example.com",
            "contact": {"email": "b@example.com"}
        }))
        .await;
    duplicate.assert_status(422);
    let errors = duplicate.json();
    assert!(errors["errors"].get("invites").is_some(), "{errors}");
    assert!(errors["errors"].get("tags").is_some(), "{errors}");
}

struct ExactDomain(&'static str);

impl ValidationRule for ExactDomain {
    async fn validate(&self, field: &Field<'_>) -> Result<(), RuleError> {
        let Some(text) = field.value.and_then(|v| v.as_str()) else {
            return Err(field.reject("The :attribute field must be text."));
        };
        if !text.ends_with(self.0) {
            return Err(field.reject("The :attribute domain is not allowed."));
        }
        Ok(())
    }
}

#[laravel::input]
struct DynamicRulesForm {
    #[transform(lowercase)]
    #[validate(required, email, confirmed, ExactDomain("@example.com"))]
    email: String,
    #[transform(lowercase)]
    #[validate(required)]
    role: String,
    #[validate(required_if(role, "admin"))]
    badge: Option<String>,
    #[validate(required)]
    note: String,
}

impl ValidatesRequest for DynamicRulesForm {
    async fn authorize(_: &Request) -> laravel::Result<bool> {
        Ok(true)
    }

    async fn rules(&self, _: &Request, rules: Rules) -> laravel::Result<Rules> {
        if self.role == "admin" {
            return Ok(rules.field("note", [Rule::min_length(5)]));
        }
        Ok(rules)
    }
}

#[tokio::test]
async fn transforms_run_before_custom_rules_dynamic_rules_confirmed_and_cross_field_rules() {
    let app = Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_routing(|routing, _| {
            routing.api(|r| {
                r.post("/dynamic", |input: ValidRequest<DynamicRulesForm>| async move {
                    let (form, _) = input.into_parts();
                    Json(json!({"email": form.email, "role": form.role, "badge": form.badge}))
                });
            });
        })
        .create();

    let ok = app
        .post("/api/dynamic")
        .json(json!({
            "email": "Taylor@EXAMPLE.COM",
            "email_confirmation": "taylor@Example.com",
            "role": "ADMIN",
            "badge": "A-1",
            "note": "hello world"
        }))
        .await;
    ok.assert_ok();
    assert_eq!(
        ok.json(),
        json!({"email": "taylor@example.com", "role": "admin", "badge": "A-1"})
    );

    let fail = app
        .post("/api/dynamic")
        .json(json!({
            "email": "Taylor@EXAMPLE.COM",
            "email_confirmation": "other@example.com",
            "role": "ADMIN",
            "note": "hi"
        }))
        .await;
    fail.assert_status(422);
    let errors = fail.json();
    assert!(errors["errors"].get("email").is_some(), "{errors}");
    assert!(errors["errors"].get("badge").is_some(), "{errors}");
    assert!(errors["errors"].get("note").is_some(), "{errors}");
}

#[tokio::test]
async fn old_input_preserves_what_the_user_typed_on_validation_failure() {
    #[laravel::input]
    #[validate(anyone)]
    struct SignUp {
        #[validate(required)]
        name: String,
        #[transform(lowercase)]
        #[validate(required, email)]
        email: String,
    }

    let app = Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_routing(|routing, _| {
            routing.web(|r| {
                r.get("/signup", |request: Request| async move {
                    Json(json!({ "old_email": request.old::<String>("email") }))
                });
                r.post("/signup", |Valid(form): Valid<SignUp>| async move { form.email });
            });
        })
        .create();

    let submit = app
        .post("/signup")
        .header("referer", "http://localhost/signup")
        .form(json!({"name": "", "email": "Taylor@Example.COM"}))
        .await;
    submit
        .assert_redirect()
        .assert_session_has("_old_input.email", "Taylor@Example.COM");
}

#[tokio::test]
async fn transforms_apply_in_parse_middleware_json_and_query() {
    #[laravel::input]
    #[derive(Serialize)]
    struct Item {
        #[transform(uppercase)]
        sku: String,
        #[transform(lowercase)]
        email: Option<String>,
    }

    #[laravel::query]
    #[derive(Serialize)]
    struct Filters {
        #[transform(lowercase)]
        #[default = "ALL".to_owned()]
        #[validate(one_of(["all", "active", "archived"]))]
        status: String,
        #[transform(uppercase)]
        country: Option<String>,
    }

    #[middleware]
    async fn capture_parsed(mut request: Request, next: Next) -> laravel::Result<Response> {
        request.load_input().await?;
        let item: Item = request.parse()?;
        let mut response = next.run(request).await;
        response
            .headers_mut()
            .insert("x-middleware-sku", item.sku.parse().unwrap());
        Ok(response)
    }

    let app = Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_routing(|routing, _| {
            routing.api(|r| {
                r.post("/parse", |request: Request| async move {
                    let item: Item = request.parse()?;
                    Ok::<_, laravel::Error>(Json(item))
                })
                .middleware(capture_parsed);
                r.post("/json-batch", |Json(items): Json<Vec<Item>>| async move { Json(items) });
                r.get(
                    "/filters",
                    |Query(filters): Query<Filters>| async move { Json(filters) },
                );
            });
        })
        .create();

    let parsed = app
        .post("/api/parse")
        .json(json!({"sku": "ab-12", "email": "Sales@Example.com"}))
        .await;
    parsed.assert_ok();
    parsed.assert_header("x-middleware-sku", "AB-12");
    assert_eq!(parsed.json(), json!({"sku": "AB-12", "email": "sales@example.com"}));

    let batch = app
        .post("/api/json-batch")
        .json(json!([{"sku": "x1"}, {"sku": "y2", "email": "A@B.COM"}]))
        .await;
    batch.assert_ok();
    assert_eq!(
        batch.json(),
        json!([{"sku": "X1", "email": null}, {"sku": "Y2", "email": "a@b.com"}])
    );

    let filtered = app.get("/api/filters?status=ACTIVE&country=us").await;
    filtered.assert_ok();
    assert_eq!(filtered.json(), json!({"status": "active", "country": "US"}));

    let fallback = app.get("/api/filters?status=INVALID").await;
    fallback.assert_ok();
    assert_eq!(fallback.json(), json!({"status": "all", "country": null}));
}

#[cfg(feature = "database-sqlite")]
#[tokio::test]
async fn unique_and_exists_query_the_database_with_transformed_values() {
    use laravel::config::database::ConnectionConfig;
    use laravel::db::{self, AssertSqlSafe};

    #[laravel::input]
    #[validate(anyone)]
    struct RegisterEmail {
        #[transform(lowercase)]
        #[validate(required, email, unique("users", "email"))]
        email: String,
    }

    #[laravel::input]
    #[validate(anyone)]
    struct LookupEmail {
        #[transform(lowercase)]
        #[validate(required, email, exists("users", "email"))]
        email: String,
    }

    let app = Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_config(|config, _| {
            config.database.default = "primary".into();
            config
                .database
                .add_connection("primary", ConnectionConfig::new("sqlite::memory:"));
        })
        .with_routing(|routing, _| {
            routing.api(|r| {
                r.post(
                    "/register",
                    |Valid(form): Valid<RegisterEmail>| async move { form.email },
                );
                r.post("/lookup", |Valid(form): Valid<LookupEmail>| async move { form.email });
            });
        })
        .create();

    app.scope(async || {
        let connection = db::default_connection()?;
        for sql in [
            "CREATE TABLE users (id INTEGER PRIMARY KEY, email TEXT NOT NULL UNIQUE)",
            "INSERT INTO users (email) VALUES ('taylor@example.com')",
        ] {
            connection.query(AssertSqlSafe(sql)).statement().await?;
        }
        Ok::<(), laravel::Error>(())
    })
    .await
    .unwrap();

    let dup = app
        .post("/api/register")
        .json(json!({"email": "Taylor@Example.COM"}))
        .await;
    dup.assert_status(422);
    assert!(dup.json()["errors"].get("email").is_some());

    let fresh = app
        .post("/api/register")
        .json(json!({"email": "NewUser@Example.COM"}))
        .await;
    fresh.assert_ok();
    fresh.assert_see("newuser@example.com");

    let found = app
        .post("/api/lookup")
        .json(json!({"email": "TAYLOR@EXAMPLE.COM"}))
        .await;
    found.assert_ok();
    found.assert_see("taylor@example.com");
}

#[tokio::test]
async fn mutually_recursive_structs_and_large_transformed_sets_scale_linearly() {
    #[laravel::input]
    #[derive(Serialize)]
    #[validate(anyone)]
    struct Ping {
        #[transform(lowercase)]
        label: String,
        pong: Option<Box<Pong>>,
    }

    #[laravel::input]
    #[derive(Serialize)]
    struct Pong {
        #[transform(uppercase)]
        code: String,
        ping: Option<Box<Ping>>,
    }

    #[laravel::input]
    #[validate(anyone)]
    struct LargeSet {
        #[transform(lowercase)]
        #[validate(distinct)]
        tags: HashSet<String>,
    }

    let app = Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_routing(|routing, _| {
            routing.api(|r| {
                r.post("/ping", |Valid(form): Valid<Ping>| async move { Json(form) });
                r.post("/large-set", |Valid(form): Valid<LargeSet>| async move {
                    form.tags.len().to_string()
                });
            });
        })
        .create();

    let ping = app
        .post("/api/ping")
        .json(json!({
            "label": "ROOT",
            "pong": {
                "code": "ab",
                "ping": { "label": "LEAF" }
            }
        }))
        .await;
    ping.assert_ok();
    assert_eq!(
        ping.json(),
        json!({
            "label": "root",
            "pong": {
                "code": "AB",
                "ping": { "label": "leaf", "pong": null }
            }
        })
    );

    let items: Vec<String> = (0..10_000).map(|i| format!("TAG-{i}")).collect();
    let started = std::time::Instant::now();
    let res = app.post("/api/large-set").json(json!({"tags": items})).await;
    res.assert_ok();
    res.assert_see("10000");
    assert!(
        started.elapsed().as_secs() < 5,
        "large transformed set took {:?}",
        started.elapsed()
    );
}
