use super::*;

#[test]
fn custom_rules_are_paths_and_expressions_including_names_starting_with_builtins() {
    assert!(
        expand(syn::parse_quote!(
            struct Input {
                #[validate(
                    ascii::Identifier,
                    Slug,
                    Slug.message("Use a slug."),
                    slug(50),
                    rules::slug,
                    Slug::new().max_length(5).message("Too long."),
                    unique_slug("users")
                )]
                name: String,
            }
        ))
        .is_ok()
    );
}

#[test]
fn inline_messages_and_each_chained_settings_expand_cleanly() {
    let result = expand(syn::parse_quote!(
        struct Input {
            #[validate(
                required.message("Please enter your :attribute."),
                max_length(255).message("At most :max chars."),
                Slug.message("Use lowercase."),
                label = "article title",
                invalid = "Send text."
            )]
            title: String,
            #[validate(
                max_items(10).message("Choose at most :max tags."),
                distinct.message("Choose a different name for each tag."),
                each(
                    required.message("Tag #:position can't be blank."),
                    max_length(50).message(":Attribute #:position must be at most :max characters."),
                )
                .label("tag")
                .invalid("Send text for each tag.")
            )]
            tags: Vec<String>,
            #[validate(each().label("score").invalid("Enter a whole number."))]
            scores: Vec<u32>,
            #[validate(each.label("address").invalid("Send an address."))]
            addresses: Vec<Address>,
        }
    ))
    .unwrap()
    .to_string();

    for expected in [
        "Rule :: required () . message (\"Please enter your :attribute.\")",
        "Rule :: max_length (255usize) . message (\"At most :max chars.\")",
        "Rule :: custom (Slug) . message (\"Use lowercase.\")",
        ". label (\"title\" , \"article title\") . invalid (\"title\" , \"Send text.\")",
        "Rule :: max_items (10usize) . message (\"Choose at most :max tags.\")",
        ". item_label (\"tags\" , \"tag\") . item_invalid (\"tags\" , \"Send text for each tag.\")",
        ". item_label (\"scores\" , \"score\") . item_invalid (\"scores\" , \"Enter a whole number.\")",
        ". each :: < Address > (\"addresses\") . item_label (\"addresses\" , \"address\") . item_invalid (\"addresses\" , \"Send an address.\")",
    ] {
        assert!(result.contains(expected), "{expected} in {result}");
    }
}

#[test]
fn database_rules_bind_the_field_type_and_default_to_the_rust_field_name() {
    let result = expand(syn::parse_quote!(
        #[serde(rename_all = "camelCase")]
        struct Input {
            #[validate(unique("users", ignore = user).message("Already taken."))]
            email_address: Option<String>,
            #[validate(unique("teams", "name", ignore = route::<Team>("team")))]
            name: String,
            #[validate(unique("users", "handle", ignore = user("uuid")))]
            handle: String,
            #[validate(each(exists("app.tags", "id")))]
            tag_ids: Vec<Option<i64>>,
            #[validate(exists("teams", "id", filter = col("archived_at").is_null()))]
            team_id: i64,
            #[validate(unique("members", "email", filter = col("active"), ignore = user))]
            member_email: String,
        }
    ))
    .unwrap()
    .to_string();
    for expected in [
        "DatabaseRules > :: unique_in :: < String > (\"users\" , \"email_address\") . ignore_user ()) . message (\"Already taken.\")",
        "DatabaseRules > :: unique_in :: < String > (\"teams\" , \"name\") . ignore_route :: < Team > (\"team\")",
        "DatabaseRules > :: exists_in :: < i64 > (\"app.tags\" , \"id\")",
        "DatabaseRules > :: unique_in :: < String > (\"users\" , \"handle\") . ignore_user () . ignore_column (\"uuid\")",
        "DatabaseRules > :: exists_in :: < i64 > (\"teams\" , \"id\") . filter (col (\"archived_at\") . is_null ())",
        "DatabaseRules > :: unique_in :: < String > (\"members\" , \"email\") . ignore_user () . filter (col (\"active\"))",
    ] {
        assert!(result.contains(expected), "{expected} in {result}");
    }
}

#[test]
fn database_rules_take_a_typed_column() {
    let error = expand(syn::parse_quote!(
        struct Input {
            #[validate(unique(Team::name, "name"))]
            name: String,
        }
    ))
    .err()
    .map(|error| error.to_string());
    assert!(error.is_some_and(|error| error.starts_with("expected `unique(Model::column)`")));
}

#[test]
fn a_database_filter_route_needs_the_model_type() {
    for filter in [
        quote!(col("project_id").eq(route("project"))),
        quote!(col("project_id").eq(route::<Project>(parameter))),
    ] {
        let error = expand(syn::parse_quote!(
            struct Input {
                #[validate(exists("labels", "id", filter = #filter))]
                label_id: i64,
            }
        ))
        .err()
        .map(|error| error.to_string());
        assert_eq!(
            error.as_deref(),
            Some(
                "name the model that the route parameter binds, as in `route::<Project>(\"project\")`, which is the \
                 model's key"
            ),
            "{filter}"
        );
    }
}

#[test]
fn database_rules_need_a_column_name_the_database_accepts() {
    let error = expand(syn::parse_quote!(
        struct Input {
            #[validate(unique("cafes"))]
            café: String,
        }
    ))
    .err()
    .map(|error| error.to_string());

    assert_eq!(
        error.as_deref(),
        Some("`café` isn't a column name; name the column, as in `unique(\"table\", \"column\")`")
    );
    assert!(
        expand(syn::parse_quote!(
            struct Input {
                #[validate(unique("cafes", "name"))]
                café: String,
            }
        ))
        .is_ok(),
        "an explicit column doesn't need the field's name"
    );
}

#[test]
fn database_rules_on_a_list_or_map_point_to_each() {
    for (attribute, ty, expected) in [
        (
            quote!(#[validate(exists("tags", "id"))]),
            quote!(Vec<i64>),
            "`exists` checks one value; check each entry of a list or map with `each(exists(..))`",
        ),
        (
            quote!(#[validate(required, unique("tags", "name"))]),
            quote!(Option<Vec<String>>),
            "`unique` checks one value; check each entry of a list or map with `each(unique(..))`",
        ),
        (
            quote!(#[validate(exists("tags", "id"))]),
            quote!(BTreeMap<String, i64>),
            "`exists` checks one value; check each entry of a list or map with `each(exists(..))`",
        ),
    ] {
        let error = expand(syn::parse2(quote!(struct Input { #attribute value: #ty })).unwrap())
            .err()
            .map(|error| error.to_string());

        assert_eq!(error.as_deref(), Some(expected));
    }
}

#[test]
fn serialize_only_renames_keep_the_deserialize_name() {
    let result = expand(syn::parse_quote!(
        #[serde(rename_all(deserialize = "camelCase"))]
        #[serde(rename_all(serialize = "SCREAMING_SNAKE_CASE"))]
        struct Input {
            #[serde(rename(deserialize = "mail"))]
            #[serde(rename(serialize = "email_address"))]
            #[validate(required)]
            email: String,
            #[validate(required)]
            first_name: String,
        }
    ))
    .unwrap()
    .to_string();

    assert!(result.contains(". field (\"mail\""), "{result}");
    assert!(result.contains(". field (\"firstName\""), "{result}");
}

#[test]
fn misuse_names_the_expected_syntax_or_the_intended_rule() {
    for (attribute, expected) in [
        (
            quote!(#[validate(requird)]),
            "validation rule `requird` doesn't exist; did you mean `required`?",
        ),
        (
            quote!(#[validate(requird.message("No."))]),
            "validation rule `requird` doesn't exist; did you mean `required`?",
        ),
        (
            quote!(#[validate(emial)]),
            "validation rule `emial` doesn't exist; did you mean `email`?",
        ),
        (
            quote!(#[validate(max_lenght)]),
            "validation rule `max_lenght` doesn't exist; did you mean `max_length`?",
        ),
        (
            quote!(#[validate(min)]),
            "validation rule `min` doesn't exist; use `min_length`, `min_items` or `min_value`",
        ),
        (
            quote!(#[validate(length = 40)]),
            "validation rule `length` doesn't exist",
        ),
        (
            quote!(#[validate(max_lenght = 40)]),
            "validation rule `max_lenght` doesn't exist; did you mean `max_length`?",
        ),
        (
            quote!(#[validate(size = "large")]),
            "validation rule `size` doesn't exist",
        ),
        (
            quote!(#[validate(slug = Slug)]),
            "custom rules don't take a name; attach `.message(\"...\")` directly to the rule",
        ),
        (
            quote!(#[validate(in("a"))]),
            "validation rule `in` doesn't exist; use `one_of`",
        ),
        (
            quote!(#[validate(nullable)]),
            "validation rule `nullable` doesn't exist; declare the field as `Option<T>`",
        ),
        (
            quote!(#[validate(sometimes)]),
            "validation rule `sometimes` doesn't exist; declare the field as `Sometimes<T>`",
        ),
        (
            quote!(#[validate(unique)]),
            "expected `unique(Model::column)`, `unique(\"table\")`, or `unique(\"table\", \"column\")`, and optionally `ignore = user`, `ignore = user(\"column\")`, `ignore = route::<Model>(\"parameter\")`, or `filter = col(\"active\").eq(true)`",
        ),
        (
            quote!(#[validate(exists("users", ignore = user))]),
            "expected `exists(Model::column)`, `exists(\"table\")`, or `exists(\"table\", \"column\")`, and optionally `filter = col(\"active\").eq(true)`",
        ),
        (
            quote!(#[validate(exists("users", filter = col("a"), filter = col("b")))]),
            "expected `exists(Model::column)`, `exists(\"table\")`, or `exists(\"table\", \"column\")`, and optionally `filter = col(\"active\").eq(true)`",
        ),
        (
            quote!(#[validate(unique("users; DROP TABLE users"))]),
            "expected a table or column name, optionally qualified, such as `users` or `app.users`",
        ),
        (
            quote!(#[validate(unique("users", ignore = request))]),
            "expected `user` or `route::<Model>(\"parameter\")`",
        ),
        (
            quote!(#[validate(unique("teams", ignore = route("team")))]),
            "name the model that the route parameter binds, as in `route::<Team>(\"team\")`",
        ),
        (
            quote!(#[validate(unique("users", ignore = user("")))]),
            "expected a table or column name, optionally qualified, such as `users` or `app.users`",
        ),
        (
            quote!(#[validate(unique("users", 5))]),
            "expected `unique(Model::column)`, `unique(\"table\")`, or `unique(\"table\", \"column\")`, and optionally `ignore = user`, `ignore = user(\"column\")`, `ignore = route::<Model>(\"parameter\")`, or `filter = col(\"active\").eq(true)`",
        ),
        (quote!(#[validate(foo)]), "validation rule `foo` doesn't exist"),
        (
            quote!(#[validate(Slug::RULE = 3)]),
            "custom rules must be Rust expressions, such as `Slug::new()`",
        ),
        (quote!(#[validate(max_length)]), "expected `max_length(10)`"),
        (quote!(#[validate(max_length("10"))]), "expected `max_length(10)`"),
        (quote!(#[validate(max_length = 10)]), "expected `max_length(10)`"),
        (
            quote!(#[validate(required_if(value))]),
            "expected `required_if(other_field, value)`",
        ),
        (
            quote!(#[validate(required_if("value", "ship"))]),
            "name the field without quotes, as in `country` or `shipping.country`",
        ),
        (quote!(#[validate(same(a, b))]), "expected `same(other_field)`"),
        (
            quote!(#[validate(one_of = "a")]),
            "expected `one_of([value, ...])` or `one_of(CONSTANT)`",
        ),
        (
            quote!(#[validate(one_of("a", "b"))]),
            "expected `one_of([value, ...])` or `one_of(CONSTANT)`",
        ),
        (quote!(#[validate(contains("a"))]), "expected `contains([value, ...])`"),
        (quote!(#[validate(between(1))]), "expected `between(1, 10)`"),
        (
            quote!(#[validate(digits_between(2))]),
            "expected `digits_between(2, 4)`",
        ),
        (
            quote!(#[validate(decimal(1, 2, 3))]),
            "expected `decimal(2)` or `decimal(2, 4)`",
        ),
        (quote!(#[validate(email("dns"))]), "`email` takes no arguments"),
        (quote!(#[validate(uuid = 7)]), "expected `uuid` or `uuid(7)`"),
        (
            quote!(#[validate(url = "https")]),
            "expected `url` or `url(\"https\", ...)`",
        ),
        (quote!(#[validate(regex)]), "expected `regex(r\"...\")`"),
        (quote!(#[validate(regex = "a")]), "expected `regex(r\"...\")`"),
        (quote!(#[validate(nested(Address))]), "`nested` takes no arguments"),
        (quote!(#[validate(each = "a")]), "expected `each` or `each(rule, ...)`"),
        (quote!(#[validate(label("x"))]), "expected `label = \"...\"`"),
        (quote!(#[validate(label = 3)]), "expected `label = \"...\"`"),
        (quote!(#[validate(invalid("x"))]), "expected `invalid = \"...\"`"),
        (quote!(#[validate(invalid = 3)]), "expected `invalid = \"...\"`"),
        (
            quote!(#[validate(messages(required = "a"))]),
            "attach `.message(\"...\")` to each rule, or use `invalid = \"...\"` for type errors",
        ),
        (
            quote!(#[validate(bail.message("a"))]),
            "`bail` doesn't fail with a message",
        ),
        (quote!(#[validate(required.message(3))]), "expected `.message(\"...\")`"),
        (quote!(#[validate(required.label("x"))]), "expected `.message(\"...\")`"),
        (
            quote!(#[validate(required.message("a").message("b"))]),
            "duplicate validation message",
        ),
        (
            quote!(#[validate(Slug.message("a").message("b"))]),
            "duplicate validation message",
        ),
        (
            quote!(#[validate(form = "login")]),
            "`form` configures the struct, so it belongs in `#[validate(..)]` above the struct",
        ),
        (
            quote!(#[validate(required, anyone)]),
            "`anyone` configures the struct, so it belongs in `#[validate(..)]` above the struct",
        ),
        (
            quote!(#[validate(authorize(PostPolicy::update))]),
            "`authorize` configures the struct, so it belongs in `#[validate(..)]` above the struct",
        ),
    ] {
        let error = expand(syn::parse2(quote!(struct Input { #attribute value: String })).unwrap()).err();
        assert_eq!(
            error.map(|error| error.to_string()).as_deref(),
            Some(expected),
            "{attribute}"
        );
    }
}

#[test]
fn struct_level_misuse_names_the_struct_settings() {
    for (attribute, expected) in [
        (
            quote!(#[validate(anyon)]),
            "unknown struct setting `anyon`; did you mean `anyone`?",
        ),
        (
            quote!(#[validate(forms = "login")]),
            "unknown struct setting `forms`; did you mean `form`?",
        ),
        (
            quote!(#[validate(authorise(PostPolicy::update))]),
            "unknown struct setting `authorise`; did you mean `authorize`?",
        ),
        (
            quote!(#[validate(trusted)]),
            "unknown struct setting `trusted`; the struct takes `form = \"...\"`, `anyone`, `authenticated`, `authorize(...)`, or `rules = Self::rules`",
        ),
        (
            quote!(#[validate(rules = Self::rules)]),
            "`rules` needs `anyone`, `authenticated`, or `authorize(...)` to say who may submit the input",
        ),
        (
            quote!(#[validate(anyone, rules = Self::rules, rules = Self::other)]),
            "the input already declares a rules function",
        ),
        (quote!(#[validate(required)]), "validation rules belong on input fields"),
        (quote!(#[validate(nested)]), "validation rules belong on input fields"),
        (quote!(#[validate(Slug)]), "validation rules belong on input fields"),
    ] {
        let error = expand(syn::parse2(quote!(#attribute struct Input { value: String })).unwrap()).err();
        assert_eq!(
            error.map(|error| error.to_string()).as_deref(),
            Some(expected),
            "{attribute}"
        );
    }
}

#[test]
fn query_input_marks_fields_with_fallbacks_lenient_and_rejects_form_settings() {
    let expanded = expand_query(
        syn::parse2(quote!(
            #[serde(rename_all = "camelCase")]
            struct Filters {
                status: Option<Status>,
                assignee: Sometimes<Option<i64>>,
                #[serde(default)]
                max_price: u32,
                #[serde(skip)]
                page_size: u32,
                code: String,
            }
        ))
        .unwrap(),
    )
    .unwrap()
    .to_string();
    assert!(
        expanded.contains("Lenient :: Fields (& [\"status\" , \"assignee\" , \"maxPrice\"])"),
        "{expanded}"
    );

    let all = expand_query(
        syn::parse2(quote!(
            #[serde(default)]
            struct Filters {
                labels: Vec<i64>,
            }
        ))
        .unwrap(),
    )
    .unwrap()
    .to_string();
    assert!(all.contains("Lenient :: All"), "{all}");

    for attr in [quote!(#[validate(anyone)]), quote!(#[validate(form = "search")])] {
        let error = expand_query(syn::parse2(quote!(#attr struct Filters { q: Option<String> })).unwrap())
            .err()
            .map(|error| error.to_string());
        assert_eq!(
            error.as_deref(),
            Some("query structs don't use form authorization or form names"),
            "{attr}"
        );
    }
}

#[test]
fn date_formats_are_checked_at_compile_time_and_date_references_use_field_paths() {
    assert!(
        expand(syn::parse_quote!(
            struct Input {
                #[validate(timezone)]
                zone: String,
                starts_at: String,
                #[validate(date_equals(starts_at))]
                ends_at: String,
                #[validate(date_format("%d/%m/%Y", "%Y-%m-%dT%H:%M", "%H:%M",).message("Use :format."))]
                text: String,
                #[validate(each(timezone, date_equals(ends_at), date_format("%F")))]
                values: Vec<String>,
            }
        ))
        .is_ok()
    );
    for attribute in [
        quote!(#[validate(date_format())]),
        quote!(#[validate(date_format("%"))]),
        quote!(#[validate(date_format("%K"))]),
        quote!(#[validate(date_format("%Y-%m"))]),
        quote!(#[validate(date_format("%m %H"))]),
        quote!(#[validate(date_format("%M"))]),
        quote!(#[validate(date_format("literal"))]),
        quote!(#[validate(date_format("%Z"))]),
        quote!(#[validate(date_format = "%F")]),
        quote!(#[validate(date_equals("items.*.date"))]),
        quote!(#[validate(date_equals(""))]),
        quote!(#[validate(timezone("US"))]),
    ] {
        assert!(expand(syn::parse2(quote!(struct Input { #attribute value: String })).unwrap()).is_err());
    }
}

#[test]
fn collection_shape_rules_use_literal_keys_and_validate_declarations() {
    assert!(
        expand(syn::parse_quote!(
            struct Input {
                #[validate(list, each(required))]
                tags: Vec<String>,
                #[validate(
                    allowed_keys("theme", "a.b", "*", "", "x,y").message("Unexpected :unexpected."),
                    required_keys("theme").message("Missing keys."),
                )]
                preferences: std::collections::BTreeMap<String, String>,
                #[validate(each(list, required_keys("0")))]
                groups: Vec<Vec<String>>,
                #[validate(list::Custom)]
                name: String,
            }
        ))
        .is_ok()
    );
    for attribute in [
        quote!(#[validate(list())]),
        quote!(#[validate(list = true)]),
        quote!(#[validate(allowed_keys())]),
        quote!(#[validate(required_keys())]),
        quote!(#[validate(allowed_keys(0))]),
        quote!(#[validate(required_keys = "theme")]),
        quote!(#[validate(each(required_keys()))]),
        quote!(#[validate(list, list)]),
    ] {
        assert!(expand(syn::parse2(quote!(struct Input { #attribute value: Vec<String> })).unwrap()).is_err());
    }
}

#[test]
fn collection_membership_accepts_typed_values_and_rejects_empty_declarations() {
    assert!(
        expand(syn::parse_quote!(
            struct Input {
                #[validate(contains(["editor", "reviewer"]), doesnt_contain(["admin"]))]
                roles: Vec<String>,
                #[validate(contains([1, -2, 1.0, true, serde_json::Value::Null,]))]
                values: Vec<serde_json::Value>,
                #[validate(each(contains(["a"]).message("Missing a.")))]
                groups: Vec<serde_json::Value>,
                #[validate(contains::Custom)]
                name: String,
            }
        ))
        .is_ok()
    );
    for attribute in [
        quote!(#[validate(contains())]),
        quote!(#[validate(doesnt_contain())]),
        quote!(#[validate(contains)]),
        quote!(#[validate(doesnt_contain = "admin")]),
        quote!(#[validate(each(contains()))]),
        quote!(#[validate(contains(["a"]), contains(["b"]))]),
        quote!(#[validate(contains([]))]),
        quote!(#[validate(not_one_of([]))]),
        quote!(#[validate(doesnt_contain(["a"], ["b"]))]),
    ] {
        assert!(expand(syn::parse2(quote!(struct Input { #attribute value: Vec<String> })).unwrap()).is_err());
    }
}

#[test]
fn patterns_are_checked_at_compile_time() {
    assert!(
        expand(
            syn::parse2(quote!(
                struct Input {
                    #[validate(uuid(7))]
                    id: uuid::Uuid,
                    #[validate(regex(r"\A[A-Z]+\z").message("Bad code."), not_regex("ADMIN"))]
                    code: String,
                    #[validate(each(uuid(0), regex("a|b"), not_regex("x").message("Bad entry.")))]
                    ids: Vec<String>,
                }
            ))
            .unwrap(),
        )
        .is_ok()
    );
    for attribute in [
        quote!(#[validate(uuid(9))]),
        quote!(#[validate(uuid(-1))]),
        quote!(#[validate(uuid("7"))]),
        quote!(#[validate(regex)]),
        quote!(#[validate(regex("["))]),
        quote!(#[validate(not_regex("(?=admin)"))]),
        quote!(#[validate(regex(r"(a)\1"))]),
        quote!(#[validate(regex(PATTERN))]),
        quote!(#[validate(each(regex("[")))]),
    ] {
        assert!(expand(syn::parse2(quote!(struct Input { #attribute value: String })).unwrap()).is_err());
    }
}

#[test]
fn rejects_rules_it_cannot_apply_reliably() {
    for (field, expected) in [
        (
            quote!(#[validate(accepted, accepted)] value: bool),
            "duplicate validation rule",
        ),
        (
            quote!(#[validate(present_with())] value: Option<String>),
            "expected `present_with(other_field, ...)`",
        ),
        (
            quote!(#[validate(missing_if("items.*.name", "x"))] value: Option<String>),
            "name the field without quotes, as in `country` or `shipping.country`",
        ),
        (
            quote!(#[validate(same(other, another))] value: Option<String>),
            "expected `same(other_field)`",
        ),
        (quote!(#[validate(gt(1))] value: u32), "expected `gt(other_field)`"),
        (
            quote!(#[validate(date("Y-m-d"))] value: String),
            "`date` takes no arguments",
        ),
        (
            quote!(#[validate(datetime("rfc3339"))] value: String),
            "`datetime` takes no arguments",
        ),
        (
            quote!(#[validate(decimal())] value: String),
            "expected `decimal(2)` or `decimal(2, 4)`",
        ),
        (
            quote!(#[validate(decimal(4, 2))] value: String),
            "expected inclusive decimal bounds with min <= max",
        ),
        (
            quote!(#[validate(decimal(1, 2, 3))] value: String),
            "expected `decimal(2)` or `decimal(2, 4)`",
        ),
        (
            quote!(#[validate(decimal(-1))] value: String),
            "expected `decimal(2)` or `decimal(2, 4)`",
        ),
        (
            quote!(#[validate(multiple_of("0.01"))] value: String),
            "expected a finite numeric literal",
        ),
        (
            quote!(#[validate(after(""))] value: String),
            "name the field without quotes, as in `country` or `shipping.country`",
        ),
        (
            quote!(#[validate(before(2024))] value: String),
            "expected `before(other_field)`",
        ),
        (
            quote!(#[validate(before_or_equal(first, second))] value: String),
            "expected `before_or_equal(other_field)`",
        ),
        (quote!(#[validate(lt())] value: u32), "expected `lt(other_field)`"),
        (
            quote!(#[validate(lte(first, second))] value: u32),
            "expected `lte(other_field)`",
        ),
        (
            quote!(#[validate(min_value("1"))] value: u32),
            "expected a finite numeric literal",
        ),
        (
            quote!(#[validate(max_value(true))] value: u32),
            "expected a finite numeric literal",
        ),
        (
            quote!(#[validate(min_value(1e400))] value: f64),
            "expected a finite numeric literal",
        ),
        (quote!(#[validate(between(1))] value: u32), "expected `between(1, 10)`"),
        (
            quote!(#[validate(between(1, 2, 3))] value: u32),
            "expected `between(1, 10)`",
        ),
        (
            quote!(#[validate(between("1", 2))] value: u32),
            "expected a finite numeric literal",
        ),
        (
            quote!(#[validate(url())] value: String),
            "expected `url` or `url(\"https\", ...)`",
        ),
        (
            quote!(#[validate(url(""))] value: String),
            "expected a scheme such as `https`, without `://`",
        ),
        (
            quote!(#[validate(url("https://"))] value: String),
            "expected a scheme such as `https`, without `://`",
        ),
        (
            quote!(#[validate(url("1http"))] value: String),
            "expected a scheme such as `https`, without `://`",
        ),
        (
            quote!(#[validate(url("http", "http scheme"))] value: String),
            "expected a scheme such as `https`, without `://`",
        ),
        (
            quote!(#[validate(email("dns"))] value: String),
            "`email` takes no arguments",
        ),
        (
            quote!(#[validate(one_of())] value: String),
            "expected `one_of([value, ...])` or `one_of(CONSTANT)`",
        ),
        (
            quote!(#[validate(digits_between(4, 2))] value: String),
            "expected inclusive digit bounds with min <= max",
        ),
        (
            quote!(#[validate(min_length(-1))] value: String),
            "expected `min_length(10)`",
        ),
        (
            quote!(#[validate(present_if(other, "a", "b"))] value: Option<String>),
            "expected `present_if(other_field, value)`",
        ),
        (
            quote!(#[validate(bail, bail)] name: String),
            "duplicate validation rule",
        ),
        (
            quote!(#[validate(each(bail, bail))] names: Vec<String>),
            "duplicate validation rule",
        ),
        (
            quote!(#[validate(label = "a", label = "b")] name: String),
            "duplicate validation label",
        ),
        (
            quote!(#[validate(invalid = "a", invalid = "b")] name: String),
            "duplicate `invalid` message",
        ),
        (
            quote!(#[validate(label = "a")] #[validate(label = "b")] name: String),
            "duplicate validation label",
        ),
        (
            quote!(#[validate(invalid = "a")] #[validate(invalid = "b")] name: String),
            "duplicate `invalid` message",
        ),
        (
            quote!(#[validate(each(label = "a"))] tags: Vec<String>),
            "chain `.label(\"...\")` onto `each(...)`, as in `each(...).label(\"...\")`",
        ),
        (
            quote!(#[validate(each(invalid = "a"))] tags: Vec<String>),
            "chain `.invalid(\"...\")` onto `each(...)`, as in `each(...).invalid(\"...\")`",
        ),
        (
            quote!(#[validate(each(required).label("a").label("b"))] tags: Vec<String>),
            "duplicate validation label",
        ),
        (
            quote!(#[validate(each(required).invalid("a").invalid("b"))] tags: Vec<String>),
            "duplicate `invalid` message",
        ),
        (
            quote!(#[validate(each(required).message("a"))] tags: Vec<String>),
            "expected `.label(\"...\")` or `.invalid(\"...\")`",
        ),
        (
            quote!(#[serde(skip)] #[validate(label = "a")] name: String),
            "a skipped input field cannot have validation rules",
        ),
        (
            quote!(#[validate(email = 3)] email: String),
            "`email` takes no arguments",
        ),
        (
            quote!(#[validate(required, required)] name: String),
            "duplicate validation rule",
        ),
        (
            quote!(#[validate(max_length(-1))] name: String),
            "expected `max_length(10)`",
        ),
        (
            quote!(#[validate(each)] value: String),
            "`each` requires a `Vec` or map field",
        ),
        (
            quote!(#[validate(each, each)] values: Vec<Item>),
            "a field takes one `nested`, `each`, or bare `#[validate]`",
        ),
        (
            quote!(#[validate(each(required, required))] values: Vec<String>),
            "duplicate validation rule",
        ),
        (
            quote!(#[validate(each(each))] values: Vec<Vec<String>>),
            "use a validated item struct for nested `each` rules",
        ),
        (
            quote!(#[serde(skip)] #[validate(each)] values: Vec<Item>),
            "a skipped input field cannot have validation rules",
        ),
        (
            quote!(#[validate(nested, each)] values: Vec<Item>),
            "a field takes one `nested`, `each`, or bare `#[validate]`",
        ),
        (
            quote!(#[validate(nested, nested)] value: Item),
            "a field takes one `nested`, `each`, or bare `#[validate]`",
        ),
        (
            quote!(#[validate] #[validate] value: Item),
            "a field takes one `nested`, `each`, or bare `#[validate]`",
        ),
        (
            quote!(#[validate] #[validate(nested)] value: Item),
            "a field takes one `nested`, `each`, or bare `#[validate]`",
        ),
        (
            quote!(#[validate] #[validate(each)] values: Vec<Item>),
            "a field takes one `nested`, `each`, or bare `#[validate]`",
        ),
        (
            quote!(#[serde(skip)] #[validate] value: Item),
            "a skipped input field cannot have validation rules",
        ),
        (
            quote!(#[validate(each(nested))] values: Vec<Item>),
            "use a validated item struct for nested `each` rules",
        ),
        (
            quote!(#[validate(required_if(mode))] value: Option<String>),
            "expected `required_if(other_field, value)`",
        ),
        (
            quote!(#[validate(required_if(mode, "a", "b"))] value: Option<String>),
            "expected `required_if(other_field, value)`",
        ),
        (
            quote!(#[validate(required_with())] value: Option<String>),
            "expected `required_with(other_field, ...)`",
        ),
        (
            quote!(#[validate(min_items(-1))] values: Vec<String>),
            "expected `min_items(10)`",
        ),
        (
            quote!(#[validate(distinct, distinct)] values: Vec<String>),
            "duplicate validation rule",
        ),
        (
            quote!(#[validate(distinct)] email: Option<String>),
            "`distinct` compares the items of a list, so it goes on the `Vec` or map field; to compare one field across the items, name it there, as in `distinct(email)`",
        ),
        (
            quote!(#[validate(each(distinct))] ids: Vec<u64>),
            "`distinct` compares the items of a list, so it goes on the `Vec` or map field; to compare one field across the items, name it there, as in `distinct(email)`",
        ),
        (
            quote!(#[validate(distinct(email))] invitee: Invitee),
            "`distinct(..)` compares a field of each item, so it requires a `Vec` or map field",
        ),
        (
            quote!(#[validate(distinct(email, phone))] invitees: Vec<Invitee>),
            "`distinct` compares one field; to compare several, repeat the rule, as in `distinct(email), distinct(phone)`",
        ),
        (
            quote!(#[validate(distinct())] invitees: Vec<Invitee>),
            "expected `distinct` or `distinct(item_field)`",
        ),
        (
            quote!(#[serde(skip)] #[validate(nested)] value: Item),
            "a skipped input field cannot have validation rules",
        ),
        (
            quote!(#[serde(flatten)] fields: Fields),
            "`Validate` doesn't support this serde attribute; declare the fields directly, or give the field its own type that derives `Newtype`",
        ),
        (
            quote!(#[serde(deserialize_with = "custom")] name: String),
            "`Validate` doesn't support this serde attribute; declare the fields directly, or give the field its own type that derives `Newtype`",
        ),
        (
            quote!(#[serde(skip)] #[validate(required)] name: String),
            "a skipped input field cannot have validation rules",
        ),
    ] {
        let error = expand(syn::parse2(quote!(struct Input { #field })).unwrap()).err();
        assert_eq!(
            error.map(|error| error.to_string()).as_deref(),
            Some(expected),
            "{field}"
        );
    }
    for input in [
        quote!(
            enum Input {
                One,
            }
        ),
        quote!(
            struct Input(String);
        ),
    ] {
        let error = expand(syn::parse2(input).unwrap()).err();
        assert_eq!(
            error.map(|error| error.to_string()).as_deref(),
            Some("`Validate` requires a struct with named fields")
        );
    }
}

#[test]
fn transform_attributes_expand_and_reject_invalid_usage() {
    let expanded = expand(syn::parse_quote!(
        struct Register {
            #[transform(lowercase)]
            #[validate(required, email, confirmed)]
            email: String,
            #[transform(uppercase)]
            country: Option<String>,
            name: String,
        }
    ))
    .unwrap()
    .to_string();

    assert!(expanded.contains("fn transform (& mut self)"), "{expanded}");
    assert!(
        expanded.contains("TransformText :: transform_text (& mut self . email"),
        "{expanded}"
    );
    assert!(expanded.contains("TextTransform :: Lowercase"), "{expanded}");
    assert!(
        expanded.contains("TransformText :: transform_text (& mut self . country"),
        "{expanded}"
    );
    assert!(expanded.contains("TextTransform :: Uppercase"), "{expanded}");
    assert!(
        expanded.contains("Project :: transform (& mut self . name)"),
        "{expanded}"
    );
    assert!(expanded.contains("project_confirm_transformed"), "{expanded}");

    let struct_level = expand(syn::parse_quote!(
        #[transform(lowercase)]
        struct Bad {
            email: String,
        }
    ))
    .unwrap_err()
    .to_string();
    assert_eq!(
        struct_level,
        "`#[transform(..)]` goes on individual fields, not the struct"
    );

    for (field, expected) in [
        (
            quote!(#[transform] email: String),
            "use `#[transform(lowercase)]` or `#[transform(uppercase)]`",
        ),
        (
            quote!(#[transform = "lowercase"] email: String),
            "use `#[transform(lowercase)]` or `#[transform(uppercase)]`",
        ),
        (
            quote!(#[transform()] email: String),
            "use `#[transform(lowercase)]` or `#[transform(uppercase)]`",
        ),
        (
            quote!(#[transform(lowercase, uppercase)] email: String),
            "use either `#[transform(lowercase)]` or `#[transform(uppercase)]`, not multiple transforms",
        ),
        (
            quote!(#[transform(trim)] email: String),
            "unknown transform `trim`; use `lowercase` or `uppercase`",
        ),
        (
            quote!(#[transform(lowercase)] #[transform(uppercase)] email: String),
            "duplicate `#[transform(..)]` attribute; choose either `lowercase` or `uppercase`",
        ),
        (
            quote!(#[serde(skip)] #[transform(lowercase)] email: String),
            "a skipped input field cannot have a transform",
        ),
    ] {
        let error = expand(syn::parse2(quote!(struct Input { #field })).unwrap())
            .unwrap_err()
            .to_string();
        assert_eq!(error, expected, "{field}");
    }
}

#[test]
fn distinct_combines_whole_items_with_several_fields_in_any_order() {
    for rules in [
        quote!(distinct, distinct(email), distinct(phone)),
        quote!(distinct(email), distinct(phone), distinct),
    ] {
        expand(syn::parse_quote!(
            struct Input {
                #[validate(#rules)]
                invitees: Vec<Invitee>,
            }
        ))
        .unwrap();
    }
}

#[test]
fn references_name_rust_fields_and_reject_unknown_ones() {
    let error = expand(syn::parse_quote!(
        #[serde(rename_all = "camelCase")]
        struct Input {
            shipping_country: String,
            #[validate(required_if(shippingCountry, "US"))]
            phone_number: Option<String>,
        }
    ))
    .err()
    .map(|error| error.to_string());
    assert_eq!(
        error.as_deref(),
        Some("`shippingCountry` isn't a field of this struct; name the Rust field; did you mean `shipping_country`?")
    );
}
