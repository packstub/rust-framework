use std::collections::BTreeMap;

use laravel::Application;
use laravel::config::Env;
use laravel::http::Json;
use laravel::routing::Router;
use laravel::testing::MakesHttpRequests;
use laravel::validation::{Rule, Rules, Valid, Validate};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::validation::errors;

#[tokio::test]
async fn conditional_rules_match_any_alternative_and_report_one_error() {
    #[derive(Deserialize, Validate)]
    struct Order {
        status: String,
        #[validate(prohibited_unless(status, ["shipped", "delivered"]))]
        tracking: Option<String>,
        #[validate(required_if(status, ["shipped", "delivered"]))]
        carrier: Option<String>,
    }

    let rules = Order::declared_rules();
    for status in ["shipped", "delivered"] {
        assert_eq!(
            errors(&rules, json!({"status": status, "tracking": "123"})).await,
            json!({"carrier": [format!("The carrier field is required when status is {status}.")]})
        );
    }
    assert_eq!(
        errors(&rules, json!({"status": "draft", "tracking": "123"})).await,
        json!({"tracking": ["The tracking field is prohibited unless status is in shipped, delivered."]})
    );
}

#[tokio::test]
async fn conditional_alternatives_are_distinct_from_a_single_array_operand() {
    let rules = Rules::new()
        .field("one", [Rule::required_if("code", [1, 2])])
        .field("both", [Rule::required_if("code", json!([1, 2]))]);
    assert_eq!(
        errors(&rules, json!({"code": "2"})).await,
        json!({"one": ["The one field is required when code is 2."]})
    );
    let result = errors(&rules, json!({"code": [1, 2]})).await;
    assert!(result.get("both").is_some());
    assert!(result.get("one").is_none());
}

#[tokio::test]
async fn borrowed_rule_operands_keep_their_json_types_and_snapshot_the_input() {
    let mut roles = vec!["editor".to_owned(), "reviewer".to_owned()];
    let ids = vec![7_i64, 19];
    let mut values = vec![json!({"team": 7}), json!(null), json!(1.0)];
    let rules = Rules::new()
        .field("roles", [Rule::contains(&roles)])
        .field("ids", [Rule::contains(&ids)])
        .field("values", [Rule::contains(&values)])
        .field("forbidden", [Rule::doesnt_contain(&values)]);

    roles[0] = "owner".to_owned();
    values[0] = json!({"team": 99});

    let valid = json!({
        "roles": ["reviewer", "editor"], "ids": [19, 7],
        "values": [1.0, null, {"team": 7}], "forbidden": [1, {"team": 99}]
    });
    assert_eq!(errors(&rules, &valid).await, json!({}));

    let invalid = json!({
        "roles": ["owner", "reviewer"], "ids": ["7", 19],
        "values": [1, null, {"team": 99}], "forbidden": [{"team": 7}]
    });
    assert_eq!(
        errors(&rules, &invalid).await,
        json!({
            "roles": ["The roles field is missing a required value."],
            "ids": ["The ids field is missing a required value."],
            "values": ["The values field is missing a required value."],
            "forbidden": ["The forbidden field must not contain any of the following: array, empty, 1."]
        })
    );
}

#[tokio::test]
async fn every_conditional_constructor_accepts_borrowed_operands() {
    let delivery = "ship".to_owned();
    let cases = [
        (Rule::required_if("delivery", &delivery), json!({}), false),
        (
            Rule::prohibited_if("delivery", &delivery),
            json!({"value": "yes"}),
            false,
        ),
        (Rule::accepted_if("delivery", &delivery), json!({"value": "no"}), false),
        (Rule::declined_if("delivery", &delivery), json!({"value": "yes"}), false),
        (Rule::present_if("delivery", &delivery), json!({}), false),
        (Rule::missing_if("delivery", &delivery), json!({"value": null}), false),
        (Rule::required_unless("delivery", &delivery), json!({}), true),
        (
            Rule::prohibited_unless("delivery", &delivery),
            json!({"value": "yes"}),
            true,
        ),
        (Rule::present_unless("delivery", &delivery), json!({}), true),
        (
            Rule::missing_unless("delivery", &delivery),
            json!({"value": null}),
            true,
        ),
    ];

    for (rule, mut input, matches) in cases {
        let rules = Rules::new().field("value", [rule]);
        input["delivery"] = json!("ship");
        assert_eq!(errors(&rules, &input).await == json!({}), matches, "{rules:?}: {input}");
        input["delivery"] = json!("pickup");
        assert_eq!(
            errors(&rules, &input).await == json!({}),
            !matches,
            "{rules:?}: {input}"
        );
    }

    let count = 2_i64;
    let enabled = true;
    #[expect(
        clippy::needless_borrows_for_generic_args,
        reason = "verify borrowed numeric and boolean operands retain their JSON types"
    )]
    let rules = Rules::new()
        .field("address", [Rule::required_if("count", &count)])
        .field("consent", [Rule::accepted_if("enabled", &enabled)]);
    assert_eq!(
        errors(&rules, &json!({"count": "2", "enabled": "on"})).await,
        json!({
            "address": ["The address field is required when count is 2."],
            "consent": ["The consent field must be accepted when enabled is on."]
        })
    );
}

#[tokio::test]
async fn membership_matches_classic_with_explicit_strict_contains_differences() {
    let fixtures: Vec<Value> = serde_json::from_str(include_str!("fixtures/validation-membership.json")).unwrap();
    for fixture in fixtures {
        let values = fixture["values"].as_array().unwrap().clone();
        let rule = match fixture["rule"].as_str().unwrap() {
            "contains" => Rule::contains(values),
            "doesnt_contain" => Rule::doesnt_contain(values),
            _ => unreachable!(),
        };
        let mut rules = Rules::new().field("value", [rule]).label("value", "Values");
        if fixture["nullable"] == true {
            rules = rules.nullable("value");
        }
        let expected = fixture.get("expected_errors").unwrap_or(&fixture["errors"]);
        assert_eq!(errors(&rules, &fixture["input"]).await, *expected, "{fixture}");
    }
}

#[derive(Deserialize, Serialize, Validate)]
#[validate(anyone)]
struct Roles {
    #[serde(alias = "permissions")]
    #[validate(
        required,
        min_items(2),
        max_items(3),
        contains(["editor", "reviewer"]),
        doesnt_contain(["admin", "root"]),
        distinct.message("Choose a different name for each role."),
        label = "roles",
        each(required, max_length(10)).label("role")
    )]
    roles: Vec<String>,
}

#[derive(Deserialize, Serialize, Validate)]
#[validate(anyone)]
struct Codes {
    #[validate(contains([1]), doesnt_contain([2]))]
    codes: Vec<u32>,
    #[validate(contains([1]), doesnt_contain([2]))]
    options: Option<BTreeMap<String, u32>>,
}

#[derive(Deserialize, Serialize, Validate)]
struct Group {
    #[serde(alias = "permissions")]
    #[validate(
        contains(["editor"]).message("Group :position needs an editor in its :attribute."),
        doesnt_contain(["admin"]).message("Group :position cannot include :values."),
        label = "roles",
        each(required).label("role")
    )]
    roles: Vec<Option<String>>,
}

#[derive(Deserialize, Serialize, Validate)]
#[validate(anyone)]
struct Groups {
    #[validate]
    groups: Vec<Group>,
}

#[derive(Deserialize, Serialize, Validate)]
#[validate(anyone)]
struct Mixed {
    #[validate(contains(["editor", 1, -2, true, Value::Null, json!({"id": 7})]), doesnt_contain([1.0]))]
    values: Vec<Value>,
}

#[derive(Deserialize, Serialize, Validate)]
#[validate(anyone)]
struct Buckets {
    #[validate(each(
        min_items(1),
        max_items(2),
        contains(["editor"]).message("Bucket :position needs an editor."),
        doesnt_contain(["admin"]),
    ).label("bucket"))]
    buckets: Vec<Vec<String>>,
}

fn app() -> Application {
    Application::configure()
        .replace_env(Env::default())
        .with_routing(|routing, _| {
            routing.api(|route: &mut Router| {
                route.post("/roles", |Valid(input): Valid<Roles>| async { Json(input) });
                route.post("/codes", |Valid(input): Valid<Codes>| async { Json(input) });
                route.post("/groups", |Valid(input): Valid<Groups>| async { Json(input) });
                route.post("/mixed", |Valid(input): Valid<Mixed>| async { Json(input) });
                route.post("/buckets", |Valid(input): Valid<Buckets>| async { Json(input) });
            });
        })
        .create()
}

#[tokio::test]
async fn membership_composes_with_counts_distinct_and_entry_rules_in_json_and_sparse_forms() {
    let app = app();
    app.post("/api/roles")
        .json(json!({"permissions": ["editor", "reviewer"]}))
        .await
        .assert_ok()
        .assert_json(json!({"roles": ["editor", "reviewer"]}));
    app.post("/api/roles")
        .form([("permissions[7]", " editor "), ("permissions[42]", "reviewer")])
        .await
        .assert_ok()
        .assert_json(json!({"roles": ["editor", "reviewer"]}));
    app.post("/api/roles")
        .json(json!({"permissions": ["admin", "root", "root", "verylongrole"]}))
        .await
        .assert_status(422)
        .assert_json(json!({"errors": {
            "permissions": [
                "The roles field must not have more than 3 items.",
                "The roles field is missing a required value.",
                "The roles field must not contain any of the following: admin, root.",
                "Choose a different name for each role."
            ],
            "permissions.3": ["The role field must not be greater than 10 characters."]
        }}));
    app.post("/api/roles")
        .json(json!({"roles": ["editor"]}))
        .await
        .assert_status(422)
        .assert_json(json!({"errors": {"roles": [
            "The roles field must have at least 2 items.", "The roles field is missing a required value."
        ]}}));
    app.post("/api/roles")
        .json(json!({"roles": []}))
        .await
        .assert_status(422)
        .assert_json(json!({"errors": {"roles": ["The roles field is required."]}}));
}

#[tokio::test]
async fn typed_collection_membership_matches_decoded_numeric_values_while_untyped_values_stay_raw() {
    let app = app();
    app.post("/api/codes")
        .json(json!({"codes": [1], "options": {"selected": 1}}))
        .await
        .assert_ok();
    app.post("/api/codes")
        .json(json!({"codes": ["1", "03"], "options": {"selected": "+1"}}))
        .await
        .assert_ok()
        .assert_json(json!({"codes": [1, 3], "options": {"selected": 1}}));
    for forbidden in [json!([1, "2"]), json!([1, "02"]), json!([1, "+2"])] {
        app.post("/api/codes")
            .json(json!({"codes": forbidden, "options": null}))
            .await
            .assert_status(422)
            .assert_json(json!({"errors": {
                "codes": ["The codes field must not contain any of the following: 2."]
            }}));
    }
    app.post("/api/codes")
        .form([("codes[7]", "1"), ("codes[42]", "2")])
        .await
        .assert_status(422)
        .assert_json(json!({"errors": {
            "codes": ["The codes field must not contain any of the following: 2."]
        }}));
    app.post("/api/codes")
        .json(json!({"codes": ["invalid", 2], "options": {"one": "1", "two": 2}}))
        .await
        .assert_status(422)
        .assert_json(json!({"errors": {
            "codes": ["The codes field is missing a required value.", "The codes field must not contain any of the following: 2."],
            "codes.0": ["The codes.0 field must be an integer."],
            "options": ["The options field must not contain any of the following: 2."]
        }}));
    app.post("/api/mixed")
        .json(json!({"values": ["editor", 1, -2, true, null, {"id": 7}]}))
        .await
        .assert_ok();
    app.post("/api/mixed")
        .json(json!({"values": ["editor", 1, -2, true, null, {"id": 7}, 1.0]}))
        .await
        .assert_status(422)
        .assert_json(json!({"errors": {"values": ["The values field must not contain any of the following: 1."]}}));
}

#[tokio::test]
async fn nested_lists_keep_aliases_indices_labels_and_membership_messages_scoped() {
    let app = app();
    app.post("/api/groups")
        .json(json!({"groups": {
            "7": {"permissions": ["admin", null]},
            "42": {"roles": ["editor", null]}
        }}))
        .await
        .assert_status(422)
        .assert_json(json!({"errors": {
            "groups.7.permissions": ["Group 8 needs an editor in its roles.", "Group 8 cannot include admin."],
            "groups.7.permissions.1": ["The role field is required."],
            "groups.42.roles.1": ["The role field is required."]
        }}));
    app.post("/api/groups")
        .form([
            ("groups[7][permissions][42]", "admin"),
            ("groups[9][roles][3]", "editor"),
        ])
        .await
        .assert_status(422)
        .assert_json(json!({"errors": {
            "groups.7.permissions": ["Group 8 needs an editor in its roles.", "Group 8 cannot include admin."]
        }}));
}

#[tokio::test]
async fn membership_and_counts_can_apply_to_collections_inside_each() {
    let app = app();
    app.post("/api/buckets")
        .json(json!({"buckets": [["editor"], ["editor", "reviewer"]]}))
        .await
        .assert_ok();
    app.post("/api/buckets")
        .json(json!({"buckets": [[], ["editor", "reviewer", "admin"]]}))
        .await
        .assert_status(422)
        .assert_json(json!({"errors": {
            "buckets.0": ["The bucket field must have at least 1 items.", "Bucket 1 needs an editor."],
            "buckets.1": ["The bucket field must not have more than 2 items.", "The bucket field must not contain any of the following: admin."]
        }}));
    app.post("/api/buckets")
        .form([("buckets[7][42]", "admin"), ("buckets[9][3]", "editor")])
        .await
        .assert_status(422)
        .assert_json(json!({"errors": {
            "buckets.7": ["Bucket 8 needs an editor.", "The bucket field must not contain any of the following: admin."]
        }}));
}

#[tokio::test]
async fn strict_json_membership_compares_whole_values_and_ignores_object_key_order() {
    for (expected, actual, contains) in [
        (json!(1), json!(1), true),
        (json!(1), json!("1"), false),
        (json!(1), json!(1.0), false),
        (json!(0), json!(false), false),
        (json!(null), json!(null), true),
        (json!("Admin"), json!("admin"), false),
        (json!({"a": 1, "b": 2}), json!({"b": 2, "a": 1}), true),
        (json!({"a": 1}), json!({"a": 1, "b": 2}), false),
        (json!([1, 2]), json!([2, 1]), false),
        (json!([1, 2]), json!({"0": 1, "1": 2}), false),
        (json!([1, 2]), json!([1, 2]), true),
        (json!("admin"), json!(["admin"]), false),
    ] {
        for collection in [json!([actual.clone()]), json!({"entry": actual})] {
            let input = json!({"value": collection});
            let positive = Rules::new().field("value", [Rule::contains([expected.clone()])]);
            let negative = Rules::new().field("value", [Rule::doesnt_contain([expected.clone()])]);
            assert_eq!(
                errors(&positive, &input).await == json!({}),
                contains,
                "{input}, {expected}"
            );
            assert_eq!(
                errors(&negative, &input).await == json!({}),
                !contains,
                "{input}, {expected}"
            );
        }
    }
    let duplicates = Rules::new().field("value", [Rule::contains(["admin", "admin"])]);
    assert_eq!(errors(&duplicates, &json!({"value": ["admin"]})).await, json!({}));
    assert_ne!(
        errors(&duplicates, &json!({"value": {"admin": "editor"}})).await,
        json!({})
    );
    let empty = Rules::new().field(
        "value",
        [Rule::contains([] as [Value; 0]), Rule::doesnt_contain([] as [Value; 0])],
    );
    for value in [json!([]), json!({}), json!(["admin"])] {
        assert_eq!(errors(&empty, &json!({"value": value})).await, json!({}));
    }
    assert_eq!(
        errors(&empty, &json!({"value": false})).await,
        json!({"value": [
            "The value field is missing a required value.", "The value field must not contain any of the following: ."
        ]})
    );
    let structured = Rules::new().field("value", [Rule::doesnt_contain([json!({"id": 7}), Value::Null])]);
    assert_eq!(
        errors(&structured, &json!({"value": [null]})).await,
        json!({"value": [
            "The value field must not contain any of the following: array, empty."
        ]})
    );
}

#[derive(Deserialize, Validate)]
struct Contact {
    #[serde(alias = "tel")]
    phone: Option<String>,
}

#[derive(Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
struct Invitee {
    #[validate(email, label = "email address")]
    email_address: Option<String>,
    seat: Option<u32>,
    contact: Option<Contact>,
}

#[derive(Deserialize, Validate)]
#[validate(anyone)]
struct Invites {
    #[validate(
        distinct(email_address),
        distinct(seat).message("Seat #:position is taken."),
        distinct(contact.phone),
    )]
    invitees: Vec<Invitee>,
}

#[derive(Deserialize, Validate)]
#[validate(anyone)]
struct LimitedInvites {
    #[validate(bail, max_items(2), distinct(email_address))]
    invitees: Vec<Invitee>,
}

#[derive(Deserialize, Validate)]
#[validate(anyone)]
struct NamedInvites {
    #[validate(distinct(email_address))]
    invitees: BTreeMap<String, Invitee>,
}

#[derive(Deserialize, Validate)]
#[validate(anyone)]
struct InviteGroups {
    #[validate(each(distinct(seat)))]
    groups: Vec<Vec<Invitee>>,
}

#[derive(Deserialize, Validate)]
struct Line {
    quantity: u32,
}

#[derive(Deserialize, Validate)]
#[validate(anyone)]
struct Lines {
    #[validate(distinct(quantity))]
    invitees: Vec<Line>,
}

fn invites_app() -> Application {
    Application::configure()
        .replace_env(Env::default())
        .with_routing(|routing, _| {
            routing.api(|route: &mut Router| {
                route
                    .post("/invites", |_: Valid<Invites>| async { "ok" })
                    .precognitive();
                route.post("/limited", |_: Valid<LimitedInvites>| async { "ok" });
                route.post("/named", |_: Valid<NamedInvites>| async { "ok" });
                route.post("/lines", |_: Valid<Lines>| async { "ok" });
                route.post("/groups", |_: Valid<InviteGroups>| async { "ok" });
            });
        })
        .create()
}

#[tokio::test]
async fn distinct_item_fields_report_each_duplicate_under_its_submitted_path() {
    let app = invites_app();
    for (path, input, expected) in [
        (
            "invites",
            json!([
                {"emailAddress": "a@x.io", "seat": 1},
                {"emailAddress": "b@x.io", "seat": 2},
                {"emailAddress": "a@x.io", "seat": "2"},
            ]),
            json!({
                "invitees.0.emailAddress": ["The email address field has a duplicate value."],
                "invitees.2.emailAddress": ["The email address field has a duplicate value."],
                "invitees.1.seat": ["Seat #2 is taken."],
                "invitees.2.seat": ["Seat #3 is taken."],
            }),
        ),
        (
            "invites",
            json!([{"contact": {"phone": "555"}}, {"contact": {"tel": "555"}}, {"contact": null}, {}]),
            json!({
                "invitees.0.contact.phone": ["The invitees.0.contact.phone field has a duplicate value."],
                "invitees.1.contact.tel": ["The invitees.1.contact.tel field has a duplicate value."],
            }),
        ),
        // The item's own rules still run, after the list's...
        (
            "invites",
            json!([{"emailAddress": "nope"}, {"emailAddress": "nope"}]),
            json!({
                "invitees.0.emailAddress": [
                    "The email address field has a duplicate value.",
                    "The email address field must be a valid email address.",
                ],
                "invitees.1.emailAddress": [
                    "The email address field has a duplicate value.",
                    "The email address field must be a valid email address.",
                ],
            }),
        ),
        // Quantities that fail to decode hold a placeholder `0`, which isn't a duplicate...
        (
            "lines",
            json!([{"quantity": "x"}, {"quantity": "y"}, {"quantity": 0}]),
            json!({
                "invitees.0.quantity": ["The invitees.0.quantity field must be an integer."],
                "invitees.1.quantity": ["The invitees.1.quantity field must be an integer."],
            }),
        ),
        // `bail` stops the list before it compares items...
        (
            "limited",
            json!([{"emailAddress": "a@x.io"}, {"emailAddress": "a@x.io"}, {"emailAddress": "a@x.io"}]),
            json!({"invitees": ["The invitees field must not have more than 2 items."]}),
        ),
        (
            "named",
            json!({"host": {"emailAddress": "a@x.io"}, "guest": {"emailAddress": "a@x.io"}}),
            json!({
                "invitees.host.emailAddress": ["The email address field has a duplicate value."],
                "invitees.guest.emailAddress": ["The email address field has a duplicate value."],
            }),
        ),
    ] {
        app.post(format!("/api/{path}"))
            .json(json!({ "invitees": input }))
            .await
            .assert_status(422)
            .assert_json_path("errors", &expected);
    }

    app.post("/api/groups")
        .json(json!({"groups": [[{"seat": 1}, {"seat": 2}], [{"seat": 1}, {"seat": 1}]]}))
        .await
        .assert_status(422)
        .assert_json_path(
            "errors",
            json!({
                "groups.1.0.seat": ["The groups.1.0.seat field has a duplicate value."],
                "groups.1.1.seat": ["The groups.1.1.seat field has a duplicate value."],
            }),
        );
}

#[tokio::test]
async fn distinct_item_fields_ignore_empty_values_and_compare_text_exactly() {
    let app = invites_app();
    for invitees in [
        json!([{"emailAddress": "a@x.io"}, {"emailAddress": "A@x.io"}]),
        json!([{}, {}, {"emailAddress": null}, {"emailAddress": null}]),
        json!([]),
    ] {
        app.post("/api/invites")
            .json(json!({ "invitees": invitees }))
            .await
            .assert_ok();
    }
    app.post("/api/invites")
        .form([("invitees[0][emailAddress]", ""), ("invitees[1][emailAddress]", " ")])
        .await
        .assert_ok();
}

#[tokio::test]
async fn distinct_item_fields_pair_sparse_form_items_with_their_submitted_keys() {
    invites_app()
        .post("/api/invites")
        .form([
            ("invitees[7][seat]", "1"),
            ("invitees[2][seat]", "2"),
            ("invitees[4][seat]", "01"),
        ])
        .await
        .assert_status(422)
        .assert_json_path(
            "errors",
            json!({"invitees.7.seat": ["Seat #8 is taken."], "invitees.4.seat": ["Seat #5 is taken."]}),
        );
}

#[tokio::test]
async fn precognition_checks_distinct_item_fields_only_for_the_selected_items() {
    let app = invites_app();
    let input = json!({"invitees": [{"seat": 1}, {"seat": 1}]});
    app.post("/api/invites")
        .precognitive()
        .header("precognition-validate-only", "invitees.1.seat")
        .json(&input)
        .await
        .assert_status(422)
        .assert_json_path("errors", json!({"invitees.1.seat": ["Seat #2 is taken."]}));
    app.post("/api/invites")
        .precognitive()
        .header("precognition-validate-only", "invitees.1.emailAddress")
        .json(&input)
        .await
        .assert_status(204);
}

#[tokio::test]
async fn distinct_by_checks_untyped_input() {
    let rules = Rules::new().field("items", [Rule::distinct_by("product.id")]);
    assert_eq!(
        errors(
            &rules,
            json!({"items": [{"product": {"id": 1}}, {"product": {"id": "1"}}, {"product": {"id": 1}}, 5]})
        )
        .await,
        json!({
            "items.0.product.id": ["The items.0.product.id field has a duplicate value."],
            "items.2.product.id": ["The items.2.product.id field has a duplicate value."],
        })
    );
    assert_eq!(
        errors(&rules, json!({"items": "text"})).await,
        json!({"items": ["The items field must be an array."]})
    );
}
