use std::collections::{BTreeMap, HashMap};

use laravel::Application;
use laravel::config::Env;
use laravel::http::client::Attachment;
use laravel::http::{Json, UploadedFile};
use laravel::routing::Router;
use laravel::testing::MakesHttpRequests;
use laravel::validation::{Rule, Rules, Valid, Validate};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::validation::errors;

#[tokio::test]
async fn collection_shapes_match_classic_error_maps_and_unexpected_key_messages() {
    let fixtures: Vec<Value> = serde_json::from_str(include_str!("fixtures/validation-shapes.json")).unwrap();
    for fixture in fixtures {
        let name = fixture["rule"].as_str().unwrap();
        let keys = fixture["keys"]
            .as_array()
            .unwrap()
            .iter()
            .map(|key| key.as_str().unwrap());
        let rule = match name {
            "list" => Rule::list(),
            "allowed_keys" => Rule::allowed_keys(keys),
            "required_keys" => Rule::required_keys(keys),
            _ => unreachable!(),
        };
        let rule = match fixture["message"].as_str() {
            Some(message) => rule.message(message),
            None => rule,
        };
        let mut rules = Rules::new().field("value", [rule]).label("value", "Preferences");
        if fixture["nullable"] == true {
            rules = rules.nullable("value");
        }
        assert_eq!(errors(&rules, &fixture["input"]).await, fixture["errors"], "{fixture}");
    }
}

#[derive(Deserialize, Serialize, Validate)]
#[validate(anyone)]
struct Preferences {
    #[serde(alias = "settings")]
    #[validate(
        required,
        allowed_keys("theme", "locale"),
        required_keys("theme"),
        label = "preferences"
    )]
    preferences: BTreeMap<String, Value>,
}

#[derive(Deserialize, Serialize, Validate)]
#[validate(anyone)]
struct Tags {
    #[serde(alias = "labels")]
    #[validate(
        bail,
        list,
        min_items(1),
        max_items(3),
        label = "tags",
        each(required).label("tag")
    )]
    tags: Vec<String>,
    #[serde(default)]
    #[validate(each(required))]
    sparse: Vec<String>,
}

#[derive(Deserialize, Serialize, Validate)]
#[validate(anyone)]
struct LiteralKeys {
    #[validate(allowed_keys("a.b", "*", ""), required_keys("a.b", "*"))]
    values: BTreeMap<String, Value>,
}

#[derive(Deserialize, Serialize, Validate)]
struct Group {
    #[serde(alias = "settings")]
    #[validate(
        allowed_keys("theme", "locale").message("Group :position rejects :unexpected. Allowed: :values."),
        required_keys("theme").message("Group :position needs :values."),
        label = "preferences",
    )]
    preferences: Option<BTreeMap<String, Value>>,
}

#[derive(Deserialize, Serialize, Validate)]
#[validate(anyone)]
struct Groups {
    #[validate]
    groups: Vec<Group>,
}

#[derive(Deserialize, Serialize, Validate)]
#[validate(anyone)]
struct Buckets {
    #[validate(each(list.message("Bucket :position must be a list.")).label("bucket"))]
    buckets: Vec<Vec<Option<String>>>,
}

#[derive(Deserialize, Serialize, Validate)]
struct User {
    #[validate(required)]
    name: String,
}

#[derive(Deserialize, Serialize, Validate)]
#[validate(anyone)]
struct UserInput {
    #[validate(allowed_keys("name"), required_keys("name"), nested)]
    user: User,
}

#[derive(Deserialize, Validate)]
#[validate(anyone)]
struct Gallery {
    #[validate(required, min_items(2), max_items(3), image)]
    photos: Vec<UploadedFile>,
}

#[derive(Deserialize, Validate)]
struct Line {
    #[validate(required, max_length(3))]
    sku: String,
}

#[derive(Deserialize, Validate)]
#[validate(anyone)]
struct Catalog {
    #[serde(default)]
    lines: BTreeMap<String, Line>,
    #[serde(default)]
    #[validate(each(max_length(5)))]
    labels: HashMap<String, String>,
    #[serde(default)]
    #[validate(each(image))]
    documents: BTreeMap<String, UploadedFile>,
}

fn app() -> Application {
    Application::configure()
        .replace_env(Env::default())
        .with_routing(|routing, _| {
            routing.api(|route: &mut Router| {
                route.post("/preferences", |Valid(input): Valid<Preferences>| async { Json(input) });
                route.post("/tags", |Valid(input): Valid<Tags>| async { Json(input) });
                route.post("/literal", |Valid(input): Valid<LiteralKeys>| async { Json(input) });
                route.post("/groups", |Valid(input): Valid<Groups>| async { Json(input) });
                route.post("/buckets", |Valid(input): Valid<Buckets>| async { Json(input) });
                route.post("/users", |Valid(input): Valid<UserInput>| async { Json(input) });
                route.post("/catalog", |Valid(input): Valid<Catalog>| async move {
                    let documents: Vec<_> = input
                        .documents
                        .iter()
                        .map(|(key, file)| format!("{key}={}", file.client_name()))
                        .collect();
                    let skus: Vec<_> = input.lines.values().map(|line| line.sku.as_str()).collect();
                    format!("{} {} {}", skus.join(","), input.labels.len(), documents.join(","))
                });
                route.post("/gallery", |Valid(input): Valid<Gallery>| async move {
                    input.photos.len().to_string()
                });
            });
        })
        .create()
}

#[tokio::test]
async fn maps_accept_allowed_subsets_require_keys_and_preserve_aliases_in_errors() {
    let app = app();
    for preferences in [json!({"theme": "dark"}), json!({"theme": null})] {
        app.post("/api/preferences")
            .json(json!({"settings": preferences}))
            .await
            .assert_ok()
            .assert_json(json!({"preferences": preferences}));
    }
    app.post("/api/preferences")
        .json(json!({"settings": {"theme": "", "locale": []}}))
        .await
        .assert_ok()
        .assert_json(json!({"preferences": {"theme": null, "locale": []}}));
    app.post("/api/preferences")
        .form([("settings[theme]", " dark "), ("settings[locale]", "en")])
        .await
        .assert_ok()
        .assert_json(json!({"preferences": {"theme": "dark", "locale": "en"}}));
    app.post("/api/preferences")
        .json(json!({"settings": {"locale": "en", "admin": true}}))
        .await
        .assert_status(422)
        .assert_json(json!({"errors": {"settings": [
            "The preferences field must only contain the following keys: theme, locale.",
            "The preferences field must contain entries for: theme."
        ]}}));
    app.post("/api/preferences")
        .json(json!({}))
        .await
        .assert_status(422)
        .assert_json(json!({"errors": {"preferences": ["The preferences field is required."]}}));
    app.post("/api/preferences")
        .json(json!({"settings": {}}))
        .await
        .assert_status(422)
        .assert_json(json!({"errors": {"settings": ["The preferences field is required."]}}));
}

#[tokio::test]
async fn list_checks_original_keys_and_order_while_sparse_lists_remain_supported_without_it() {
    let app = app();
    for tags in [json!(["a", "b"]), json!({"0": "a", "1": "b"})] {
        app.post("/api/tags")
            .json(json!({"labels": tags, "sparse": {"7": "first", "42": "second"}}))
            .await
            .assert_ok()
            .assert_json(json!({"tags": ["a", "b"], "sparse": ["first", "second"]}));
    }
    for form in [
        vec![("labels[]", "a"), ("labels[]", "b")],
        vec![("labels[0]", "a"), ("labels[1]", "b")],
    ] {
        app.post("/api/tags").form(&form).await.assert_ok();
    }
    for tags in [
        json!({"7": "a", "42": ""}),
        json!({"1": "b", "0": "a"}),
        json!({"00": "a", "1": "b"}),
        json!({"+0": "a"}),
        json!({"a": "b"}),
        json!({"*": "a"}),
        json!("wrong shape"),
    ] {
        app.post("/api/tags")
            .json(json!({"labels": tags}))
            .await
            .assert_status(422)
            .assert_json(json!({"errors": {"labels": ["The tags field must be a list."]}}));
    }
    app.post("/api/tags")
        .form([("labels[7]", "a"), ("labels[42]", "")])
        .await
        .assert_status(422)
        .assert_json(json!({"errors": {"labels": ["The tags field must be a list."]}}));
    app.post("/api/tags")
        .json(json!({"tags": []}))
        .await
        .assert_status(422)
        .assert_json(json!({"errors": {"tags": ["The tags field must have at least 1 items."]}}));
    app.post("/api/tags")
        .json(json!({"tags": ["a", ""]}))
        .await
        .assert_status(422)
        .assert_json(json!({"errors": {"tags.1": ["The tag field is required."]}}));
}

#[tokio::test]
async fn key_parameters_are_literal_names_even_for_dots_asterisks_and_empty_keys() {
    let app = app();
    let values = json!({"a.b": "literal", "*": "literal", "": null});
    app.post("/api/literal")
        .json(json!({"values": values}))
        .await
        .assert_ok()
        .assert_json(json!({"values": values}));
    app.post("/api/literal")
        .form([("values[a.b]", "literal"), ("values[*]", "literal")])
        .await
        .assert_ok()
        .assert_json(json!({"values": {"a.b": "literal", "*": "literal"}}));
    app.post("/api/literal")
        .json(json!({"values": {"a": {"b": "nested"}, "anything": "wildcard attempt"}}))
        .await
        .assert_status(422)
        .assert_json(json!({"errors": {"values": [
            "The values field must only contain the following keys: a.b, *, .",
            "The values field must contain entries for: a.b, *."
        ]}}));
}

#[tokio::test]
async fn nested_maps_and_each_lists_keep_messages_and_nullable_behavior_scoped() {
    let app = app();
    app.post("/api/groups")
        .json(json!({"groups": {
            "7": {"settings": {"locale": "en", ":attribute": 1, ":values": 2}},
            "9": {"preferences": null}, "42": {"preferences": {"theme": null}}
        }}))
        .await
        .assert_status(422)
        .assert_json(json!({"errors": {"groups.7.settings": [
            "Group 8 rejects :attribute, :values. Allowed: theme, locale.", "Group 8 needs theme."
        ]}}));
    app.post("/api/groups")
        .form([
            ("groups[7][settings][admin]", "yes"),
            ("groups[42][preferences][theme]", "dark"),
        ])
        .await
        .assert_status(422)
        .assert_json(json!({"errors": {"groups.7.settings": [
            "Group 8 rejects admin. Allowed: theme, locale.", "Group 8 needs theme."
        ]}}));
    app.post("/api/buckets")
        .json(json!({"buckets": {"7": {"42": "sparse"}, "9": [null], "42": {}}}))
        .await
        .assert_status(422)
        .assert_json(json!({"errors": {"buckets.7": ["Bucket 8 must be a list."]}}));
    app.post("/api/buckets")
        .form([("buckets[7][42]", "sparse"), ("buckets[9][0]", "valid")])
        .await
        .assert_status(422)
        .assert_json(json!({"errors": {"buckets.7": ["Bucket 8 must be a list."]}}));
}

#[tokio::test]
async fn key_rules_check_submitted_objects_before_serde_discards_unknown_fields_or_recovers_missing_values() {
    let app = app();
    app.post("/api/users")
        .json(json!({"user": {"name": "Taylor"}}))
        .await
        .assert_ok();
    app.post("/api/users")
        .json(json!({"user": {"name": "Taylor", "admin": true}}))
        .await
        .assert_status(422)
        .assert_json(json!({"errors": {"user": ["The user field must only contain the following keys: name."]}}));
    app.post("/api/users")
        .json(json!({"user": {}}))
        .await
        .assert_status(422)
        .assert_json(json!({"errors": {
            "user": ["The user field must contain entries for: name."],
            "user.name": ["The user.name field is required."]
        }}));
    app.post("/api/users")
        .json(json!({"user": {"name": null}}))
        .await
        .assert_status(422)
        .assert_json(json!({"errors": {"user.name": ["The user.name field is required."]}}));
}

#[tokio::test]
async fn empty_manual_parameters_and_numeric_keys_preserve_literal_key_semantics() {
    let allowed = Rules::new().field("value", [Rule::allowed_keys([] as [&str; 0])]);
    let required = Rules::new().field("value", [Rule::required_keys([] as [&str; 0])]);
    for value in [json!([]), json!({})] {
        assert_eq!(errors(&allowed, &json!({"value": value})).await, json!({}));
    }
    assert_ne!(errors(&allowed, &json!({"value": [1]})).await, json!({}));
    for value in [json!([]), json!({}), json!([1]), json!({"theme": null})] {
        assert_eq!(errors(&required, &json!({"value": value})).await, json!({}));
    }
    for rules in [&allowed, &required] {
        assert_ne!(errors(rules, &json!({"value": false})).await, json!({}));
    }
    let keys = Rules::new().field(
        "value",
        [Rule::allowed_keys(["0", "1"]), Rule::required_keys(["0", "1", "1"])],
    );
    assert_eq!(errors(&keys, &json!({"value": [null, ""]})).await, json!({}));
    assert_ne!(errors(&keys, &json!({"value": {"0": "a", "01": "b"}})).await, json!({}));
    let list = Rules::new().field("value", [Rule::list()]);
    assert_eq!(errors(&list, &json!({"value": {}})).await, json!({}));
    let dense: Value = serde_json::from_str(
        r#"{"value":{"0":0,"1":1,"2":2,"3":3,"4":4,"5":5,"6":6,"7":7,"8":8,"9":9,"10":10,"11":11}}"#,
    )
    .unwrap();
    assert_eq!(errors(&list, &dense).await, json!({}));
}

#[tokio::test]
async fn shape_rules_are_ordinary() {
    for (rule, value) in [
        (Rule::list(), json!({"7": "value"})),
        (Rule::allowed_keys(["0"]), json!(["a", "b"])),
        (Rule::required_keys(["1"]), json!(["a"])),
    ] {
        assert_ne!(
            errors(Rules::new().field("value", [rule.clone()]), json!({"value": value})).await,
            json!({})
        );
        let rules = Rules::new().field("value", [rule.clone()]).nullable("value");
        for input in [json!({}), json!({"value": null}), json!({"value": ""})] {
            assert_eq!(errors(&rules, &input).await, json!({}));
        }
        let rules = Rules::new().field("value", [Rule::required(), rule]);
        assert_eq!(
            errors(&rules, &json!({})).await,
            json!({"value": ["The value field is required."]})
        );
    }
}

#[tokio::test]
async fn item_counts_apply_to_a_list_of_uploaded_files() {
    let app = app();
    let upload = |count: usize| {
        (0..count).fold(app.post("/api/gallery"), |request, index| {
            request.attach(
                "photos[]",
                Attachment::from_data(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".as_slice(), format!("{index}.png")),
            )
        })
    };

    upload(1)
        .await
        .assert_status(422)
        .assert_json(json!({"errors": {"photos": ["The photos field must have at least 2 items."]}}));
    upload(2).await.assert_ok().assert_see("2");
    upload(4)
        .await
        .assert_status(422)
        .assert_json(json!({"errors": {"photos": ["The photos field must not have more than 3 items."]}}));
}

#[tokio::test]
async fn map_fields_check_the_rules_of_every_entry() {
    let app = app();
    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR";

    app.post("/api/catalog")
        .json(json!({"lines": {"a": {"sku": "toolong"}, "b": {"sku": "ok"}, "0": {}}}))
        .await
        .assert_status(422)
        .assert_json(json!({"errors": {
            "lines.a.sku": ["The lines.a.sku field must not be greater than 3 characters."],
            "lines.0.sku": ["The lines.0.sku field is required."],
        }}));
    app.post("/api/catalog")
        .form([("labels[home]", "toolong"), ("labels[work]", "desk")])
        .await
        .assert_status(422)
        .assert_json(json!({"errors": {
            "labels.home": ["The labels.home field must not be greater than 5 characters."],
        }}));
    app.post("/api/catalog")
        .attach("documents[passport]", Attachment::from_data(PNG, "passport.png"))
        .attach("documents[license]", Attachment::from_data("Just text", "license.png"))
        .await
        .assert_status(422)
        .assert_json(json!({"errors": {"documents.license": ["The documents.license field must be an image."]}}));
    app.post("/api/catalog")
        .form([("lines[a][sku]", "abc"), ("labels[home]", "desk")])
        .attach("documents[passport]", Attachment::from_data(PNG, "passport.png"))
        .await
        .assert_ok()
        .assert_see("abc 1 passport=passport.png");
}

#[tokio::test]
async fn allowed_keys_caps_unexpected_output_on_large_arrays() {
    let input = serde_json::from_value(json!({ "items": vec![0; 50_000] })).unwrap();

    let rules = Rules::new().field("items", [Rule::allowed_keys(["0"]).message("Unexpected: :unexpected")]);
    let Err(laravel::validation::ValidationError::Invalid(errors)) = rules.validate(&input).await else {
        panic!("expected allowed_keys failure");
    };
    let message = &errors.errors()["items"][0];
    assert!(message.starts_with("Unexpected: 1, 2, 3"));
    assert!(message.len() <= 5 * 1024, "message grew to {} bytes", message.len());

    let required = Rules::new().field("items", [Rule::required_keys(["0", "49999"])]);
    required.validate(&input).await.unwrap();
}
