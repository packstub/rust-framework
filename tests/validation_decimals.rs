use laravel::Application;
use laravel::config::Env;
use laravel::http::{Json, Request};
use laravel::routing::Router;
use laravel::testing::MakesHttpRequests;
use laravel::validation::{Number, Rule, Rules, Valid, Validate};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::validation::errors;

fn number(value: &Value) -> Number {
    if let Some(integer) = value.as_i64() {
        return integer.into();
    }
    value.as_f64().unwrap().into()
}

#[tokio::test]
async fn decimal_places_and_exact_multiples_match_classic_and_explicit_json_policy() {
    let fixtures: Vec<Value> = serde_json::from_str(include_str!("fixtures/validation-decimals.json")).unwrap();
    let mut failures = Vec::new();
    for fixture in fixtures {
        let args = fixture["args"].as_array().unwrap();
        let name = fixture["rule"].as_str().unwrap();
        let rule = match (name, args.as_slice()) {
            ("decimal", [places]) => Rule::decimal(places.as_u64().unwrap() as usize),
            ("decimal", [min, max]) => {
                Rule::decimal_between(min.as_u64().unwrap() as usize, max.as_u64().unwrap() as usize)
            }
            ("multiple_of", [divisor]) => Rule::multiple_of(number(divisor)),
            _ => unreachable!(),
        };
        let mut rules = Rules::new().field("amount", [rule]).label("amount", "Amount");
        if fixture["nullable"] == true {
            rules = rules.nullable("amount");
        }
        let actual = errors(rules, fixture["input"].clone()).await;
        let expected = fixture.get("expected_errors").unwrap_or(&fixture["errors"]);
        if actual != *expected {
            failures.push(format!("{name} {args:?} {}: {actual} != {expected}", fixture["input"]));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[derive(Debug, Deserialize, Serialize, Validate)]
#[validate(anyone)]
struct Product {
    #[serde(alias = "cost")]
    #[validate(bail, required, decimal(2), min_value(0), label = "unit price")]
    price: String,
    #[validate(required, multiple_of(12), label = "pack quantity")]
    quantity: u32,
    #[validate(decimal(2, 4))]
    measurement: Option<String>,
    #[validate(multiple_of(0.01))]
    amount: Option<String>,
    #[serde(default)]
    #[validate(each(
        bail,
        decimal(2).message("Price :position needs :decimal decimal places."),
    ))]
    prices: Vec<Option<String>>,
    #[serde(default)]
    #[validate(
        each(multiple_of(0.05).message("Increment :position must be a multiple of :value.")).label("increment")
    )]
    increments: Vec<Option<f64>>,
}

#[derive(Deserialize, Serialize, Validate)]
#[validate(anyone)]
struct Catalog {
    #[validate]
    products: Vec<Product>,
}

#[derive(Deserialize, Serialize, Validate)]
#[validate(anyone)]
struct FloatPrice {
    #[validate(required, decimal(2))]
    price: f64,
}

#[tokio::test]
async fn decimal_fields_preserve_numeric_json_without_binary_float_conversion() {
    use laravel::numeric::Decimal;

    #[derive(Deserialize, Serialize, Validate)]
    #[validate(anyone)]
    struct Payment {
        #[validate(required, decimal(2))]
        amount: Decimal,
        #[validate(decimal(2))]
        discount: Option<Decimal>,
        parts: Vec<Decimal>,
    }

    let app = Application::configure()
        .replace_env(Env::default())
        .with_routing(|routing, _| {
            routing.api(|route: &mut Router| {
                route.post("/payment", |Valid(payment): Valid<Payment>| async { Json(payment) });
            });
        })
        .create();
    let response = app
        .post("/api/payment")
        .header("content-type", "application/json")
        .body(r#"{"amount":19.99,"discount":0.29,"parts":[0.1,12.00,1234567890.1234567890123456789]}"#)
        .await;
    response.assert_ok();
    assert_eq!(
        response.json(),
        json!({"amount":"19.99","discount":"0.29","parts":["0.1","12.00","1234567890.1234567890123456789"]})
    );
}

fn app() -> Application {
    Application::configure()
        .replace_env(Env::default())
        .with_routing(|routing, _| {
            routing.api(|route: &mut Router| {
                route.post("/products", |Valid(input): Valid<Product>| async { Json(input) });
                route.post("/catalog", |Valid(input): Valid<Catalog>| async { Json(input) });
                route.post("/float-price", |Valid(input): Valid<FloatPrice>| async { Json(input) });
            });
        })
        .create()
}

#[tokio::test]
async fn json_strings_and_forms_preserve_decimal_prices_and_nullable_entries() {
    let app = app();
    let response = app
        .post("/api/products")
        .json(json!({"price": "12.00", "quantity": 24,
        "measurement": "1.2340", "amount": "12.5", "prices": [null, "12.50", "0.00"],
        "increments": [null, 0.75, 0.9]}))
        .await;
    response.assert_ok();
    assert_eq!(response.json()["price"], "12.00");
    assert_eq!(response.json()["measurement"], "1.2340");
    assert_eq!(response.json()["prices"], json!([null, "12.50", "0.00"]));

    let response = app
        .post("/api/products")
        .form([
            ("cost", " 12.50 "),
            ("quantity", "12"),
            ("measurement", ""),
            ("amount", " "),
            ("prices[7]", "0001.00"),
            ("prices[9]", ""),
            ("increments[2]", "0.75"),
            ("increments[5]", ""),
        ])
        .await;
    response.assert_ok();
    assert_eq!(response.json()["price"], "12.50");
    assert_eq!(response.json()["quantity"], 12);
    assert_eq!(response.json()["measurement"], Value::Null);
    assert_eq!(response.json()["amount"], Value::Null);
    assert_eq!(response.json()["prices"], json!(["0001.00", null]));
    assert_eq!(response.json()["increments"], json!([0.75, null]));
}

#[tokio::test]
async fn rules_inspect_submitted_places_before_float_decoding_and_json_number_normalization() {
    let app = app();
    let response = app.post("/api/float-price").form([("price", "12.00")]).await;
    response.assert_ok();
    assert_eq!(response.json()["price"], 12.0);
    let response = app.post("/api/float-price").json(json!({"price": "12.00"})).await;
    response.assert_ok();
    for input in [json!({"price": 12}), json!({"price": 12.0}), json!({"price": "12.0"})] {
        let response = app.post("/api/float-price").json(&input).await;
        response.assert_status(422);
        assert_eq!(
            response.json()["errors"],
            json!({"price": ["The price field must have 2 decimal places."]})
        );
    }
    let response = app
        .post("/api/products")
        .json(json!({"price": 12.25, "quantity": 12}))
        .await;
    response.assert_status(422);
    assert_eq!(
        response.json()["errors"],
        json!({"price": ["The unit price field must be a string."]})
    );
    for (body, valid) in [
        (r#"{"price":12.00}"#, true),
        (r#"{"price":"12.00"}"#, true),
        (r#"{"price":12.0}"#, false),
        (r#"{"price":12.000}"#, false),
    ] {
        let mut request = Request::from_http(
            http::Request::post("/")
                .header("content-type", "application/json")
                .body(laravel::axum::body::Body::from(body))
                .unwrap(),
        );
        request.load_input().await.unwrap();
        assert_eq!(request.validate::<FloatPrice>().await.is_ok(), valid, "{body}");
    }
}

#[tokio::test]
async fn messages_keep_aliases_sparse_nested_keys_and_independent_decimal_and_multiple_failures() {
    let response = app()
        .post("/api/catalog")
        .form([
            ("products[7][cost]", "12.5"),
            ("products[7][quantity]", "13"),
            ("products[7][measurement]", "1.2"),
            ("products[7][amount]", "12.345"),
            ("products[7][prices][3]", "12.500"),
            ("products[7][increments][5]", "0.76"),
        ])
        .await;
    response.assert_status(422);
    response.assert_nothing_reported();
    assert_eq!(
        response.json()["errors"],
        json!({
            "products.7.cost": ["The unit price field must have 2 decimal places."],
            "products.7.quantity": ["The pack quantity field must be a multiple of 12."],
        "products.7.measurement": ["The products.7.measurement field must have 2-4 decimal places."],
        "products.7.amount": ["The products.7.amount field must be a multiple of 0.01."],
            "products.7.prices.3": ["Price 8 needs 2 decimal places."],
            "products.7.increments.5": ["Increment 8 must be a multiple of 0.05."]
        })
    );
    let response = app()
        .post("/api/products")
        .json(json!({"price": null, "quantity": null}))
        .await;
    response.assert_status(422);
    assert_eq!(
        response.json()["errors"],
        json!({
            "price": ["The unit price field is required."], "quantity": ["The pack quantity field is required."]
        })
    );
}

#[tokio::test]
async fn exact_divisibility_agrees_with_independent_scaled_integer_arithmetic() {
    for (divisor, coefficient, scale) in [
        (0.01, 1i128, 2u32),
        (0.03, 3, 2),
        (0.125, 125, 3),
        (0.2, 2, 1),
        (0.25, 25, 2),
        (2.0, 2, 0),
        (12.0, 12, 0),
        (-0.5, -5, 1),
    ] {
        for input_scale in 0..=3u32 {
            for input_coefficient in -27..=27i128 {
                let factor = 10i128.pow(input_scale);
                let absolute = input_coefficient.abs();
                let sign = if input_coefficient < 0 { "-" } else { "" };
                let input = if input_scale == 0 {
                    input_coefficient.to_string()
                } else {
                    format!(
                        "{sign}{}.{:0width$}",
                        absolute / factor,
                        absolute % factor,
                        width = input_scale as usize
                    )
                };
                let expected = (input_coefficient * 10i128.pow(scale)) % (coefficient * factor) == 0;
                let actual = errors(
                    Rules::new().field("value", [Rule::multiple_of(divisor)]),
                    json!({"value": input}),
                )
                .await;
                assert_eq!(actual == json!({}), expected, "{input} multiple_of {divisor}: {actual}");
            }
        }
    }
}

#[tokio::test]
async fn divisibility_preserves_large_numbers_tiny_fractions_scientific_notation_and_signs() {
    for (value, divisor, valid) in [
        ("9007199254740993", 3.0, true),
        ("9007199254740992", 3.0, false),
        ("12.5000000000000000000000000000001", 0.01, false),
        ("12.5000000000000000000000000000000", 0.01, true),
        ("1e300", 3.0, false),
        ("9e300", 3.0, true),
        ("0e9223372036854775807", 3.0, true),
        ("1e-9223372036854775808", f64::MIN_POSITIVE, false),
        ("0.9", 0.3, true),
        ("10.5", -0.3, true),
        ("-10.5", 0.3, true),
        ("1e-3", 0.0001, true),
        ("1e-3", 0.03, false),
    ] {
        assert_eq!(
            errors(
                Rules::new().field("value", [Rule::multiple_of(divisor)]),
                json!({"value": value})
            )
            .await
                == json!({}),
            valid,
            "{value} multiple_of {divisor}"
        );
    }
    let max = u128::MAX;
    let rules = Rules::new().field("value", [Rule::multiple_of(max)]);
    assert_eq!(errors(rules, json!({"value": max.to_string()})).await, json!({}));
    assert_ne!(
        errors(
            Rules::new().field("value", [Rule::multiple_of(max)]),
            json!({"value": (max - 1).to_string()})
        )
        .await,
        json!({})
    );
}

#[tokio::test]
async fn invalid_parameters_and_values_use_rule_keys() {
    for divisor in [0.0, -0.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        for value in [json!(0), json!(12), json!("12.50"), json!(false)] {
            let rules = Rules::new().field(
                "value",
                [Rule::multiple_of(divisor).message("Invalid increment :value.")],
            );
            assert_eq!(
                errors(rules, json!({"value": value})).await,
                json!({"value": [format!("Invalid increment {divisor}.")]})
            );
        }
    }
    let rules = Rules::new().field("value", [Rule::decimal_between(4, 2)]);
    assert_eq!(
        errors(rules, json!({"value": "12.50"})).await,
        json!({"value": ["The value field must have 4-2 decimal places."]})
    );
    let rules = Rules::new().field("value", [Rule::decimal_between(2, 2)]);
    assert_eq!(
        errors(rules, json!({"value": "12.5"})).await,
        json!({"value": ["The value field must have 2-2 decimal places."]})
    );
    for (rule, message) in [
        (Rule::decimal(2), "Bad places."),
        (Rule::multiple_of(0.01), "Bad step."),
    ] {
        let rules = Rules::new().field("value", [rule.message(message)]);
        let failures = errors(rules, json!({"value": "text"})).await;
        assert_eq!(failures, json!({"value": [message]}));
    }
}

#[tokio::test]
async fn serde_untagged_tagged_and_flatten_deserialize_numeric_fields_without_arbitrary_precision() {
    #[derive(Debug, PartialEq, Deserialize, Serialize)]
    #[serde(untagged)]
    enum IdOrLabel {
        Number(u64),
        Text(String),
    }

    #[derive(Debug, PartialEq, Deserialize, Serialize)]
    #[serde(tag = "type")]
    enum Event {
        Delta { index: u64 },
    }

    #[derive(Debug, PartialEq, Deserialize, Serialize)]
    struct Pagination {
        page: u64,
        offset: i64,
        weight: f64,
    }

    #[derive(Debug, PartialEq, Deserialize, Serialize)]
    struct FlattenedRequest {
        name: String,
        #[serde(flatten)]
        pagination: Pagination,
    }

    assert_eq!(
        serde_json::from_str::<IdOrLabel>(r#""4096""#).unwrap(),
        IdOrLabel::Text("4096".to_owned())
    );
    assert_eq!(
        serde_json::from_str::<IdOrLabel>("4096").unwrap(),
        IdOrLabel::Number(4096)
    );
    assert_eq!(
        serde_json::from_str::<Event>(r#"{"type":"Delta","index":0}"#).unwrap(),
        Event::Delta { index: 0 }
    );
    assert_eq!(
        serde_json::from_str::<FlattenedRequest>(r#"{"name":"feed","page":2,"offset":-5,"weight":1.5}"#).unwrap(),
        FlattenedRequest {
            name: "feed".to_owned(),
            pagination: Pagination {
                page: 2,
                offset: -5,
                weight: 1.5,
            },
        }
    );

    #[derive(Debug, Deserialize, Serialize)]
    struct Envelope {
        id: IdOrLabel,
        event: Event,
        #[serde(flatten)]
        pagination: Pagination,
    }

    let app = Application::configure()
        .replace_env(Env::default())
        .with_routing(|routing, _| {
            routing.api(|route: &mut Router| {
                route.post(
                    "/envelope",
                    |laravel::axum::Json(body): laravel::axum::Json<Envelope>| async { Json(body) },
                );
            });
        })
        .create();

    let response = app
        .post("/api/envelope")
        .header("content-type", "application/json")
        .body(r#"{"id":"4096","event":{"type":"Delta","index":0},"page":3,"offset":-2,"weight":0.5}"#)
        .await;
    response.assert_ok();
    assert_eq!(
        response.json(),
        json!({
            "id": "4096",
            "event": { "type": "Delta", "index": 0 },
            "page": 3,
            "offset": -2,
            "weight": 0.5,
        })
    );
}

#[tokio::test]
async fn decimal_exact_precision_survives_default_input_middleware_and_validation_rules() {
    use laravel::numeric::Decimal;

    #[derive(Debug, Deserialize, Serialize, Validate)]
    #[validate(anyone)]
    struct LedgerEntry {
        note: Option<String>,
        #[validate(required, decimal(10), min_value(0), confirmed)]
        amount: Decimal,
        #[validate(multiple_of(0.1))]
        step: Decimal,
        #[validate(required_if(counter, 170_141_183_460_469_231_731_687_303_715_884_105_727_i128))]
        reason: Option<String>,
        counter: i128,
    }

    let app = Application::configure()
        .replace_env(Env::default())
        .with_routing(|routing, _| {
            routing.api(|route: &mut Router| {
                route.post("/ledger", |Valid(entry): Valid<LedgerEntry>| async { Json(entry) });
                route.post("/raw-json", |request: Request| async move {
                    let entry: LedgerEntry = request.json()?;
                    Ok::<_, laravel::Error>(Json(entry))
                });
            });
        })
        .create();

    let payload = r#"{
        "note": "   ",
        "amount": 12345678901234567890.1234567890,
        "amount_confirmation": 12345678901234567890.1234567890,
        "step": 0.1,
        "counter": 170141183460469231731687303715884105727,
        "reason": "  reconciled  "
    }"#;

    for path in ["/api/ledger", "/api/raw-json"] {
        let response = app
            .post(path)
            .header("content-type", "application/json")
            .body(payload)
            .await;
        response.assert_ok();
        let body: LedgerEntry = serde_json::from_str(&response.text()).unwrap();
        assert_eq!(body.note, None);
        assert_eq!(body.amount.to_string(), "12345678901234567890.1234567890");
        assert_eq!(body.step.to_string(), "0.1");
        assert_eq!(body.reason.as_deref(), Some("reconciled"));
        assert_eq!(body.counter, i128::MAX);
    }

    let missing_reason = r#"{
        "amount": 12345678901234567890.1234567890,
        "amount_confirmation": 12345678901234567890.1234567890,
        "step": 0.1,
        "counter": 170141183460469231731687303715884105727
    }"#;
    app.post("/api/ledger")
        .header("content-type", "application/json")
        .body(missing_reason)
        .await
        .assert_status(422);

    let bad_confirm = r#"{
        "amount": 12345678901234567890.1234567890,
        "amount_confirmation": 12345678901234567890.1234567891,
        "step": 0.1,
        "counter": 0
    }"#;
    app.post("/api/ledger")
        .header("content-type", "application/json")
        .body(bad_confirm)
        .await
        .assert_status(422);
}
