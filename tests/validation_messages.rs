use laravel::Application;
use laravel::config::{Env, session::Driver};
use laravel::crypt::{Cipher, Encrypter};
use laravel::http::{Json, Request};
use laravel::routing::Router;
use laravel::testing::MakesHttpRequests;
use laravel::validation::{Field, Message, Rule, RuleError, Rules, Valid, Validate, ValidationError, ValidationRule};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::support::Invalid;

#[derive(Debug, Deserialize, Serialize, Validate)]
#[validate(anyone)]
struct Input {
    #[serde(alias = "email")]
    #[validate(
        required.message("Please enter your :attribute."),
        max_length(2).message("Your :attribute allows :max characters."),
        label = "email address",
    )]
    name: String,
    #[validate(
        max_items(1).message("Choose at most :max :attribute."),
        label = "tag list",
        invalid = "Send a :attribute.",
        each(
            required.message("Tag #:position cannot be blank."),
            max_length(2).message(":Attribute #:position allows :max characters."),
        )
        .label("tag")
    )]
    tags: Option<Vec<Option<String>>>,
    #[validate(label = "age in years", invalid = "Enter a whole :attribute.")]
    age: Option<u8>,
    #[validate(label = "delivery method")]
    delivery: Option<String>,
    #[validate(required_if(delivery, "ship"), label = "shipping address")]
    address: Option<String>,
    #[validate(required_with(delivery, address), label = "contact number")]
    contact: Option<String>,
}

#[derive(Debug, Deserialize, Serialize, Validate)]
struct Child {
    #[serde(alias = "nickname")]
    #[validate(
        required.message(":Attribute #:position is required."),
        label = "display name",
    )]
    name: String,
    #[validate(label = "item count")]
    quantity: u8,
    #[serde(alias = "kind")]
    #[validate(label = "shipping mode")]
    mode: Option<String>,
    #[validate(required_if(mode, "ship"), label = "street address")]
    street: Option<String>,
    #[validate(each(required.message("Tag #:position is required.")))]
    tags: Option<Vec<String>>,
}

#[derive(Debug, Deserialize, Serialize, Validate)]
#[validate(anyone)]
struct Parent {
    #[serde(alias = "members")]
    #[validate]
    children: Option<Vec<Child>>,
    #[serde(alias = "home")]
    #[validate]
    child: Option<Child>,
}

fn app() -> Application {
    Application::configure()
        .replace_env(Env::default())
        .with_config(|config, _| {
            config.app.key = Some(Encrypter::generate_key(Cipher::Aes256Cbc));
            config.session.driver = Driver::Memory;
        })
        .with_routing(|routing, _| {
            routing.api(|route: &mut Router| {
                route.post("/messages", |Valid(input): Valid<Input>| async { Json(input) });
                route.post("/children", |Valid(input): Valid<Parent>| async { Json(input) });
            });
            routing.web(|route: &mut Router| {
                route.post("/messages", |Valid(input): Valid<Input>| async { Json(input) });
            });
        })
        .create()
}

#[tokio::test]
async fn collection_and_entry_messages_have_independent_scopes() {
    let response = app()
        .post("/api/messages")
        .json(json!({"email": "abc", "tags": ["", "long"], "age": "bad"}))
        .await;
    response.assert_status(422).assert_nothing_reported();
    assert_eq!(
        response.json()["errors"],
        json!({
            "email": ["Your email address allows 2 characters."],
            "tags": ["Choose at most 1 tag list."],
            "tags.0": ["Tag #1 cannot be blank."],
            "tags.1": ["Tag #2 allows 2 characters."],
            "age": ["Enter a whole age in years."]
        })
    );
}

#[tokio::test]
async fn labels_apply_to_default_messages_and_conditional_references() {
    let response = app()
        .post("/api/messages")
        .json(json!({"name": "ok", "delivery": "ship"}))
        .await;
    assert_eq!(
        response.json()["errors"],
        json!({
            "address": ["The shipping address field is required when delivery method is ship."],
            "contact": ["The contact number field is required when delivery method / shipping address is present."]
        })
    );
    let response = app()
        .post("/api/messages")
        .json(json!({"name": "ok", "tags": "bad", "age": 256}))
        .await;
    assert_eq!(
        response.json()["errors"],
        json!({
            "tags": ["Send a tag list."], "age": ["Enter a whole age in years."]
        })
    );
}

#[tokio::test]
async fn unlabeled_camel_case_paths_read_as_words() {
    struct Custom;
    impl ValidationRule for Custom {
        async fn validate(&self, field: &Field<'_>) -> Result<(), RuleError> {
            Err(RuleError::invalid(format!("Check {}.", field.label())))
        }
    }
    let rules = Rules::new()
        .field("lastName", [Rule::required_unless("firstName", "tAylor")])
        .field("items.0.unitPrice", [Rule::custom(Custom)]);
    let errors = rules
        .validate(
            json!({"firstName": "dAyle", "lastName": "", "items": [{"unitPrice": 1}]})
                .as_object()
                .unwrap(),
        )
        .await
        .unwrap_err()
        .invalid()
        .clone();
    assert_eq!(
        serde_json::to_value(errors).unwrap(),
        json!({
            "lastName": ["The last name field is required unless first name is in tAylor."],
            "items.0.unitPrice": ["Check items.0.unitPrice."]
        })
    );
}

#[tokio::test]
async fn child_labels_follow_aliases_and_original_sparse_form_keys() {
    let response = app()
        .post("/api/children")
        .form([
            ("members[7][nickname]", ""),
            ("members[7][quantity]", "bad"),
            ("members[2][nickname]", "ok"),
            ("members[2][quantity]", "bad"),
            ("home[nickname]", "ok"),
            ("home[quantity]", "bad"),
        ])
        .await;
    response.assert_status(422).assert_nothing_reported();
    assert_eq!(
        response.json()["errors"],
        json!({
            "members.7.nickname": ["Display name #8 is required."],
            "members.7.quantity": ["The item count field must be an integer."],
            "members.2.quantity": ["The item count field must be an integer."],
            "home.quantity": ["The item count field must be an integer."]
        })
    );
}

#[tokio::test]
async fn customized_errors_are_flashed_without_changing_keys_or_old_input() {
    let response = app()
        .post("/messages")
        .header("referer", "/form")
        .form([("email", ""), ("tags[7]", "")])
        .await;
    response.assert_redirect_to("/form").assert_nothing_reported();
    assert_eq!(
        response.session("errors"),
        Some(&json!({ "default": {
            "email": ["Please enter your email address."], "tags.7": ["Tag #8 cannot be blank."]
        }}))
    );
    response.assert_session_has("_old_input", json!({"email": null, "tags": {"7": null}}));
}

#[tokio::test]
async fn decoding_messages_use_metadata_but_parse_keeps_its_defaults() {
    #[derive(Debug, Deserialize, Validate)]
    #[validate(anyone)]
    struct Decode {
        #[validate(required.message("Supply your :attribute."), label = "account number")]
        number: u32,
        #[validate(required.message("Pick something."), invalid = "Pick yes or no.")]
        enabled: bool,
        #[validate(invalid = "Send text.")]
        text: String,
        #[validate(each().label("score").invalid(":Attribute #:position must be whole."))]
        scores: Vec<u32>,
    }

    let mut request = Request::from_http(
        http::Request::post("/")
            .header("content-type", "application/json")
            .body(laravel::axum::body::Body::from(
                json!({"enabled": "bad", "text": 4, "scores": ["bad"]}).to_string(),
            ))
            .unwrap(),
    );
    request.load_input().await.unwrap();
    let ValidationError::Invalid(errors) = request.validate::<Decode>().await.unwrap_err() else {
        panic!("expected field errors");
    };
    assert_eq!(
        serde_json::to_value(errors).unwrap(),
        json!({
            "number": ["Supply your account number."], "enabled": ["Pick yes or no."],
            "text": ["Send text."], "scores.0": ["Score #1 must be whole."]
        })
    );
    let error = request.parse::<Decode>().unwrap_err();
    let invalid = error.downcast_ref::<laravel::validation::InvalidInput>().unwrap();
    assert_eq!(invalid.errors()["number"], ["The number field is required."]);
    assert_eq!(invalid.errors()["text"], ["The text field must be a string."]);
}

#[tokio::test]
async fn labels_and_parameters_are_literal_and_custom_errors_keep_their_wording() {
    struct Custom;
    impl ValidationRule for Custom {
        async fn validate(&self, field: &Field<'_>) -> Result<(), RuleError> {
            Err(RuleError::invalid(format!("{}: literal :attribute", field.label())))
        }
    }
    let rules = Rules::new().label("name", "name :max").field(
        "name",
        [
            Rule::max_length(1).message(":Attribute / :ATTRIBUTE / :attribute / :max / :unknown"),
            Rule::custom(Custom),
        ],
    );
    assert_eq!(
        rules
            .validate(json!({"name": "long"}).as_object().unwrap())
            .await
            .unwrap_err()
            .invalid()
            .clone()
            .errors()["name"],
        [
            "Name :max / NAME :MAX / name :max / 1 / :unknown",
            "name :max: literal :attribute"
        ]
    );
    let rules = Rules::new()
        .field("value", [Rule::required_if("other", ":attribute")])
        .label("other", "mode :value");
    assert_eq!(
        rules
            .validate(json!({"other": ":attribute"}).as_object().unwrap())
            .await
            .unwrap_err()
            .invalid()
            .clone()
            .errors()["value"],
        ["The value field is required when mode :value is :attribute."]
    );
}

#[tokio::test]
async fn parent_and_entry_required_overrides_do_not_leak_or_change_nullable_behavior() {
    #[derive(Validate)]
    struct Tags {
        #[validate(
            required.message("Choose tags."),
            each(required.message("Fill tag #:position."))
        )]
        tags: Option<Vec<Option<String>>>,
    }

    let rules = Tags::declared_rules();
    assert_eq!(
        rules
            .validate(json!({"tags": []}).as_object().unwrap())
            .await
            .unwrap_err()
            .invalid()
            .clone()
            .errors()["tags"],
        ["Choose tags."]
    );
    let errors = rules
        .validate(json!({"tags": [null]}).as_object().unwrap())
        .await
        .unwrap_err()
        .invalid()
        .clone();
    assert_eq!(
        serde_json::to_value(errors).unwrap(),
        json!({"tags.0": ["Fill tag #1."]})
    );
    assert!(
        Input::declared_rules()
            .validate(json!({"name": "ok", "tags": null}).as_object().unwrap())
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn builtin_message_overrides_and_labels_match_classic_fixtures() {
    let fixtures: Vec<Value> = serde_json::from_str(include_str!("fixtures/validation-messages.json")).unwrap();
    for fixture in fixtures {
        let with_message = |rule: Rule, key: &str| {
            fixture["messages"]
                .as_object()
                .and_then(|messages| messages.get(key))
                .and_then(Value::as_str)
                .map_or(rule.clone(), |message| rule.message(message))
        };
        let mut rules = match fixture["kind"].as_str().unwrap() {
            "scalar" => Rules::new().nullable("value").field(
                "value",
                [
                    with_message(Rule::required(), "value.required"),
                    with_message(Rule::string(), "value.string"),
                    with_message(Rule::max_length(2), "value.max"),
                ],
            ),
            "string" => Rules::new()
                .nullable("value")
                .field("value", [with_message(Rule::string(), "value.string")]),
            "if" => Rules::new().nullable("value").field(
                "value",
                [with_message(Rule::required_if("other", "ship"), "value.required_if")],
            ),
            "with" => Rules::new().nullable("value").field(
                "value",
                [with_message(
                    Rule::required_with(["other", "second"]),
                    "value.required_with",
                )],
            ),
            "min" => Rules::new()
                .nullable("tags")
                .field("tags", [with_message(Rule::min_items(2), "tags.min")]),
            "prohibited" => Rules::new().nullable("value").field(
                "value",
                [with_message(
                    Rule::prohibited_if("other", "ship"),
                    "value.prohibited_if",
                )],
            ),
            "confirmed" => Rules::new()
                .nullable("value")
                .field("value", [with_message(Rule::confirmed(), "value.confirmed")]),
            "list" => Rules::new()
                .nullable("tags")
                .field("tags", [with_message(Rule::max_items(1), "tags.max")])
                .each_value(
                    "tags",
                    [
                        with_message(Rule::required(), "tags.*.required"),
                        with_message(Rule::string(), "tags.*.string"),
                        with_message(Rule::max_length(2), "tags.*.max"),
                    ],
                )
                .nullable_items("tags"),
            _ => unreachable!(),
        };
        if let Some(labels) = fixture["labels"].as_object() {
            for (name, label) in labels {
                rules = if let Some(name) = name.strip_suffix(".*") {
                    rules.item_label(name, label.as_str().unwrap())
                } else {
                    rules.label(name, label.as_str().unwrap())
                };
            }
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

#[tokio::test]
async fn inferred_decoder_failures_use_invalid_and_required_messages_on_replay() {
    #[derive(Debug, Deserialize, serde::Serialize, laravel::Enum)]
    enum Choice {
        Yes,
    }
    #[derive(Debug, Deserialize, Validate)]
    #[validate(anyone)]
    struct Decode {
        #[validate(invalid = "One character, please.")]
        letter: char,
        #[validate(invalid = "Send a number.")]
        amount: f64,
        #[validate(invalid = "Number is too large.")]
        small: f32,
        #[validate(invalid = "Choose yes.")]
        choice: Choice,
        #[validate(invalid = "Choose a nonzero value.")]
        nonzero: std::num::NonZeroU32,
        #[validate(required.message("Pick something."))]
        enabled: bool,
    }
    let mut request = Request::from_http(
        http::Request::post("/")
            .header("content-type", "application/json")
            .body(laravel::axum::body::Body::from(
                json!({
                    "letter": "xx", "amount": "NaN", "small": "1e40", "choice": "No", "nonzero": 0, "enabled": null
                })
                .to_string(),
            ))
            .unwrap(),
    );
    request.load_input().await.unwrap();
    let ValidationError::Invalid(errors) = request.validate::<Decode>().await.unwrap_err() else {
        panic!("expected field errors");
    };
    assert_eq!(
        serde_json::to_value(errors).unwrap(),
        json!({
            "letter": ["One character, please."], "amount": ["Send a number."], "small": ["Number is too large."],
            "choice": ["Choose yes."], "nonzero": ["Choose a nonzero value."], "enabled": ["Pick something."]
        })
    );
}

#[cfg(feature = "inertia")]
#[tokio::test]
async fn customized_messages_reach_inertia_page_errors() {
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
                route.get("/form", |inertia: Inertia| async move {
                    inertia.render("Form", inertia::props! {})
                });
                route.post("/form", |Valid(input): Valid<Input>| async { Json(input) });
            });
        })
        .with_middleware(|middleware, _| {
            middleware.web(|web| {
                web.append(inertia::middleware(Handle));
            });
        })
        .create();
    let invalid = app
        .post("/form")
        .header("x-inertia", "true")
        .header("referer", "/form")
        .form([("email", ""), ("tags[7]", "")])
        .await;
    invalid.assert_redirect_to("/form").assert_nothing_reported();
    app.get("/form")
        .header("x-inertia", "true")
        .with_cookies_from(&invalid)
        .await
        .assert_inertia()
        .equals(
            "errors",
            json!({"email": "Please enter your email address.", "tags.7": "Tag #8 cannot be blank."}),
        );
}

#[tokio::test]
async fn child_condition_labels_and_nested_positions_use_the_declaring_scope() {
    let response = app()
        .post("/api/children")
        .form([
            ("members[7][name]", "ok"),
            ("members[7][quantity]", "1"),
            ("members[7][kind]", "ship"),
            ("members[7][tags][2]", ""),
            ("members[2][name]", "ok"),
            ("members[2][quantity]", "1"),
            ("members[2][kind]", "pickup"),
            ("home[name]", "ok"),
            ("home[quantity]", "1"),
            ("home[kind]", "ship"),
        ])
        .await;
    assert_eq!(
        response.json()["errors"],
        json!({
            "members.7.street": ["The street address field is required when shipping mode is ship."],
            "members.7.tags.2": ["Tag #8 is required."],
            "home.street": ["The street address field is required when shipping mode is ship."]
        })
    );
}

#[tokio::test]
async fn builtin_messages_display_typed_values_like_classic() {
    #[derive(Debug, Deserialize, Validate)]
    #[validate(anyone)]
    struct TypedDisplay {
        #[validate(decimal(2))]
        mode: f64,
        #[validate(gt(mode))]
        threshold: i64,
        #[validate(required_if(mode, 1.0))]
        name: Option<String>,
        #[validate(required_unless(mode, Value::Null))]
        address: Option<String>,
        #[validate(doesnt_contain([Value::Null, json!(["admin"]), true]))]
        roles: Vec<Value>,
    }

    let mut request = laravel::http::Request::from_http(
        http::Request::post("/")
            .header("content-type", "application/json")
            .body(laravel::axum::body::Body::from(
                r#"{"mode":1.00,"threshold":1,"roles":[null]}"#,
            ))
            .unwrap(),
    );
    request.load_input().await.unwrap();
    let errors = request.validate::<TypedDisplay>().await.unwrap_err();
    assert_eq!(
        serde_json::to_value(errors.invalid()).unwrap(),
        json!({
            "threshold": ["The threshold field must be greater than 1."],
            "name": ["The name field is required when mode is 1."],
            "address": ["The address field is required unless mode is in empty."],
            "roles": ["The roles field must not contain any of the following: empty, array, true."]
        })
    );

    for (raw, display) in [
        ("1.00", "1"),
        ("1e13", "10000000000000"),
        ("1e14", "1.0E+14"),
        ("0.0001", "0.0001"),
        ("0.00001", "1.0E-5"),
        ("1.234567890123456", "1.2345678901235"),
        ("-0.0", "-0"),
        ("9223372036854775807", "9223372036854775807"),
        ("18446744073709551615", "1.844674407371E+19"),
        (r#""1.00""#, "1.00"),
        ("false", "false"),
        ("{}", "array"),
    ] {
        let value: Value = serde_json::from_str(raw).unwrap();
        let rules = Rules::new().field("values", [Rule::doesnt_contain([value.clone()])]);
        let errors = rules
            .validate(json!({"values": [value]}).as_object().unwrap())
            .await
            .unwrap_err();
        assert_eq!(
            errors.invalid().errors()["values"],
            [format!(
                "The values field must not contain any of the following: {display}."
            )],
            "{raw}"
        );
    }

    #[derive(Debug, Deserialize, Validate)]
    #[validate(anyone)]
    struct RawNumberDisplay {
        other: Box<serde_json::value::RawValue>,
        #[validate(gt(other))]
        value: i64,
    }
    for (raw, display) in [("-0", "0"), ("1e999", "INF")] {
        let mut request = laravel::http::Request::from_http(
            http::Request::post("/")
                .header("content-type", "application/json")
                .body(laravel::axum::body::Body::from(format!(
                    r#"{{"other":{raw},"value":0}}"#
                )))
                .unwrap(),
        );
        request.load_input().await.unwrap();
        let errors = request.validate::<RawNumberDisplay>().await.unwrap_err();
        assert_eq!(
            errors.invalid().errors()["value"],
            [format!("The value field must be greater than {display}.")],
            "{raw}"
        );
    }
}

#[tokio::test]
async fn wildcard_names_keep_submitted_spelling_for_rules_decoding_and_references() {
    #[derive(Debug, Deserialize, Validate)]
    struct Member {
        #[serde(rename = "firstName")]
        #[validate(required)]
        _first_name: Option<String>,
        #[serde(rename = "item_count")]
        _item_count: u8,
        #[serde(rename = "deliveryMode")]
        _delivery_mode: Option<String>,
        #[serde(rename = "street_address")]
        #[validate(required_if(_delivery_mode, "ship"))]
        _street_address: Option<String>,
    }

    #[derive(Debug, Deserialize, Validate)]
    #[validate(anyone)]
    struct Input {
        #[validate(each)]
        members: Vec<Member>,
    }

    let app = Application::configure()
        .replace_env(Env::default())
        .with_routing(|routing, _| {
            routing.api(|route: &mut Router| {
                route.post("/names", |Valid(input): Valid<Input>| async move {
                    input.members.len().to_string()
                });
            });
        })
        .create();
    let response = app
        .post("/api/names")
        .json(json!({"members": [{"deliveryMode": "ship"}]}))
        .await;
    response.assert_status(422).assert_nothing_reported();
    assert_eq!(
        response.json()["errors"],
        json!({
            "members.0.firstName": ["The members.0.firstName field is required."],
            "members.0.item_count": ["The members.0.item_count field is required."],
            "members.0.street_address": ["The members.0.street_address field is required when members.0.deliveryMode is ship."]
        })
    );
}

struct RequiredFor {
    other: &'static str,
    when: &'static str,
}

impl ValidationRule for RequiredFor {
    async fn validate(&self, field: &Field<'_>) -> Result<(), RuleError> {
        if field.get(self.other).and_then(laravel::validation::InputValue::as_str) == Some(self.when)
            && field
                .value
                .is_none_or(|value| value.is_null() || value.as_str() == Some(""))
        {
            return Err(field.reject(
                Message::new("The :attribute is required when :other is :value.")
                    .with("other", field.other_label(self.other))
                    .with("value", self.when),
            ));
        }
        Ok(())
    }

    fn implicit(&self) -> bool {
        true
    }
}

#[tokio::test]
async fn custom_templates_support_defaults_overrides_and_scoped_references() {
    #[derive(Deserialize, Validate)]
    struct Contact {
        #[serde(alias = "kind")]
        #[validate(label = "account type")]
        _account_type: Option<String>,
        #[serde(alias = "company")]
        #[validate(
            label = "company name",
            RequiredFor { other: "_account_type", when: "business" }
                .message("Entry :position: :attribute needs :other = :value."),
        )]
        _company_name: Option<String>,
        #[validate(RequiredFor { other: "_account_type", when: "business" }, label = "tax number")]
        _tax: Option<String>,
    }

    #[derive(Deserialize, Validate)]
    #[validate(anyone)]
    struct Contacts {
        contacts: Vec<Contact>,
    }

    let app = Application::configure()
        .replace_env(Env::default())
        .with_routing(|routing, _| {
            routing.api(|route: &mut Router| {
                route.post("/contacts", |Valid(input): Valid<Contacts>| async move {
                    input.contacts.len().to_string()
                });
            });
        })
        .create();
    for account_name in ["kind", "_account_type"] {
        let response = app
            .post("/api/contacts")
            .form([
                (format!("contacts[7][{account_name}]"), "business"),
                ("contacts[7][company]".to_owned(), ""),
                (format!("contacts[2][{account_name}]"), "personal"),
                (format!("contacts[4][{account_name}]"), "business"),
                ("contacts[4][company]".to_owned(), "Acme"),
                ("contacts[4][_tax]".to_owned(), "123"),
            ])
            .await;
        response.assert_status(422).assert_nothing_reported();
        assert_eq!(
            response.json()["errors"],
            json!({
                "contacts.7.company": ["Entry 8: company name needs account type = business."],
                "contacts.7._tax": ["The tax number is required when account type is business."]
            }),
            "{account_name}"
        );
    }
}

#[tokio::test]
async fn custom_item_messages_preserve_literals_and_rule_identity() {
    struct Prefix(&'static str);
    impl ValidationRule for Prefix {
        async fn validate(&self, field: &Field<'_>) -> Result<(), RuleError> {
            if field
                .value
                .and_then(laravel::validation::InputValue::as_str)
                .is_some_and(|value| value.starts_with(self.0))
            {
                return Ok(());
            }
            Err(field.reject(
                Message::new("The :attribute must start with :prefix.")
                    .with("prefix", self.0)
                    .with("prefix", "ignored")
                    .with("attribute", "ignored")
                    .with("position", "ignored"),
            ))
        }
    }

    fn prefix_rule() -> Rule {
        Rule::custom(Prefix("a:attribute"))
    }

    #[derive(Deserialize, Validate)]
    struct Tags {
        #[validate(
            label = "collection",
            each(
                prefix_rule().message(":Attribute #:position needs :prefix (:unknown)."),
                Rule::custom(Prefix("b")).message("Second :prefix."),
                Prefix("c"),
            )
            .label("tag :prefix")
        )]
        _tags: Vec<String>,
    }

    let errors = Tags::declared_rules()
        .validate(json!({"_tags": ["wrong", "abc"]}).as_object().unwrap())
        .await
        .unwrap_err()
        .invalid()
        .clone();
    assert_eq!(
        errors.errors()["_tags.0"],
        [
            "Tag :prefix #1 needs a:attribute (:unknown).",
            "Second b.",
            "The tag :prefix must start with c."
        ]
    );
    assert_eq!(
        errors.errors()["_tags.1"],
        [
            "Tag :prefix #2 needs a:attribute (:unknown).",
            "Second b.",
            "The tag :prefix must start with c."
        ]
    );

    let rules = Rules::new()
        .field(
            "phone",
            [Rule::custom(Prefix("+44")).message("Send a :attribute starting with :prefix.")],
        )
        .label("phone", "mobile number");
    let errors = rules
        .validate(json!({"phone": "123"}).as_object().unwrap())
        .await
        .unwrap_err()
        .invalid()
        .clone();
    assert_eq!(errors.errors()["phone"], ["Send a mobile number starting with +44."]);
    rules
        .validate(json!({"phone": "+44123"}).as_object().unwrap())
        .await
        .unwrap();
}

#[derive(Deserialize, Validate)]
struct Login {
    #[validate(required, invalid = "Use at most :max bytes.")]
    password: laravel::hash::Password,
}

#[tokio::test]
async fn password_fields_take_a_max_bytes_message() {
    let errors = Login::declared_rules()
        .validate(json!({"password": "a".repeat(73)}).as_object().unwrap())
        .await
        .unwrap_err()
        .invalid()
        .clone();
    assert_eq!(
        serde_json::to_value(errors).unwrap(),
        json!({"password": ["Use at most 72 bytes."]})
    );
}
