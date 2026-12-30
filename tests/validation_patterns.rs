use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use laravel::Application;
use laravel::config::Env;
use laravel::http::Json;
use laravel::routing::Router;
use laravel::str::Ulid;
use laravel::testing::MakesHttpRequests;
use laravel::validation::{Rule, Rules, Valid, Validate};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::validation::errors;

const V4: &str = "550e8400-e29b-41d4-a716-446655440000";
const V7: &str = "01890f47-6a80-7cc0-8000-000000000000";
const ULID: &str = "01ARZ3NDEKTSV4RRFFQ69G5FAV";

#[tokio::test]
async fn uuid_versions_and_patterns_match_classic_with_explicit_syntax_differences() {
    let fixtures: Vec<Value> = serde_json::from_str(include_str!("fixtures/validation-patterns.json")).unwrap();
    let mut failures = Vec::new();
    for fixture in fixtures {
        let rule = match fixture["rule"].as_str().unwrap() {
            "uuid" if fixture["argument"].is_null() => Rule::uuid(None),
            "uuid" => Rule::uuid(fixture["argument"].as_u64().unwrap() as u8),
            "regex" => Rule::regex(fixture["argument"].as_str().unwrap()).unwrap(),
            "not_regex" => Rule::not_regex(fixture["argument"].as_str().unwrap()).unwrap(),
            _ => unreachable!(),
        };
        let mut rules = Rules::new().field("value", [rule]).label("value", "Value");
        if fixture["nullable"] == true {
            rules = rules.nullable("value");
        }
        let actual = errors(&rules, &fixture["input"]).await;
        let expected = fixture.get("expected_errors").unwrap_or(&fixture["errors"]);
        if actual != *expected {
            failures.push(format!("{fixture}: {actual} != {expected}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[derive(Debug, Deserialize, Serialize, Validate)]
#[validate(anyone)]
struct Endpoint {
    #[serde(alias = "account")]
    #[validate(required, uuid(7), label = "account ID")]
    id: Uuid,
    #[validate(required, ulid)]
    request_id: Ulid,
    #[serde(alias = "ip")]
    #[validate(required, ip)]
    address: IpAddr,
    #[validate(ipv4)]
    ipv4: Option<Ipv4Addr>,
    #[validate(ipv6)]
    ipv6: Option<Ipv6Addr>,
    #[serde(default)]
    #[validate(each(bail, required, uuid(4).message("ID :position must be a v4 UUID.")))]
    ids: Vec<Option<Uuid>>,
}

#[derive(Deserialize, Serialize, Validate)]
#[validate(anyone)]
struct PatternInput {
    #[serde(alias = "product_code")]
    #[validate(bail, required, regex(r"\A[A-Z]{3}-[0-9]{4}\z"), label = "product code")]
    code: String,
    #[validate(not_regex(r"(?i)admin|root").message("The :attribute contains a reserved word."))]
    username: Option<String>,
    #[serde(default)]
    #[validate(
        each(
            required,
            regex(r"\A\p{L}+\z").message("The :attribute at position :position must contain letters."),
        )
        .label("tag")
    )]
    tags: Vec<Option<String>>,
}

#[derive(Deserialize, Serialize, Validate)]
#[validate(anyone)]
struct Batch {
    #[validate]
    endpoints: Vec<Endpoint>,
    #[validate]
    products: Vec<PatternInput>,
}

#[derive(Deserialize, Validate)]
struct DecodedItem {
    #[serde(alias = "code")]
    #[validate(label = "identifier", invalid = "The :attribute could not be parsed.")]
    id: std::net::IpAddr,
    #[validate(each().invalid("Identifier :position could not be parsed."))]
    ids: Vec<std::net::IpAddr>,
}

#[derive(Deserialize, Validate)]
#[validate(anyone)]
struct DecodedBatch {
    #[serde(alias = "entries")]
    #[validate]
    items: Vec<DecodedItem>,
}

fn app() -> Application {
    Application::configure()
        .replace_env(Env::default())
        .with_routing(|routing, _| {
            routing.api(|route: &mut Router| {
                route.post("/endpoints", |Valid(input): Valid<Endpoint>| async { Json(input) });
                route.post("/patterns", |Valid(input): Valid<PatternInput>| async { Json(input) });
                route.post("/batch", |Valid(input): Valid<Batch>| async { Json(input) });
                route.post("/decoded", |Valid(input): Valid<DecodedBatch>| async {
                    let _identifiers = input
                        .items
                        .into_iter()
                        .map(|item| (item.id, item.ids))
                        .collect::<Vec<_>>();
                    "parsed"
                });
            });
        })
        .create()
}

#[tokio::test]
async fn json_and_form_text_decode_into_identifier_and_ip_types() {
    let app = app();
    let response = app
        .post("/api/endpoints")
        .json(json!({"id": V7.to_uppercase(), "request_id": ULID,
            "address": "2001:0DB8:0000:0000:0000:0000:0000:0001", "ipv4": "192.0.2.1",
            "ipv6": "::FFFF:192.0.2.1", "ids": [V4.to_uppercase()]}))
        .await;
    response.assert_ok();
    assert_eq!(
        response.json(),
        json!({"id": V7, "request_id": ULID.to_lowercase(), "address": "2001:db8::1",
        "ipv4": "192.0.2.1", "ipv6": "::ffff:192.0.2.1", "ids": [V4]})
    );

    let response = app
        .post("/api/endpoints")
        .form([
            ("account", V7),
            ("request_id", ULID),
            ("ip", " 127.0.0.1 "),
            ("ipv4", ""),
            ("ipv6", ""),
            ("ids[7]", V4),
        ])
        .await;
    response.assert_ok();
    assert_eq!(response.json()["address"], "127.0.0.1");
    assert_eq!(response.json()["ipv4"], Value::Null);
    assert_eq!(response.json()["ipv6"], Value::Null);
    assert_eq!(response.json()["ids"], json!([V4]));
}

#[tokio::test]
async fn typed_fields_keep_rule_errors_and_collect_failures_across_fields() {
    let app = app();
    let response = app
        .post("/api/endpoints")
        .json(json!({"account": V4,
        "request_id": "8ZZZZZZZZZZZZZZZZZZZZZZZZZ", "ip": "192.168.01.1",
        "ipv4": "::1", "ipv6": "127.0.0.1", "ids": {"7": V7, "9": null}}))
        .await;
    response.assert_status(422);
    assert_eq!(
        response.json()["errors"],
        json!({
            "account": ["The account ID field must be a valid UUID."],
            "request_id": ["The request id field must be a valid ULID."],
            "ip": ["The ip field must be a valid IP address."],
            "ipv4": ["The ipv4 field must be a valid IPv4 address."],
            "ipv6": ["The ipv6 field must be a valid IPv6 address."],
            "ids.7": ["ID 8 must be a v4 UUID."],
            "ids.9": ["The ids.9 field is required."]
        })
    );

    let response = app
        .post("/api/endpoints")
        .json(json!({"id": null,
        "request_id": null, "address": null}))
        .await;
    response.assert_status(422);
    assert_eq!(
        response.json()["errors"],
        json!({"id": ["The account ID field is required."],
        "request_id": ["The request id field is required."], "address": ["The address field is required."]})
    );
}

#[tokio::test]
async fn patterns_validate_json_forms_aliases_nullable_fields_and_sparse_tags() {
    let app = app();
    let response = app
        .post("/api/patterns")
        .json(json!({"code": "ABC-1234",
        "username": null, "tags": ["é", "東京"]}))
        .await;
    response.assert_ok();
    assert_eq!(response.json()["tags"], json!(["é", "東京"]));

    let response = app
        .post("/api/patterns")
        .form([
            ("product_code", " ABC-1234 "),
            ("username", "taylor"),
            ("tags[7]", "rust"),
        ])
        .await;
    response.assert_ok();
    assert_eq!(response.json()["code"], "ABC-1234");

    let response = app
        .post("/api/patterns")
        .form([
            ("product_code", "ABC-12"),
            ("username", "SuperADMIN"),
            ("tags[7]", "12"),
            ("tags[9]", ""),
        ])
        .await;
    response.assert_status(422);
    assert_eq!(
        response.json()["errors"],
        json!({
            "product_code": ["The product code field format is invalid."],
            "username": ["The username contains a reserved word."],
            "tags.7": ["The tag at position 8 must contain letters."],
            "tags.9": ["The tag field is required."]
        })
    );
}

#[tokio::test]
async fn nested_errors_preserve_original_indices_and_independent_rules() {
    let response = app()
        .post("/api/batch")
        .json(json!({
            "endpoints": {"7": {"id": V4, "request_id": ULID, "address": "::1"}},
            "products": {"3": {"product_code": "ABC-1234", "username": "root", "tags": {"9": "42"}},
                "5": {"code": "broken", "username": "safe"}}
        }))
        .await;
    response.assert_status(422);
    assert_eq!(
        response.json()["errors"],
        json!({
            "endpoints.7.id": ["The account ID field must be a valid UUID."],
            "products.3.username": ["The products.3.username contains a reserved word."],
            "products.3.tags.9": ["The tag at position 4 must contain letters."],
            "products.5.code": ["The product code field format is invalid."]
        })
    );
}

#[tokio::test]
async fn serde_errors_after_string_decoding_keep_aliases_and_list_paths_without_format_rules() {
    let response = app()
        .post("/api/decoded")
        .json(json!({"entries": {"7": {
            "code": "bad", "ids": {"9": "invalid", "11": "127.0.0.1"}
        }}}))
        .await;
    response.assert_status(422);
    assert_eq!(
        response.json()["errors"],
        json!({
            "entries.7.code": ["The identifier could not be parsed."],
            "entries.7.ids.9": ["Identifier 8 could not be parsed."]
        })
    );
}

#[tokio::test]
async fn uuid_restrictions_cover_all_versions_variants_nil_and_invalid_configuration() {
    for version in 1..=8 {
        let rules = Rules::new().field("id", [Rule::uuid(version)]);
        for variant in ["8", "9", "a", "b"] {
            let id = format!("550e8400-e29b-{version}1d4-{variant}716-446655440000");
            assert_eq!(errors(&rules, &json!({"id": id.to_uppercase()})).await, json!({}));
        }
        for variant in ["0", "7", "c", "f"] {
            let id = format!("550e8400-e29b-{version}1d4-{variant}716-446655440000");
            assert_eq!(
                errors(&rules, &json!({"id": id})).await,
                json!({"id": ["The id field must be a valid UUID."]})
            );
        }
    }
    assert_eq!(
        errors(
            &Rules::new().field("id", [Rule::uuid(0)]),
            &json!({"id": Uuid::nil().to_string()})
        )
        .await,
        json!({})
    );
    for version in [0, 9, 255] {
        assert_eq!(
            errors(&Rules::new().field("id", [Rule::uuid(version)]), &json!({"id": V4})).await,
            json!({"id": ["The id field must be a valid UUID."]})
        );
    }
    let rules = Rules::new().field("id", [Rule::uuid(None)]);
    for id in [
        Uuid::nil().to_string(),
        Uuid::max().to_string(),
        "550e8400-e29b-f1d4-0716-446655440000".into(),
    ] {
        assert_eq!(errors(&rules, &json!({"id": id})).await, json!({}));
    }
    for id in [
        V4.replace('-', ""),
        format!("{{{V4}}}"),
        format!("urn:uuid:{V4}"),
        format!("{V4}\n"),
    ] {
        assert_ne!(errors(&rules, &json!({"id": id})).await, json!({}));
    }
}

#[test]
fn manual_patterns_return_configuration_errors_instead_of_panicking() {
    for pattern in ["[", "(?=admin)", r"(a)\1"] {
        assert!(Rule::regex(pattern).is_err(), "{pattern}");
        assert!(Rule::not_regex(pattern).is_err(), "{pattern}");
    }
}
