use laravel::validation::{Rule, Rules};
use serde_json::{Value, json};

fn fixture_rule(name: &str, args: &Value) -> Rule {
    let reference = || args[0].as_str().unwrap().to_owned();
    let values = || {
        args.as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    match name {
        "filled" => Rule::filled(),
        "present" => Rule::present(),
        "missing" => Rule::missing(),
        "prohibited" => Rule::prohibited(),
        "accepted" => Rule::accepted(),
        "declined" => Rule::declined(),
        "ascii" => Rule::ascii(),
        "alpha" => Rule::alpha(),
        "alpha_dash" => Rule::alpha_dash(),
        "alpha_num" => Rule::alpha_num(),
        "lowercase" => Rule::lowercase(),
        "uppercase" => Rule::uppercase(),
        "hex_color" => Rule::hex_color(),
        "ip" => Rule::ip(),
        "ipv4" => Rule::ipv4(),
        "ipv6" => Rule::ipv6(),
        "mac_address" => Rule::mac_address(),
        "json" => Rule::json(),
        "uuid" => Rule::uuid(None),
        "ulid" => Rule::ulid(),
        "base64" => Rule::base64(),
        "min_length" => Rule::min_length(args[0].as_u64().unwrap() as usize),
        "digits" => Rule::digits(args[0].as_u64().unwrap() as usize),
        "min_digits" => Rule::min_digits(args[0].as_u64().unwrap() as usize),
        "max_digits" => Rule::max_digits(args[0].as_u64().unwrap() as usize),
        "accepted_if" => Rule::accepted_if(reference(), args[1].clone()),
        "declined_if" => Rule::declined_if(reference(), args[1].clone()),
        "present_if" => Rule::present_if(reference(), args[1].clone()),
        "present_unless" => Rule::present_unless(reference(), args[1].clone()),
        "missing_if" => Rule::missing_if(reference(), args[1].clone()),
        "missing_unless" => Rule::missing_unless(reference(), args[1].clone()),
        "required_unless" => Rule::required_unless(reference(), args[1].clone()),
        "prohibited_unless" => Rule::prohibited_unless(reference(), args[1].clone()),
        "required_if_accepted" => Rule::required_if_accepted(reference()),
        "required_if_declined" => Rule::required_if_declined(reference()),
        "prohibited_if_accepted" => Rule::prohibited_if_accepted(reference()),
        "prohibited_if_declined" => Rule::prohibited_if_declined(reference()),
        "same" => Rule::same(reference()),
        "different" => Rule::different(reference()),
        "required_with_all" => Rule::required_with_all(values()),
        "required_without" => Rule::required_without(values()),
        "required_without_all" => Rule::required_without_all(values()),
        "present_with" => Rule::present_with(values()),
        "present_with_all" => Rule::present_with_all(values()),
        "missing_with" => Rule::missing_with(values()),
        "missing_with_all" => Rule::missing_with_all(values()),
        "prohibits" => Rule::prohibits(values()),
        "starts_with" => Rule::starts_with(values()),
        "ends_with" => Rule::ends_with(values()),
        "doesnt_start_with" => Rule::doesnt_start_with(values()),
        "doesnt_end_with" => Rule::doesnt_end_with(values()),
        "one_of" => Rule::one_of(values()),
        "not_one_of" => Rule::not_one_of(values()),
        "digits_between" => {
            Rule::digits_between(args[0].as_u64().unwrap() as usize, args[1].as_u64().unwrap() as usize)
        }
        "required" => Rule::required(),
        "string" => Rule::string(),
        "confirmed" => Rule::confirmed(),
        "max_length" => Rule::max_length(args[0].as_u64().unwrap() as usize),
        "required_if" => Rule::required_if(reference(), args[1].clone()),
        "prohibited_if" => Rule::prohibited_if(reference(), args[1].clone()),
        "required_with" => Rule::required_with(values()),
        _ => panic!("unknown fixture rule {name}"),
    }
}

#[tokio::test]
async fn catalog_rules_and_default_messages_match_classic() {
    let fixtures: Vec<Value> = serde_json::from_str(include_str!("fixtures/validation-catalog.json")).unwrap();
    let mut failures = Vec::new();
    for fixture in fixtures {
        let name = fixture["rule"].as_str().unwrap();
        let mut rules = Rules::new();
        if matches!(name, "min_length" | "max_length") {
            rules = rules.field("test_value", [Rule::string()]);
        }
        rules = rules.field("test_value", [fixture_rule(name, &fixture["args"])]);
        if fixture["nullable"] == true {
            rules = rules.nullable("test_value");
        }
        for (name, label) in fixture["labels"].as_object().unwrap() {
            rules = rules.label(name, label.as_str().unwrap());
        }
        let errors = match rules.validate(fixture["input"].as_object().unwrap()).await {
            Ok(()) => json!({}),
            Err(error) => serde_json::to_value(error.invalid()).unwrap(),
        };
        let expected = fixture.get("expected_errors").unwrap_or(&fixture["errors"]);
        if errors != *expected {
            failures.push(format!("{}: actual {} expected {}", fixture["name"], errors, expected));
        }
    }
    assert!(
        failures.is_empty(),
        "{} mismatches:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

use laravel::Application;
use laravel::config::Env;
use laravel::http::Json;
use laravel::routing::Router;
use laravel::testing::MakesHttpRequests;
use laravel::validation::{Valid, Validate};
use serde::{Deserialize, Serialize};

use crate::support::Invalid;

#[derive(Debug, Deserialize, Serialize, Validate)]
#[validate(anyone)]
struct Signup {
    #[validate(required, ascii, alpha_dash, lowercase, min_length(3), max_length(20))]
    username: String,
    #[validate(accepted, label = "terms of service")]
    terms: bool,
    #[validate(declined)]
    marketing: bool,
    #[validate(one_of(["ship", "pickup"]))]
    delivery: String,
    #[validate(required_unless(delivery, "pickup"), starts_with("Street ", "Road "))]
    address: Option<String>,
    #[validate(
        present,
        each(
            bail,
            ascii.message("Tag :position must be ASCII."),
            alpha_num,
            min_length(2),
        )
    )]
    tags: Option<Vec<String>>,
    #[validate(missing)]
    admin: Option<Value>,
}

fn app() -> Application {
    Application::configure()
        .replace_env(Env::default())
        .with_routing(|routing, _| {
            routing.api(|route: &mut Router| {
                route.post("/signup", |Valid(input): Valid<Signup>| async { Json(input) });
                route.post("/shipments", |Valid(input): Valid<Shipments>| async { Json(input) });
            });
        })
        .create()
}

#[tokio::test]
async fn signup_rules_validate_json_and_form_input() {
    let app = app();
    app.post("/api/signup")
        .json(json!({"username":"taylor", "terms":true, "marketing":false, "delivery":"ship", "address":"Street 1", "tags":["rust"]}))
        .await.assert_ok();
    let response = app
        .post("/api/signup")
        .form([
            ("username", "taylor"),
            ("terms", "on"),
            ("marketing", "off"),
            ("delivery", "pickup"),
            ("tags[7]", "rust"),
        ])
        .await;
    response.assert_ok();
    assert_eq!(response.json()["terms"], true);
    assert_eq!(response.json()["marketing"], false);
    assert_eq!(response.json()["tags"], json!(["rust"]));

    let response = app.post("/api/signup")
        .json(json!({"username":"ab", "terms":false, "marketing":true, "delivery":"ship", "tags":{"7":"é", "2":"a"}, "admin":null}))
        .await;
    response.assert_status(422);
    response.assert_nothing_reported();
    assert_eq!(
        response.json()["errors"],
        json!({
            "username":["The username field must be at least 3 characters."],
            "terms":["The terms of service field must be accepted."],
            "marketing":["The marketing field must be declined."],
            "address":["The address field is required unless delivery is in pickup."],
            "tags.7":["Tag 8 must be ASCII."],
            "tags.2":["The tags.2 field must be at least 2 characters."],
            "admin":["The admin field must be missing."]
        })
    );
}

#[derive(Debug, Deserialize, Serialize, Validate)]
struct Shipment {
    #[serde(rename = "delivery", alias = "method")]
    #[validate(label = "delivery method", one_of(["ship", "pickup"]))]
    mode: String,
    #[validate(required_if_accepted(insured), digits_between(2, 4))]
    insurance_code: Option<String>,
    insured: Option<bool>,
    #[validate(required_unless(mode, "pickup"), label = "shipping address")]
    address: Option<String>,
    #[validate(present_with(mode))]
    instructions: Option<String>,
    #[validate(missing_with(instructions))]
    internal_note: Option<Value>,
    #[validate(same(address))]
    repeated_address: Option<String>,
}

#[derive(Debug, Deserialize, Serialize, Validate)]
#[validate(anyone)]
struct Shipments {
    #[validate]
    shipments: Vec<Shipment>,
}

#[tokio::test]
async fn references_resolve_aliases_in_each_sparse_entry_and_use_labels() {
    let response = app()
        .post("/api/shipments")
        .json(json!({"shipments":{
            "7":{"method":"ship", "insured":true, "instructions":null, "internal_note":null},
            "2":{"delivery":"pickup", "instructions":null},
            "9":{"delivery":"ship", "address":"here", "instructions":"call", "repeated_address":"elsewhere"}
        }}))
        .await;
    response.assert_status(422);
    assert_eq!(
        response.json()["errors"],
        json!({
            "shipments.7.insurance_code":["The shipments.7.insurance_code field is required when shipments.7.insured is accepted."],
            "shipments.7.address":["The shipping address field is required unless delivery method is in pickup."],
            "shipments.7.internal_note":["The shipments.7.internal_note field must be missing when shipments.7.instructions is present."],
            "shipments.9.repeated_address":["The shipments.9.repeated_address field must match shipping address."]
        })
    );
}

#[derive(Deserialize, Validate)]
struct Catalog {
    other: Option<Value>,
    #[validate(filled.message("Custom :attribute."))]
    filled: Option<Value>,
    #[validate(present.message("Custom :attribute."))]
    present: Option<Value>,
    #[validate(missing.message("Custom :attribute."))]
    missing: Option<Value>,
    #[validate(prohibited.message("Custom :attribute."))]
    prohibited: Option<Value>,
    #[validate(accepted.message("Custom :attribute."))]
    accepted: Option<Value>,
    #[validate(declined.message("Custom :attribute."))]
    declined: Option<Value>,
    #[validate(ascii.message("Custom :attribute."))]
    ascii: Option<Value>,
    #[validate(alpha.message("Custom :attribute."))]
    alpha: Option<Value>,
    #[validate(alpha_dash.message("Custom :attribute."))]
    alpha_dash: Option<Value>,
    #[validate(alpha_num.message("Custom :attribute."))]
    alpha_num: Option<Value>,
    #[validate(lowercase.message("Custom :attribute."))]
    lowercase: Option<Value>,
    #[validate(uppercase.message("Custom :attribute."))]
    uppercase: Option<Value>,
    #[validate(hex_color.message("Custom :attribute."))]
    hex_color: Option<Value>,
    #[validate(ip.message("Custom :attribute."))]
    ip: Option<Value>,
    #[validate(ipv4.message("Custom :attribute."))]
    ipv4: Option<Value>,
    #[validate(ipv6.message("Custom :attribute."))]
    ipv6: Option<Value>,
    #[validate(mac_address.message("Custom :attribute."))]
    mac_address: Option<Value>,
    #[validate(json.message("Custom :attribute."))]
    json: Option<Value>,
    #[validate(uuid.message("Custom :attribute."))]
    uuid: Option<Value>,
    #[validate(ulid.message("Custom :attribute."))]
    ulid: Option<Value>,
    #[validate(base64.message("Custom :attribute."))]
    base64: Option<Value>,
    #[validate(min_length(3).message("Custom :attribute."))]
    min_length: Option<Value>,
    #[validate(digits(3).message("Custom :attribute."))]
    digits: Option<Value>,
    #[validate(min_digits(3).message("Custom :attribute."))]
    min_digits: Option<Value>,
    #[validate(max_digits(3).message("Custom :attribute."))]
    max_digits: Option<Value>,
    #[validate(accepted_if(other, "value").message("Custom :attribute."))]
    accepted_if: Option<Value>,
    #[validate(declined_if(other, "value").message("Custom :attribute."))]
    declined_if: Option<Value>,
    #[validate(present_if(other, "value").message("Custom :attribute."))]
    present_if: Option<Value>,
    #[validate(present_unless(other, "value").message("Custom :attribute."))]
    present_unless: Option<Value>,
    #[validate(missing_if(other, "value").message("Custom :attribute."))]
    missing_if: Option<Value>,
    #[validate(missing_unless(other, "value").message("Custom :attribute."))]
    missing_unless: Option<Value>,
    #[validate(required_unless(other, "value").message("Custom :attribute."))]
    required_unless: Option<Value>,
    #[validate(prohibited_unless(other, "value").message("Custom :attribute."))]
    prohibited_unless: Option<Value>,
    #[validate(required_if_accepted(other).message("Custom :attribute."))]
    required_if_accepted: Option<Value>,
    #[validate(required_if_declined(other).message("Custom :attribute."))]
    required_if_declined: Option<Value>,
    #[validate(prohibited_if_accepted(other).message("Custom :attribute."))]
    prohibited_if_accepted: Option<Value>,
    #[validate(prohibited_if_declined(other).message("Custom :attribute."))]
    prohibited_if_declined: Option<Value>,
    #[validate(same(other).message("Custom :attribute."))]
    same: Option<Value>,
    #[validate(different(other).message("Custom :attribute."))]
    different: Option<Value>,
    #[validate(required_with_all(other).message("Custom :attribute."))]
    required_with_all: Option<Value>,
    #[validate(required_without(other).message("Custom :attribute."))]
    required_without: Option<Value>,
    #[validate(required_without_all(other).message("Custom :attribute."))]
    required_without_all: Option<Value>,
    #[validate(present_with(other).message("Custom :attribute."))]
    present_with: Option<Value>,
    #[validate(present_with_all(other).message("Custom :attribute."))]
    present_with_all: Option<Value>,
    #[validate(missing_with(other).message("Custom :attribute."))]
    missing_with: Option<Value>,
    #[validate(missing_with_all(other).message("Custom :attribute."))]
    missing_with_all: Option<Value>,
    #[validate(prohibits(other).message("Custom :attribute."))]
    prohibits: Option<Value>,
    #[validate(starts_with("other").message("Custom :attribute."))]
    starts_with: Option<Value>,
    #[validate(ends_with("other").message("Custom :attribute."))]
    ends_with: Option<Value>,
    #[validate(doesnt_start_with("other").message("Custom :attribute."))]
    doesnt_start_with: Option<Value>,
    #[validate(doesnt_end_with("other").message("Custom :attribute."))]
    doesnt_end_with: Option<Value>,
    #[validate(one_of(["other"]).message("Custom :attribute."))]
    one_of: Option<Value>,
    #[validate(not_one_of(["other"]).message("Custom :attribute."))]
    not_one_of: Option<Value>,
    #[validate(digits_between(2, 4).message("Custom :attribute."))]
    digits_between: Option<Value>,
}

#[tokio::test]
async fn choice_messages_use_the_renamed_rule_keys() {
    let input = json!({"one_of": "unknown", "not_one_of": "other"});
    let error = Catalog::declared_rules()
        .validate(input.as_object().unwrap())
        .await
        .unwrap_err();
    let invalid = error.invalid();
    assert_eq!(invalid.errors()["one_of"], ["Custom one of."]);
    assert_eq!(invalid.errors()["not_one_of"], ["Custom not one of."]);
}
