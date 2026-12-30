use laravel::axum::body::Body;
use laravel::http::Request;
use laravel::validation::Validate;
use rstest::rstest;
use serde::Deserialize;

fn request(uri: &str, headers: &[(&str, &str)]) -> Request {
    let mut builder = http::Request::get(uri);
    if !headers.iter().any(|(name, _)| *name == "host") {
        builder = builder.header("host", "example.com");
    }
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    Request::from_http(builder.body(Body::empty()).unwrap())
}

#[derive(Debug, PartialEq, Deserialize, serde::Serialize, laravel::Enum)]
#[serde(rename_all = "snake_case")]
enum Status {
    Active,
    Archived,
}

#[tokio::test]
async fn the_query_string_is_read_as_types() {
    #[laravel::query]
    #[derive(Debug)]
    struct Search {
        status: Option<Status>,
        max_price: f64,
        page: u32,
        exact: bool,
        tags: Vec<String>,
        missing: Option<u32>,
    }
    let request = request(
        "/search?status=archived&max_price=9.99&page=2&exact=true&tags[]=a&tags[]=b",
        &[],
    );

    let search: Search = request.query().await.unwrap();

    assert_eq!(search.status, Some(Status::Archived));
    assert_eq!(search.max_price, 9.99);
    assert_eq!(search.page, 2);
    assert!(search.exact);
    assert_eq!(search.tags, ["a", "b"]);
    assert_eq!(search.missing, None);
}

#[tokio::test]
async fn the_query_string_ignores_the_body() {
    #[laravel::query]
    #[derive(Debug)]
    struct Filter {
        role: Option<String>,
    }
    let mut post = Request::from_http(
        http::Request::post("/users?role=member")
            .header("content-type", "application/json")
            .body(Body::from(r#"{"role":"admin"}"#))
            .unwrap(),
    );
    post.load_input().await.unwrap();

    assert_eq!(post.query::<Filter>().await.unwrap().role.as_deref(), Some("member"));
    assert_eq!(request("/users", &[]).query::<Filter>().await.unwrap().role, None);
}

#[tokio::test]
async fn required_query_parameters_that_dont_fit_their_type_are_bad_requests() {
    #[laravel::query]
    #[derive(Debug)]
    struct Search {
        status: Status,
        page: u32,
    }
    let request = request("/search?status=deleted&page=two", &[]);

    let error = request.query::<Search>().await.unwrap_err();

    assert_eq!(error.status(), 400);
    let errors = error
        .downcast_ref::<laravel::validation::InvalidInput>()
        .unwrap()
        .errors();
    assert!(errors.contains_key("status"));
    assert!(errors.contains_key("page"));
}

#[tokio::test]
async fn unsigned_input_uses_the_types_full_range() {
    #[laravel::query]
    #[derive(Debug)]
    struct Unsigned128 {
        value: u128,
    }
    #[laravel::query]
    #[derive(Debug)]
    struct Unsigned64 {
        value: u64,
    }

    let request = request(&format!("/?value={}", u128::MAX), &[]);

    assert_eq!(request.query::<Unsigned128>().await.unwrap().value, u128::MAX);
    assert_eq!(request.query::<Unsigned64>().await.unwrap_err().status(), 400);
}

#[tokio::test]
async fn floats_that_overflow_the_requested_type_are_bad_requests() {
    #[laravel::query]
    #[derive(Debug)]
    struct Float32 {
        value: f32,
    }
    #[laravel::query]
    #[derive(Debug)]
    struct Float64 {
        value: f64,
    }

    let request = request("/?value=1e100", &[]);

    assert_eq!(request.query::<Float32>().await.unwrap_err().status(), 400);
    assert_eq!(request.query::<Float64>().await.unwrap().value, 1e100);
}

#[tokio::test]
async fn a_huge_list_of_mistyped_items_reports_only_the_first_thousand_fields() {
    #[derive(Debug, Deserialize, laravel::validation::Validate)]
    struct Order {
        ids: Vec<u32>,
    }
    let mut request = Request::from_http(
        http::Request::post("/orders")
            .header("content-type", "application/json")
            .body(laravel::axum::body::Body::from(
                serde_json::json!({ "ids": vec!["a"; 5_000] }).to_string(),
            ))
            .unwrap(),
    );
    request.load_input().await.unwrap();

    let error = request.parse::<Order>().unwrap_err();

    let errors = error
        .downcast_ref::<laravel::validation::InvalidInput>()
        .unwrap()
        .errors();
    assert_eq!(errors.len(), 1_000);
    assert_eq!(errors["ids.999"], ["The ids.999 field must be an integer."]);
    assert!(!errors.contains_key("ids.1000"));
}

#[tokio::test]
async fn json_values_keep_the_submitted_number_spelling() {
    #[derive(Debug, Deserialize, Validate)]
    struct Payload {
        value: Box<serde_json::value::RawValue>,
    }

    async fn json(body: String) -> Request {
        let mut request = Request::from_http(
            http::Request::post("/")
                .header("content-type", "application/json")
                .body(Body::from(body))
                .unwrap(),
        );
        request.load_input().await.unwrap();
        request
    }

    for text in ["12.0", "12.00", "1e0", "1e400", "12345678901234567890.123456789"] {
        let request = json(format!(r#"{{"value":{text}}}"#)).await;
        assert_eq!(request.parse::<Payload>().unwrap().value.get(), text);
    }

    // An untrusted object with `$serde_json::private::RawValue` must remain a JSON object, not spoof raw JSON...
    let spoof = json(r#"{"value":{"$serde_json::private::RawValue":"not valid json"}}"#.to_owned()).await;
    assert_eq!(
        spoof.parse::<Payload>().unwrap().value.get(),
        r#"{"$serde_json::private::RawValue":"not valid json"}"#
    );
}

#[test]
fn urls_change_their_query() {
    let request = request("/users?sort=email&page=3&filters[role]=admin", &[]);

    assert_eq!(
        request.full_url_with_query([("sort", "name"), ("dir", "asc")]),
        "http://example.com/users?page=3&filters%5Brole%5D=admin&sort=name&dir=asc"
    );
    assert_eq!(
        request.full_url_with_query([("page", 4)]),
        "http://example.com/users?sort=email&filters%5Brole%5D=admin&page=4"
    );
    assert_eq!(
        request.full_url_without_query(["page", "filters"]),
        "http://example.com/users?sort=email"
    );
    assert_eq!(
        request.full_url_without_query(["sort", "page", "filters"]),
        "http://example.com/users"
    );
}

#[test]
fn the_host_and_scheme_are_known() {
    let request = request("/", &[("host", "shop.example.com:8443")]);

    assert_eq!(request.host(), "shop.example.com");
    assert!(!request.is_secure());
}

#[rstest]
#[case::ascii("/admin/users", "admin/*", true)]
#[case::accented("/caf%C3%A9/menu", "café/*", true)]
#[case::arabic("/%D9%85%D9%82%D8%A7%D9%84%D8%A7%D8%AA/5", "مقالات/*", true)]
#[case::space("/my%20files/report", "my files/*", true)]
#[case::already_encoded("/caf%C3%A9/menu", "caf%C3%A9/*", true)]
#[case::other_text("/cafe/menu", "café/*", false)]
fn paths_resemble_patterns_written_as_readable_text(#[case] path: &str, #[case] pattern: &str, #[case] expected: bool) {
    assert_eq!(request(path, &[]).resembles(pattern), expected);
}

#[test]
fn accepted_types_are_ordered_by_preference() {
    let request = request(
        "/",
        &[("accept", "text/html;Q=0.8, application/json, text/csv;Q=0, */*;q=0.1")],
    );

    assert_eq!(request.acceptable_types(), ["application/json", "text/html", "*/*"]);
    assert!(request.wants_json());
}

#[test]
fn clients_get_the_type_they_prefer() {
    let agent = request("/", &[("accept", "text/markdown, text/html;q=0.9")]);
    assert_eq!(agent.prefers(&["text/html", "text/markdown"]), Some("text/markdown"));
    assert_eq!(agent.prefers(&["json"]), None);

    let browser = request("/", &[("accept", "text/html,application/xhtml+xml,*/*;q=0.8")]);
    assert_eq!(browser.prefers(&["text/markdown", "text/html"]), Some("text/html"));
    assert_eq!(browser.prefers(&["json", "csv"]), Some("json"), "`*/*` takes the first");

    let api = request("/", &[("accept", "application/json")]);
    assert_eq!(
        api.prefers(&["application/vnd.api+json"]),
        Some("application/vnd.api+json")
    );
    assert_eq!(api.prefers(&["html", "json"]), Some("json"));

    assert_eq!(request("/", &[]).prefers(&["html"]), None);
}

#[test]
fn clients_asking_for_a_json_type_prefer_json() {
    let json_api = request("/", &[("accept", "application/vnd.api+json, text/html;q=0.5")]);

    assert!(json_api.wants_json());
    assert_eq!(json_api.prefers(&["html", "json"]), Some("json"));
}

#[test]
fn clients_accept_what_their_header_allows() {
    let csv = request("/", &[("accept", "text/*")]);
    assert!(csv.accepts(&["text/csv"]));
    assert!(csv.accepts(&["csv"]));
    assert!(!csv.accepts(&["application/pdf"]));

    assert!(
        request("/", &[]).accepts(&["application/pdf"]),
        "no `Accept` accepts anything"
    );
    assert!(request("/", &[("accept", "*/*")]).accepts(&["application/pdf"]));
    assert!(!request("/", &[("accept", "text/csv;q=0")]).accepts(&["text/csv"]));
}

#[test]
fn ajax_requests_expect_json_unless_they_prefer_another_type() {
    let ajax = |accept: &str| request("/", &[("x-requested-with", "XMLHttpRequest"), ("accept", accept)]);

    assert!(request("/", &[("x-requested-with", "XMLHttpRequest")]).expects_json());
    assert!(ajax("*/*").expects_json());
    assert!(ajax("application/json, text/plain, */*").expects_json());
    assert!(
        !ajax("text/html, */*; q=0.01").expects_json(),
        "jQuery's `load` prefers HTML"
    );
}

#[test]
fn bearer_tokens_are_read_whatever_the_schemes_case() {
    let token = |authorization: &str| {
        request("/", &[("authorization", authorization)])
            .bearer_token()
            .map(str::to_owned)
    };

    assert_eq!(token("Bearer abc").as_deref(), Some("abc"));
    assert_eq!(token("bearer abc").as_deref(), Some("abc"));
    assert_eq!(token("BEARER  abc").as_deref(), Some("abc"));
    assert_eq!(token("Basic abc"), None);
    assert_eq!(token("Bearer "), None);
}

mod bodies {
    use laravel::config::Env;
    use laravel::http::{Json, Middleware, Next, Request, Response};
    use laravel::routing::Router;
    use laravel::testing::MakesHttpRequests;
    use laravel::{Application, OrAbort};
    use serde::Deserialize;

    #[derive(Debug, Deserialize, laravel::validation::Validate)]
    struct Item {
        sku: String,
        #[serde(default)]
        note: Option<String>,
    }

    #[derive(Debug, Deserialize, laravel::validation::Validate)]
    struct Signup {
        name: String,
        age: u32,
        #[serde(default)]
        subscribe: bool,
    }

    #[derive(Debug, Deserialize, laravel::validation::Validate)]
    struct Post {
        title: String,
        summary: Option<String>,
    }

    #[derive(Deserialize, laravel::validation::Validate)]
    struct Webhook {
        event: String,
    }

    struct VerifySignature;

    impl Middleware for VerifySignature {
        async fn handle(&self, mut request: Request, next: Next) -> laravel::Result<Response> {
            request.load_input().await?;
            let expected = request.header("x-signature").or_abort(400)?.to_owned();
            let actual = request.content().or_abort(400)?.len().to_string();
            laravel::abort_unless(actual == expected, 403)?;
            Ok(next.run(request).await)
        }
    }

    fn app() -> Application {
        Application::configure()
            .replace_env(Env::default())
            .with_routing(|routing, _| {
                routing.api(|route: &mut Router| {
                    route.post("/echo", |request: Request| async move {
                        String::from_utf8(request.content().unwrap().to_vec()).unwrap()
                    });
                    route.post("/import", |request: Request| async move {
                        let items: Vec<Item> = request.json()?;
                        Ok::<_, laravel::Error>(
                            items.iter().map(|item| item.sku.as_str()).collect::<Vec<_>>().join(","),
                        )
                    });
                    route.post("/signup", |request: Request| async move {
                        let signup: Signup = request.parse()?;
                        Ok::<_, laravel::Error>(format!("{}:{}:{}", signup.name, signup.age, signup.subscribe))
                    });
                    route.post("/posts", |Json(post): Json<Post>| async move { format!("{:?}", post) });
                    route.post("/count", |request: Request| async move {
                        let count: u32 = request.json()?;
                        Ok::<_, laravel::Error>(count.to_string())
                    });
                    route.post("/note", |request: Request| async move {
                        let note: Option<String> = request.json()?;
                        Ok::<_, laravel::Error>(format!("{note:?}"))
                    });
                    route
                        .post("/webhook", |request: Request| async move {
                            format!(
                                "{}:{}",
                                request.content().unwrap().len(),
                                request
                                    .parse::<Webhook>()
                                    .map(|webhook| webhook.event)
                                    .unwrap_or_default()
                            )
                        })
                        .middleware(VerifySignature);
                });
            })
            .create()
    }

    async fn send(uri: &str, body: &'static str, headers: &[(&str, &str)]) -> (u16, String) {
        let mut request = app().post(uri).header("content-type", "application/json").body(body);
        for (name, value) in headers {
            request = request.header(name, value);
        }
        let response = request.await;
        (response.status().as_u16(), response.text())
    }

    #[tokio::test]
    async fn json_media_types_are_recognized_with_parameters_and_suffixes() {
        let app = app();
        for content_type in [
            "application/json; charset=utf-8",
            "Application/JSON",
            "application/vnd.api+json",
        ] {
            app.post("/api/signup")
                .json(serde_json::json!({ "name": "Taylor", "age": 30 }))
                .header("content-type", content_type)
                .await
                .assert_ok()
                .assert_see("Taylor:30:false");
        }
    }

    #[tokio::test]
    async fn the_body_is_kept_exactly_as_sent() {
        let body = "{ \"b\": 2,\n  \"a\": 1.50 }";

        assert_eq!(send("/api/echo", body, &[]).await, (200, body.to_owned()));
    }

    #[tokio::test]
    async fn middleware_can_check_the_exact_body_and_leave_it_for_the_handler() {
        let body = r#"{"event":"paid"}"#;

        let (status, text) = send("/api/webhook", body, &[("x-signature", "16")]).await;
        assert_eq!((status, text.as_str()), (200, "16:paid"));

        let (status, _) = send("/api/webhook", body, &[("x-signature", "99")]).await;
        assert_eq!(status, 403);
    }

    #[tokio::test]
    async fn json_bodies_may_be_lists_or_single_values() {
        let app = app();

        app.post("/api/import")
            .json(serde_json::json!([{ "sku": "A" }, { "sku": "B" }]))
            .await
            .assert_ok()
            .assert_see("A,B");
        app.post("/api/count").json(serde_json::json!(3)).await.assert_see("3");
    }

    #[tokio::test]
    async fn json_objects_pass_through_the_input_middleware() {
        let (status, text) = send("/api/posts", r#"{"title":"  Hello  ","summary":""}"#, &[]).await;

        assert_eq!(
            (status, text.as_str()),
            (200, r#"Post { title: "Hello", summary: None }"#)
        );
    }

    #[tokio::test]
    async fn json_lists_pass_through_the_input_middleware() {
        let (status, text) = send("/api/import", r#"[{"sku":"  A  "},{"sku":"B "}]"#, &[]).await;
        assert_eq!((status, text.as_str()), (200, "A,B"));

        let (status, text) = send("/api/note", r#""  hello  ""#, &[]).await;
        assert_eq!((status, text.as_str()), (200, r#"Some("hello")"#));

        let (status, text) = send("/api/note", r#""   ""#, &[]).await;
        assert_eq!((status, text.as_str()), (200, "None"));
    }

    #[tokio::test]
    async fn json_list_transforms_respect_except_paths_and_ignore_object_only_transforms() {
        struct AddSource;

        impl Middleware for AddSource {
            async fn handle(&self, mut request: Request, next: Next) -> laravel::Result<Response> {
                request.transform_input(|input| {
                    input.insert("source".to_owned(), serde_json::json!("api"));
                });
                Ok(next.run(request).await)
            }
        }

        let app = Application::configure()
            .replace_env(Env::default())
            .with_middleware(|middleware, _| {
                middleware.replace(laravel::http::middleware::TrimStrings::except(["0.sku", "*.note"]));
            })
            .with_routing(|routing, _| {
                routing.api(|route: &mut Router| {
                    route
                        .post(
                            "/import",
                            |Json(items): Json<Vec<Item>>| async move { format!("{items:?}") },
                        )
                        .middleware(AddSource);
                });
            })
            .create();

        app.post("/api/import")
            .json(serde_json::json!([
                { "sku": "  A  ", "note": "" },
                { "sku": "  B  ", "note": "  hi  " },
            ]))
            .await
            .assert_ok()
            .assert_see(r#"[Item { sku: "  A  ", note: None }, Item { sku: "B", note: Some("  hi  ") }]"#);
    }

    #[tokio::test]
    async fn json_that_doesnt_fit_is_unprocessable_and_other_bodies_are_bad_requests() {
        app()
            .post("/api/import")
            .json(serde_json::json!([{ "sku": "A" }, { "name": "B" }]))
            .await
            .assert_status(422)
            .assert_json(serde_json::json!({
                "message": "The 1.sku field is required.",
                "errors": { "1.sku": ["The 1.sku field is required."] },
            }));

        let (status, _) = send("/api/count", "not json", &[("content-type", "text/plain")]).await;
        assert_eq!(status, 400);
    }

    #[tokio::test]
    async fn forms_are_read_into_types() {
        app()
            .post("/api/signup")
            .form([("name", "Taylor"), ("age", "40"), ("subscribe", "on")])
            .await
            .assert_ok()
            .assert_see("Taylor:40:true");
    }

    #[tokio::test]
    async fn every_field_of_a_form_that_doesnt_fit_is_reported() {
        app()
            .post("/api/signup")
            .form([("age", "forty"), ("subscribe", "maybe")])
            .await
            .assert_status(422)
            .assert_json(serde_json::json!({
                "message": "The name field is required. (and 2 more errors)",
                "errors": {
                    "name": ["The name field is required."],
                    "age": ["The age field must be an integer."],
                    "subscribe": ["The subscribe field must be true or false."],
                },
            }));
    }
}

async fn greeting(request: &Request) -> String {
    #[laravel::query]
    struct Name {
        value: String,
    }

    tokio::task::yield_now().await;

    let name = request.query::<Name>().await.map(|name| name.value).unwrap_or_default();
    format!("Hello, {name}")
}

#[tokio::test]
async fn handlers_can_await_helpers_that_borrow_the_request() {
    use laravel::testing::MakesHttpRequests;

    let app = laravel::Application::configure()
        .replace_env(laravel::config::Env::default())
        .with_routing(|routing, _| {
            routing.api(|route| {
                route.get("/greet", |request: Request| async move { greeting(&request).await });
            });
        })
        .create();

    app.get("/api/greet?value=Taylor").await.assert_see("Hello, Taylor");
}

#[tokio::test]
async fn debug_output_redacts_credentials_and_passwords() {
    let mut request = laravel::http::Request::from_http(
        http::Request::post("/login")
            .header("content-type", "application/x-www-form-urlencoded")
            .header("cookie", "laravel_session=session-id")
            .header("authorization", "Bearer api-token")
            .header("accept", "text/html")
            .body(laravel::axum::body::Body::from(
                "name=Taylor&password=hunter2&current_password=swordfish",
            ))
            .unwrap(),
    );
    request.load_input().await.unwrap();

    let debug = format!("{request:?}");

    let leaked = ["session-id", "api-token", "hunter2", "swordfish"]
        .iter()
        .filter(|secret| debug.contains(**secret))
        .count();
    assert_eq!(leaked, 0, "the debug output shows credentials");
    for shown in ["/login", "Taylor", "text/html", "\"cookie\": \"[redacted]\""] {
        assert!(debug.contains(shown), "the debug output doesn't show {shown}");
    }
}

#[tokio::test]
async fn numbered_input_decodes_into_a_list_in_index_order() {
    #[derive(Debug, PartialEq, Deserialize, laravel::validation::Validate)]
    struct Item {
        name: String,
    }

    #[derive(Debug, PartialEq, Deserialize, laravel::validation::Validate)]
    struct Order {
        tags: Vec<String>,
        items: Vec<Item>,
    }

    let mut request = Request::from_http(
        http::Request::post("/orders")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(laravel::axum::body::Body::from(
                "tags[10]=c&tags[2]=b&tags[0]=a&items[1][name]=second&items[0][name]=first",
            ))
            .unwrap(),
    );
    request.load_input().await.unwrap();
    let order: Order = request.parse().unwrap();

    assert_eq!(order.tags, ["a", "b", "c"]);
    assert_eq!(
        order.items,
        [Item { name: "first".into() }, Item { name: "second".into() }]
    );
}

#[tokio::test]
async fn query_drops_invalid_lenient_parameters_and_returns_400_for_required_ones() {
    use laravel::config::session::Driver;
    use laravel::crypt::{Cipher, Encrypter};
    use laravel::http::Query;
    use laravel::testing::MakesHttpRequests;

    #[laravel::query]
    #[derive(Debug)]
    struct Search {
        #[default]
        q: String,
        #[default = 1]
        page: u32,
        status: Option<Status>,
    }

    #[laravel::query]
    #[derive(Debug)]
    struct RequiredSearch {
        status: Status,
        page: u32,
    }

    async fn search(Query(search): Query<Search>) -> laravel::http::Json<serde_json::Value> {
        laravel::http::Json(serde_json::json!({
            "q": search.q,
            "page": search.page,
            "status": search.status.map(|status| format!("{status:?}")),
        }))
    }

    async fn required_search(request: Request) -> laravel::Result<laravel::http::Json<serde_json::Value>> {
        let search: RequiredSearch = request.query().await?;
        Ok(laravel::http::Json(serde_json::json!({
            "page": search.page,
            "status": format!("{:?}", search.status),
        })))
    }

    let app = laravel::Application::configure()
        .replace_env(laravel::config::Env::default())
        .with_config(|config, _| {
            config.app.key = Some(Encrypter::generate_key(Cipher::Aes256Cbc));
            config.session.driver = Driver::Memory;
        })
        .with_routing(|routing, _| {
            routing.web(|route| {
                route.get("/search", search);
                route.get("/required", required_search);
            });
            routing.api(|route| {
                route.get("/search", search);
                route.get("/required", required_search);
            });
        })
        .create();

    app.get("/search?q=&page=")
        .await
        .assert_ok()
        .assert_json(serde_json::json!({ "q": "", "page": 1, "status": null }));

    app.get("/search?q=freight&status=deleted&page=two")
        .await
        .assert_ok()
        .assert_json(serde_json::json!({ "q": "freight", "page": 1, "status": null }));

    app.get("/required?status=deleted&page=two")
        .header("referer", "/required")
        .await
        .assert_status(400);

    app.get("/api/required?status=deleted&page=two")
        .await
        .assert_status(400)
        .assert_json_path("errors.status", serde_json::json!(["The selected status is invalid."]))
        .assert_json_path("errors.page", serde_json::json!(["The page field must be an integer."]));
}
