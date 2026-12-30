use laravel::Application;
use laravel::config::Env;
use laravel::http::Json;
use laravel::routing::Router;
use laravel::testing::MakesHttpRequests;
use laravel::time::civil::Date;
use laravel::validation::{Rule, Rules, Valid, Validate};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::validation::errors;

fn comparison(name: &str, other: &str) -> Rule {
    match name {
        "after" => Rule::after(other),
        "after_or_equal" => Rule::after_or_equal(other),
        "before" => Rule::before(other),
        "before_or_equal" => Rule::before_or_equal(other),
        _ => unreachable!(),
    }
}

#[tokio::test]
async fn calendar_rules_match_classic_or_the_explicit_date_policy() {
    let fixtures: Vec<Value> = serde_json::from_str(include_str!("fixtures/validation-dates.json")).unwrap();
    let mut failures = Vec::new();
    for fixture in fixtures {
        let name = fixture["rule"].as_str().unwrap();
        let rule = if name == "date" {
            Rule::date()
        } else {
            comparison(name, "starts_on")
        };
        let mut rules = Rules::new()
            .field("event_date", [rule])
            .label("event_date", "Event date")
            .label("starts_on", "Start date");
        if fixture["nullable"] == true {
            rules = rules.nullable("event_date");
        }
        let actual = errors(rules, fixture["input"].clone()).await;
        let expected = fixture.get("expected_errors").unwrap_or(&fixture["errors"]);
        if actual != *expected {
            failures.push(format!("{name} {}: {actual} != {expected}", fixture["input"]));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[derive(Debug, Deserialize, Serialize, Validate)]
#[validate(anyone)]
struct Booking {
    #[serde(alias = "arrival")]
    #[validate(required, date, label = "arrival date")]
    starts_on: Date,
    #[validate(required, date, after_or_equal(starts_on), label = "departure date")]
    ends_on: Date,
    #[validate(before(starts_on))]
    earlier: Option<Date>,
    #[validate(after(ends_on))]
    later: Option<Date>,
    #[validate(before_or_equal(ends_on))]
    cutoff: Option<Date>,
    #[serde(default)]
    #[validate(
        each(
            bail,
            date.message("Visit :position needs a calendar date."),
            after_or_equal(starts_on).message("Visit :position must be on or after :date."),
        )
        .label("visit date")
    )]
    visits: Vec<Option<Date>>,
}

#[derive(Deserialize, Serialize, Validate)]
#[validate(anyone)]
struct Itinerary {
    starts_on: Date,
    #[validate]
    primary: Booking,
    #[validate]
    bookings: Vec<Booking>,
}

#[derive(Deserialize, Serialize, Validate)]
struct Limits {
    #[validate(date, label = "booking deadline")]
    deadline: Date,
}

#[derive(Deserialize, Serialize, Validate)]
#[validate(anyone)]
struct Offer {
    #[serde(alias = "policy")]
    #[validate]
    limits: Limits,
    #[validate(before_or_equal(limits.deadline).message("Meet :date (:other)."))]
    ends_on: Date,
}

#[derive(Deserialize, Serialize, Validate)]
#[validate(anyone)]
struct DefaultDates {
    #[serde(default)]
    starts_on: Date,
    #[validate(after_or_equal(starts_on))]
    ends_on: Date,
}

fn app() -> Application {
    Application::configure()
        .replace_env(Env::default())
        .with_routing(|routing, _| {
            routing.api(|route: &mut Router| {
                route.post("/bookings", |Valid(input): Valid<Booking>| async move {
                    let year = input.starts_on.year();
                    Json(json!({"booking": input, "year": year}))
                });
                route.post("/itineraries", |Valid(input): Valid<Itinerary>| async { Json(input) });
                route.post("/offers", |Valid(input): Valid<Offer>| async { Json(input) });
                route.post("/defaults", |Valid(input): Valid<DefaultDates>| async { Json(input) });
            });
        })
        .create()
}

#[tokio::test]
async fn json_and_form_dates_decode_to_jiff_and_serialize_as_calendar_strings() {
    let app = app();
    let response = app
        .post("/api/bookings")
        .json(json!({"starts_on": "2024-02-29", "ends_on": "2024-02-29",
            "earlier": "2024-02-28", "later": "2024-03-01", "cutoff": "2024-02-29",
            "visits": [null, "2024-02-29", "2024-03-01"]}))
        .await;
    response.assert_ok();
    assert_eq!(response.json()["year"], 2024);
    assert_eq!(response.json()["booking"]["starts_on"], "2024-02-29");
    assert_eq!(
        response.json()["booking"]["visits"],
        json!([null, "2024-02-29", "2024-03-01"])
    );

    let response = app
        .post("/api/bookings")
        .form([
            ("arrival", " 0001-01-01 "),
            ("ends_on", "9999-12-31"),
            ("earlier", ""),
            ("later", " "),
            ("visits[7]", "2000-02-29"),
            ("visits[9]", ""),
        ])
        .await;
    response.assert_ok();
    assert_eq!(response.json()["year"], 1);
    assert_eq!(response.json()["booking"]["starts_on"], "0001-01-01");
    assert_eq!(response.json()["booking"]["ends_on"], "9999-12-31");
    assert_eq!(response.json()["booking"]["earlier"], Value::Null);
    assert_eq!(response.json()["booking"]["later"], Value::Null);
    assert_eq!(response.json()["booking"]["visits"], json!(["2000-02-29", null]));
}

#[tokio::test]
async fn malformed_dates_use_date_messages_and_preserve_nullable_and_required_checks() {
    let app = app();
    for value in [
        json!("2023-02-29"),
        json!("2024-04-31"),
        json!("2024-02-29T00:00:00Z"),
        json!("2024-2-9"),
        json!("02/29/2024"),
        json!("0000-01-01"),
        json!(false),
        json!(20240229),
        json!("tomorrow"),
        json!("２０２４-０２-２９"),
        json!(["2024-02-29"]),
    ] {
        let response = app
            .post("/api/bookings")
            .json(json!({"starts_on": "2024-02-29", "ends_on": value}))
            .await;
        response.assert_status(422);
        response.assert_nothing_reported();
        assert_eq!(
            response.json()["errors"],
            json!({"ends_on": ["The departure date field must be a valid date."]})
        );
    }
    let response = app
        .post("/api/bookings")
        .json(json!({"starts_on": null, "ends_on": null}))
        .await;
    response.assert_status(422);
    assert_eq!(
        response.json()["errors"],
        json!({
            "starts_on": ["The arrival date field is required."], "ends_on": ["The departure date field is required."]
        })
    );
    let response = app
        .post("/api/bookings")
        .json(
            json!({"starts_on": "2024-02-29", "ends_on": "2024-02-29", "earlier": null,
            "later": null, "cutoff": null, "visits": [null]}),
        )
        .await;
    response.assert_ok();
}

#[tokio::test]
async fn comparisons_use_classic_wording_and_custom_messages_at_original_sparse_keys() {
    let response = app()
        .post("/api/bookings")
        .form([
            ("arrival", "2024-02-29"),
            ("ends_on", "2024-02-28"),
            ("earlier", "2024-02-29"),
            ("later", "2024-02-28"),
            ("cutoff", "2024-02-29"),
            ("visits[7]", "2024-02-28"),
            ("visits[9]", "2023-02-29"),
        ])
        .await;
    response.assert_status(422);
    assert_eq!(
        response.json()["errors"],
        json!({
            "ends_on": ["The departure date field must be a date after or equal to arrival date."],
            "earlier": ["The earlier field must be a date before arrival date."],
            "later": ["The later field must be a date after departure date."],
            "cutoff": ["The cutoff field must be a date before or equal to departure date."],
            "visits.7": ["Visit 8 must be on or after arrival date."],
            "visits.9": ["Visit 10 needs a calendar date."]
        })
    );
}

#[tokio::test]
async fn nested_bookings_and_sparse_entries_use_their_own_date_references() {
    let app = app();
    let response = app
        .post("/api/itineraries")
        .json(json!({"starts_on": "9999-12-31",
        "primary": {"starts_on": "2024-02-28", "ends_on": "2024-02-29"},
        "bookings": [{"starts_on": "2000-02-29", "ends_on": "2000-03-01"}]}))
        .await;
    response.assert_ok();
    let response = app
        .post("/api/itineraries")
        .form([
            ("starts_on", "9999-12-31"),
            ("primary[arrival]", "2024-02-28"),
            ("primary[ends_on]", "2024-02-29"),
            ("bookings[2][arrival]", "2024-02-28"),
            ("bookings[2][ends_on]", "2024-02-29"),
            ("bookings[7][arrival]", "2024-03-01"),
            ("bookings[7][ends_on]", "2024-02-29"),
            ("bookings[7][visits][3]", "2024-02-29"),
        ])
        .await;
    response.assert_status(422);
    assert_eq!(
        response.json()["errors"],
        json!({
            "bookings.7.ends_on": ["The departure date field must be a date after or equal to arrival date."],
            "bookings.7.visits.3": ["Visit 8 must be on or after arrival date."]
        })
    );
}

#[tokio::test]
async fn dotted_references_resolve_parent_aliases_and_labels_and_primary_names_win() {
    let response = app()
        .post("/api/offers")
        .form([("policy[deadline]", "2024-02-29"), ("ends_on", "2024-03-01")])
        .await;
    response.assert_status(422);
    assert_eq!(
        response.json()["errors"],
        json!({"ends_on": ["Meet booking deadline (booking deadline)."]})
    );
    let input = json!({"starts_on": "2024-02-28", "arrival": "2024-03-01", "ends_on": "2024-02-29"});
    assert_eq!(errors(Booking::declared_rules(), input).await, json!({}));
    let input = json!({"limits": {"deadline": "2024-03-01"}, "policy": {"deadline": "2024-02-28"},
        "ends_on": "2024-02-29"});
    assert_eq!(errors(Offer::declared_rules(), input).await, json!({}));
}

#[tokio::test]
async fn references_are_required_calendar_values_never_defaults_or_literal_dates() {
    for rule in ["after", "after_or_equal", "before", "before_or_equal"] {
        for reference in [
            None,
            Some(json!(null)),
            Some(json!("")),
            Some(json!(false)),
            Some(json!(true)),
            Some(json!([])),
            Some(json!({"date": "2024-02-29"})),
            Some(json!("2024-02-30")),
            Some(json!("2024-02-29T00:00:00Z")),
            Some(json!("tomorrow")),
        ] {
            let mut input = json!({"value": "2024-02-29"});
            if let Some(reference) = reference {
                input["other"] = reference;
            }
            let rules = Rules::new()
                .field(
                    "value",
                    [comparison(rule, "other").message("Compare with :date (:other).")],
                )
                .nullable("other")
                .label("other", "other date");
            assert_eq!(
                errors(rules, input).await,
                json!({"value": ["Compare with other date (other date)."]})
            );
        }
    }
    let rules = Rules::new().field("value", [Rule::after("2024-02-28")]);
    assert_ne!(errors(rules, json!({"value": "2024-02-29"})).await, json!({}));
    let rules = Rules::new().field("value", [Rule::before("2024-02-28")]);
    assert_eq!(
        errors(rules, json!({"value": "2024-02-29", "2024-02-28": "2024-03-01"})).await,
        json!({})
    );

    let response = app().post("/api/defaults").json(json!({"ends_on": "2024-02-29"})).await;
    response.assert_status(422);
    assert_eq!(
        response.json()["errors"],
        json!({
            "ends_on": ["The ends on field must be a date after or equal to starts on."]
        })
    );
}

#[derive(Deserialize, Validate)]
struct Season {
    #[validate(date_format("%d/%m/%Y"))]
    opens_on: String,
}

#[derive(Deserialize, Validate)]
#[validate(anyone)]
struct Stay {
    #[validate]
    season: Season,
    #[validate(date_format("%d/%m/%Y"), after_or_equal(season.opens_on))]
    starts_on: String,
    #[validate(date_format("%m-%d-%Y"), after(starts_on))]
    ends_on: String,
    booked_on: Date,
    #[validate(date_format("%d/%m/%Y"), before(booked_on))]
    reminder: String,
    #[validate(date_format("%H:%M"))]
    check_in: String,
    #[validate(date_format("%H:%M"), before(check_in))]
    check_out: String,
}

#[tokio::test]
async fn comparisons_read_each_field_in_its_own_date_format() {
    let stay = json!({
        "season": {"opens_on": "28/01/2026"},
        "starts_on": "10/02/2026",
        "ends_on": "03-01-2026",
        "booked_on": "2026-02-10",
        "reminder": "09/02/2026",
        "check_in": "15:00",
        "check_out": "09:30",
    });
    assert_eq!(errors(Stay::declared_rules(), stay).await, json!({}));

    let stay = json!({
        "season": {"opens_on": "11/01/2026"},
        "starts_on": "10/01/2026",
        "ends_on": "01-10-2026",
        "booked_on": "2026-01-10",
        "reminder": "01/02/2026",
        "check_in": "09:00",
        "check_out": "15:00",
    });
    assert_eq!(
        errors(Stay::declared_rules(), stay).await,
        json!({
            "starts_on": ["The starts on field must be a date after or equal to season.opens on."],
            "ends_on": ["The ends on field must be a date after starts on."],
            "reminder": ["The reminder field must be a date before booked on."],
            "check_out": ["The check out field must be a date before check in."]
        })
    );
}

#[derive(Deserialize, Validate)]
#[validate(anyone)]
struct Trip {
    #[validate(required, date, today_or_after, label = "departure date")]
    departs_on: Date,
}

#[tokio::test]
async fn today_rules_compare_with_todays_date_in_utc() {
    use laravel::time::{Timestamp, ToSpan};

    let app = Application::configure().replace_env(Env::default()).create();
    app.travel_to("2026-11-19T23:30:00Z".parse::<Timestamp>().unwrap());
    let check = |rule: Rule, value: &'static str| {
        let app = app.clone();
        async move {
            app.scope(async || errors(Rules::new().field("day", [rule]), json!({ "day": value })).await)
                .await
        }
    };

    assert_eq!(check(Rule::after_today(), "2026-11-20").await, json!({}));
    assert_eq!(
        check(Rule::after_today(), "2026-11-19").await,
        json!({ "day": ["The day field must be a date after today."] })
    );
    assert_eq!(check(Rule::today_or_after(), "2026-11-19").await, json!({}));
    assert_eq!(
        check(Rule::today_or_after(), "2026-11-18").await,
        json!({ "day": ["The day field must be a date after or equal to today."] })
    );
    assert_eq!(check(Rule::before_today(), "2026-11-18").await, json!({}));
    assert_eq!(
        check(Rule::before_today(), "2026-11-19").await,
        json!({ "day": ["The day field must be a date before today."] })
    );
    assert_eq!(check(Rule::today_or_before(), "2026-11-19").await, json!({}));
    assert_eq!(
        check(Rule::today_or_before(), "2026-11-20").await,
        json!({ "day": ["The day field must be a date before or equal to today."] })
    );

    // A timestamp compares by its date in UTC, so 00:10 in Paris is still the 19th...
    assert_eq!(
        check(Rule::after_today(), "2026-11-20T00:10:00+01:00").await,
        json!({ "day": ["The day field must be a date after today."] })
    );
    assert_eq!(
        check(Rule::after_today(), "soon").await,
        json!({ "day": ["The day field must be a valid date."] })
    );

    app.travel(1.hours());
    assert_eq!(
        check(Rule::after_today(), "2026-11-20").await,
        json!({ "day": ["The day field must be a date after today."] })
    );
    let trip = app
        .scope(async || errors(Trip::declared_rules(), json!({ "departs_on": "2026-11-19" })).await)
        .await;
    assert_eq!(
        trip,
        json!({ "departs_on": ["The departure date field must be a date after or equal to today."] })
    );
}
