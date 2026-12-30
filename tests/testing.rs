use crate::support::{awaited_failure, failure, received_cookie};

use bytes::Bytes;
use laravel::Application;
use laravel::axum::body::Body;
use laravel::config::Env;
use laravel::cookie::{Cookie, EncryptCookies};
use laravel::crypt::{Cipher, Encrypter};
use laravel::http::client::Attachment;
use laravel::http::{Json, MiddlewareConfig, Redirect, Request, Response};
use laravel::queue::Queueable;
use laravel::testing::{MakesHttpRequests, TestResponse};
use laravel::time::{Timestamp, ToSpan};
use laravel::validation::InvalidInput;
use rstest::rstest;
use serde_json::{Value, json};

async fn home() -> &'static str {
    "home"
}

#[derive(serde::Deserialize, laravel::validation::Validate)]
struct Title {
    #[serde(default)]
    title: String,
}

#[derive(serde::Deserialize, laravel::validation::Validate)]
struct Name {
    #[serde(default)]
    name: String,
}

async fn echo(request: Request) -> laravel::Result<String> {
    Ok(format!("{} {}", request.method(), request.parse::<Title>()?.title))
}

#[derive(serde::Deserialize, laravel::validation::Validate)]
#[validate(anyone)]
struct Avatar {
    avatar: Option<laravel::http::UploadedFile>,
}

async fn upload(request: Request) -> laravel::Result<Json<Value>> {
    let avatar = request.validate::<Avatar>().await?.avatar;
    Ok(Json(json!({
        "file": avatar.map(|file| file.client_name().to_owned()),
        "input": request.parse::<serde_json::Map<String, Value>>()?,
    })))
}

async fn created(request: Request) -> laravel::Result<String> {
    Ok(request.session()?.get::<String>("status").unwrap_or_default())
}

async fn broken() -> Body {
    Body::from_stream(futures_util::stream::iter([
        Ok(Bytes::from_static(b"first chunk")),
        Err(std::io::Error::other("the disk is gone")),
    ]))
}

async fn theme(request: Request) -> String {
    request.cookie("theme").unwrap_or_else(|| "none".to_owned())
}

fn app() -> Application {
    Application::configure()
        .replace_env(Env::from_iter([("APP_ENV", "testing")]))
        .with_config(|config, _| {
            config.app.key = Some(Encrypter::generate_key(Cipher::Aes256Cbc));
        })
        .with_routing(|routing, _| {
            routing
                .web(|route| {
                    route.get("/", home);
                    route.get("/redirect/route", || async { Redirect::route(home, ()) });
                    route.get("/redirect/slash", || async { Redirect::to("/") });
                    route.get("/redirect/url", || async {
                        Redirect::to(laravel::url::to("/dashboard"))
                    });
                    route.get("/redirect/login", || async {
                        Redirect::to(laravel::url::to("/login?next=http://localhost/dashboard"))
                    });
                    route.get("/redirect/relative", || async { Redirect::to("edit") });
                    route.get("/redirect/away", || async {
                        Redirect::to("https://payments.example.com/")
                    });
                    route.get("/redirect/loop", || async { Redirect::to("/redirect/loop") });
                    route.post("/posts", || async {
                        Redirect::to("/posts/1").with("status", "Post created!")
                    });
                    route.get("/posts/1", created);
                    route.post("/posts/temporary", || async { Redirect::to("/echo").status(307) });
                    route.post("/echo", echo);
                    route.post("/upload", upload);
                    route.get("/redirect/reporting", || async {
                        laravel::report(std::io::Error::other("the mail server is down"));
                        Redirect::to("/")
                    });
                    route.post("/invalid", || async {
                        Redirect::to("/").with_errors(InvalidInput::new().with("title", "The title field is required."))
                    });
                    route.post("/invalid/login", || async {
                        Redirect::to("/").with_errors(
                            InvalidInput::new()
                                .with("email", "These credentials don't match our records.")
                                .for_form("login"),
                        )
                    });
                    route.get("/cookies/set", || async {
                        Response::new("set").with_cookie(("theme", "dark"))
                    });
                    route.get("/cookies/theme", theme);
                    route.post("/cookies/login", || async {
                        Redirect::to("/cookies/welcome")
                            .with_cookie(("remember", "1"))
                            .with_cookie(("theme", "light"))
                            .with_cookie(("tour", "new"))
                    });
                    route.get("/cookies/welcome", || async {
                        Response::new("welcome")
                            .with_cookie(("theme", "dark"))
                            .without_cookie("tour")
                    });
                    route.get("/cookies/all", |request: Request| async move {
                        ["remember", "theme", "tour"]
                            .map(|name| format!("{name}={}", request.cookie(name).unwrap_or_default()))
                            .join(" ")
                    });
                    route.post("/back", || async { Redirect::back() });
                    route.post("/back/invalid/account", |request: Request| async move {
                        let _: ChangePassword = request.validate().await?;

                        Ok::<_, laravel::Error>(
                            Redirect::back()
                                .with_errors(InvalidInput::new().with("account.name", "That name is taken."))
                                .with_input(&request),
                        )
                    });
                    route.post("/back/invalid", |request: Request| async move {
                        Redirect::back()
                            .with_errors(
                                InvalidInput::new().with("email", "The email field must be a valid email address."),
                            )
                            .with_input(&request)
                    });
                    route.get("/redirect/signed", || async {
                        laravel::Result::<_>::Ok(Redirect::to(laravel::url::signed_route(home, ())?))
                    });
                    route.get("/redirect/expiring", || async {
                        laravel::Result::<_>::Ok(Redirect::to(laravel::url::temporary_signed_route(
                            home,
                            1.minute(),
                            (),
                        )?))
                    });
                    route.get("/redirect/forged", || async { Redirect::to("/?signature=forged") });
                    route.post("/cart", |request: Request| async move {
                        request.session()?.put("cart", json!([7, 9]));
                        laravel::Result::<_>::Ok("added")
                    });
                    route.get("/status/{code}", |request: Request| async move {
                        let code: u16 = request.route("code").unwrap().parse().unwrap();
                        http::StatusCode::from_u16(code).unwrap()
                    });
                    route.get("/no-content-with-body", || async {
                        (http::StatusCode::NO_CONTENT, "unexpected")
                    });
                    route.post("/download", || async {
                        laravel::http::Download::new("Résumé 2026.pdf", &b"%PDF-1.7\n%\xff\x80\0"[..])
                    });
                    route.get("/report", || async {
                        laravel::http::Download::new("report; final.csv", "total\n42")
                    });
                    route.get("/inline", || async {
                        Response::new("%PDF").with_header("content-disposition", "inline; filename=\"r.pdf\"")
                    });
                    route.domain("admin.example.com").group(|route| {
                        route.get("/admin", || async { "admin" });
                    });
                })
                .api(|route| {
                    route.get("/list", || async { Json(json!({ "items": [2, 1], "tags": ["rust"] })) });
                    route.get("/cookies/set", || async {
                        Response::new("set").with_cookie(("theme", "dark"))
                    });
                    route.get("/cookies/forget", || async {
                        Response::new("forgotten").without_cookie("theme")
                    });
                    route.get("/cookies/until-tomorrow", || async {
                        Response::new("set").with_cookie(Cookie::new("theme", "dark").expires(laravel::now() + 1.day()))
                    });
                    route.get("/cookies/theme", theme);
                    route.get("/users", || async {
                        Json(json!({
                            "data": [
                                { "id": 1, "name": "Taylor", "team": { "id": 7, "name": "Laravel" } },
                                { "id": 2, "name": "Abigail", "team": null },
                            ],
                            "meta": { "total": 2, "next": null },
                        }))
                    });
                    route.get("/broken", broken);
                    route.post("/invalid", || async {
                        let errors = json!({ "email": ["The email field must be a valid email address."] });
                        (
                            http::StatusCode::UNPROCESSABLE_ENTITY,
                            Json(json!({ "errors": errors })),
                        )
                    });
                })
                .routes(|route| {
                    route.get("/plain/cookies/theme", theme);
                    route.post("/plain/body", |request: Request| async move {
                        format!(
                            "{} {} {}",
                            request.header("content-type").unwrap_or_default(),
                            request.header("accept").unwrap_or_default(),
                            request.parse::<Name>().map(|input| input.name).unwrap_or_default()
                        )
                    });
                    route.get("/plain/long", || async { format!("a{}", "é".repeat(2000)) });
                });
        })
        .with_middleware(|middleware, _| {
            middleware.trust_proxies(["10.0.0.0/8"]);
        })
        .create()
}

#[rstest]
#[case::in_order(json!({ "items": [2, 1] }), true)]
#[case::leading_items(json!({ "items": [2] }), true)]
#[case::any_list(json!({ "items": [] }), true)]
#[case::repeated(json!({ "items": [2, 2] }), false)]
#[case::more_items(json!({ "items": [2, 1, 0] }), false)]
#[tokio::test]
async fn json_lists_match_item_by_item_from_the_first(#[case] expected: Value, #[case] matches: bool) {
    let response = app().get("/api/list").await;

    if matches {
        response.assert_json(expected);
    } else {
        let message = failure(|| {
            response.assert_json(expected);
        });
        assert!(message.contains("expected the JSON response to contain"), "{message}");
    }
}

#[tokio::test]
async fn exact_json_has_nothing_more_or_less() {
    let response = app().get("/api/list").await;

    response.assert_exact_json(json!({ "tags": ["rust"], "items": [2, 1] }));
    let extra_key = failure(|| {
        response.assert_exact_json(json!({ "items": [2, 1] }));
    });
    let fewer_items = failure(|| {
        response.assert_exact_json(json!({ "items": [2], "tags": ["rust"] }));
    });
    let reordered = failure(|| {
        response.assert_exact_json(json!({ "items": [1, 2], "tags": ["rust"] }));
    });

    assert!(extra_key.contains("but it has `tags` too"), "{extra_key}");
    assert!(fewer_items.contains("but `items` has 2 items, not 1"), "{fewer_items}");
    assert!(reordered.contains("but `items.0` is 2"), "{reordered}");
}

#[tokio::test]
async fn json_counts_items_at_the_top_or_a_path() {
    let response = app().get("/api/list").await;

    response
        .assert_json_count(2)
        .assert_json_count_at("items", 2)
        .assert_json_count_at("tags", 1);
    let wrong_count = failure(|| {
        response.assert_json_count_at("tags", 2);
    });
    let missing = failure(|| {
        response.assert_json_count_at("users", 0);
    });
    let scalar = failure(|| {
        response.assert_json_count_at("items.0", 1);
    });

    assert!(
        wrong_count.contains("expected `tags` of the JSON response to have 2 items, but it has 1"),
        "{wrong_count}"
    );
    assert!(missing.contains("but it's missing"), "{missing}");
    assert!(scalar.contains("but it's 2"), "{scalar}");
}

#[tokio::test]
async fn similar_json_has_lists_in_any_order() {
    let response = app().get("/api/list").await;

    response.assert_similar_json(json!({ "items": [1, 2], "tags": ["rust"] }));
    let fewer_items = failure(|| {
        response.assert_similar_json(json!({ "items": [1], "tags": ["rust"] }));
    });

    assert!(
        fewer_items.contains("expected the JSON response to be, with lists in any order"),
        "{fewer_items}"
    );
}

#[tokio::test]
async fn json_failures_point_at_the_difference() {
    let response = app().get("/api/list").await;

    let reordered = failure(|| {
        response.assert_json(json!({ "items": [1, 2] }));
    });
    let missing = failure(|| {
        response.assert_json(json!({ "name": "Taylor" }));
    });
    let longer = failure(|| {
        response.assert_json(json!({ "tags": ["rust", "laravel"] }));
    });

    assert!(reordered.contains("but `items.0` is 2, in:"), "{reordered}");
    assert!(reordered.ends_with("200 OK"), "{reordered}");
    assert!(missing.contains("but `name` is missing"), "{missing}");
    assert!(longer.contains("but `tags.1` is missing"), "{longer}");
}

#[tokio::test]
async fn json_failures_on_other_responses_show_the_response() {
    let response = app().get("/redirect/slash").await;

    let message = failure(|| {
        response.json();
    });

    assert!(message.starts_with("expected a JSON response"), "{message}");
    assert!(message.contains("302 Found, redirecting to /"), "{message}");
}

#[rstest]
#[case::route_to_path("/redirect/route", "/")]
#[case::path_to_url("/redirect/slash", "http://localhost")]
#[case::query_holding_a_url("/redirect/login", "/login?next=http://localhost/dashboard")]
#[case::relative_to_the_page("/redirect/relative", "/redirect/edit")]
#[tokio::test]
async fn redirects_match_however_the_url_is_written(#[case] uri: &str, #[case] expected: &str) {
    app().get(uri).await.assert_redirect_to(expected);
}

#[tokio::test]
async fn redirects_to_the_root_route_match_paths_to_it() {
    app().get("/redirect/slash").await.assert_redirect_to_route(home, ());
}

#[rstest]
#[case::another_host("https://example.com/dashboard")]
#[case::another_scheme("https://localhost/dashboard")]
#[case::another_port("http://localhost:8080/dashboard")]
#[case::another_path("/home")]
#[tokio::test]
async fn redirects_elsewhere_dont_match(#[case] expected: &str) {
    let response = app().get("/redirect/url").await;

    let message = failure(|| {
        response.assert_redirect_to(expected);
    });

    assert!(
        message.contains("but it redirects to http://localhost/dashboard"),
        "{message}"
    );
}

#[tokio::test]
async fn redirects_to_another_host_dont_match_paths() {
    let response = app().get("/redirect/away").await;

    let message = failure(|| {
        response.assert_redirect_to("/");
    });

    assert!(
        message.starts_with(
            "expected a redirect to http://localhost/, but it redirects to https://payments.example.com/\n"
        ),
        "{message}"
    );
}

#[tokio::test]
async fn redirect_paths_are_where_the_application_saw_the_request() {
    let app = app();

    app.get("/redirect/url")
        .header("x-forwarded-host", "evil.example.com")
        .await
        .assert_redirect_to("/dashboard")
        .assert_redirect_to("http://localhost/dashboard");
    app.get("/redirect/url")
        .with_ip([10, 0, 0, 1])
        .header("x-forwarded-proto", "https")
        .header("x-forwarded-host", "app.example.com")
        .await
        .assert_redirect_to("/dashboard")
        .assert_redirect_to("https://app.example.com/dashboard");
}

#[tokio::test]
async fn absolute_urls_are_requested_at_their_host() {
    let app = app();

    app.get("http://admin.example.com/admin")
        .await
        .assert_ok()
        .assert_see("admin");
    app.get("/admin").await.assert_not_found();
}

#[tokio::test]
async fn paths_are_requested_at_the_apps_scheme_host_and_port() {
    let app = Application::configure()
        .replace_env(Env::from_iter([
            ("APP_ENV", "testing"),
            ("APP_URL", "https://example.com:8443"),
        ]))
        .with_routing(|routing, _| {
            routing.routes(|route| {
                route.get("/where", |request: Request| async move {
                    format!("{} {}", request.is_secure(), request.url())
                });
                route.get("/start", || async { Redirect::to(laravel::url::to("/where")) });
            });
        })
        .create();

    app.get("/where")
        .await
        .assert_see("true https://example.com:8443/where");
    app.get("/start")
        .follow_redirects()
        .await
        .assert_see("true https://example.com:8443/where");
    app.get("http://example.com/where")
        .await
        .assert_see("false http://example.com/where");
}

#[tokio::test]
async fn redirects_are_followed_with_the_session() {
    app()
        .post("/posts")
        .form([("title", "Hello")])
        .follow_redirects()
        .await
        .assert_ok()
        .assert_see("Post created!");
}

#[tokio::test]
async fn temporary_redirects_repeat_the_method_and_body() {
    app()
        .post("/posts/temporary")
        .form([("title", "Hello")])
        .follow_redirects()
        .await
        .assert_see("POST Hello");
}

#[tokio::test]
async fn redirects_elsewhere_arent_followed() {
    app()
        .get("/redirect/away")
        .follow_redirects()
        .await
        .assert_redirect_to("https://payments.example.com/");
}

#[tokio::test]
async fn errors_reported_on_the_way_are_reported() {
    app()
        .get("/redirect/reporting")
        .follow_redirects()
        .await
        .assert_see("home")
        .assert_reported::<std::io::Error>();
}

#[tokio::test]
async fn redirects_are_followed_at_the_scheme_they_go_to() {
    let app = Application::configure()
        .replace_env(Env::from_iter([("APP_ENV", "testing")]))
        .with_routing(|routing, _| {
            routing.routes(|route| {
                route.get("/start", || async { Redirect::to("/landing") });
                route.get("/landing", || async { laravel::url::to("/") });
            });
        })
        .create();

    app.get("https://localhost/start")
        .follow_redirects()
        .await
        .assert_ok()
        .assert_see("https://localhost");
}

#[tokio::test]
async fn errors_rendered_as_the_redirect_are_reported() {
    let app = Application::configure()
        .replace_env(Env::from_iter([("APP_ENV", "testing")]))
        .with_routing(|routing, _| {
            routing.routes(|route| {
                route.get("/", home);
                route.get("/checkout", || async {
                    Err::<String, _>(laravel::Error::from(std::io::Error::other("the gateway is down")))
                });
            });
        })
        .with_errors(|errors, _| {
            errors.render(|_: &std::io::Error, _, _| Some(Redirect::to("/")));
        })
        .create();

    app.get("/checkout")
        .follow_redirects()
        .await
        .assert_see("home")
        .assert_reported::<std::io::Error>();
}

#[derive(Debug, thiserror::Error)]
#[error("the card was declined")]
struct CardDeclined;

#[derive(Debug, thiserror::Error)]
#[error("the checkout failed")]
struct CheckoutFailed(#[source] CardDeclined);

#[derive(Queueable)]
struct ChargeCard;

#[laravel::queue::job]
impl ChargeCard {
    async fn handle(self) -> laravel::Result<()> {
        Err(CheckoutFailed(CardDeclined).into())
    }
}

#[tokio::test]
async fn errors_kept_as_a_source_match_every_error_assertion() {
    use laravel::testing::RunsJobs;

    let app = Application::configure()
        .replace_env(Env::from_iter([("APP_ENV", "testing")]))
        .with_routing(|routing, _| {
            routing.routes(|route| {
                route.get("/checkout", || async {
                    Err::<String, _>(laravel::Error::from(CheckoutFailed(CardDeclined)))
                });
            });
        })
        .create();

    app.get("/checkout")
        .await
        .assert_error::<CardDeclined>()
        .assert_reported::<CardDeclined>();
    app.job(ChargeCard).await.assert_failed_with::<CardDeclined>();
}

#[tokio::test]
async fn uris_without_a_leading_slash_are_paths() {
    let app = app();

    app.get("cookies/theme").await.assert_ok().assert_see("none");
    app.get("api/list?page=2")
        .await
        .assert_ok()
        .assert_json(json!({ "tags": ["rust"] }));
    app.get("").await.assert_ok().assert_see("home");
    app.get("http://localhost/cookies/theme")
        .await
        .assert_ok()
        .assert_see("none");
}

#[test]
#[should_panic(expected = "the test request URI `/search?q=two words` is invalid")]
fn invalid_uris_fail_when_the_request_is_made() {
    let _ = app().get("/search?q=two words");
}

#[tokio::test]
async fn removed_cookies_arent_sent_back() {
    let app = app();
    let set = app.get("/api/cookies/set").await;
    let forget = app.get("/api/cookies/forget").await;

    app.get("/api/cookies/theme")
        .with_cookies_from(&set)
        .await
        .assert_see("dark");
    app.get("/api/cookies/theme")
        .with_cookies_from(&set)
        .with_cookies_from(&forget)
        .await
        .assert_see("none");
}

#[rstest]
#[case::web("/theme", |_: &mut MiddlewareConfig| {})]
#[case::api("/api/theme", |_: &mut MiddlewareConfig| {})]
#[case::no_group("/plain/theme", |_: &mut MiddlewareConfig| {})]
#[case::excepted("/theme", |middleware: &mut MiddlewareConfig| {
    middleware.replace(EncryptCookies::except(["theme"]));
})]
#[case::not_encrypted("/theme", |middleware: &mut MiddlewareConfig| {
    middleware.remove::<EncryptCookies>();
})]
#[case::global("/plain/theme", |middleware: &mut MiddlewareConfig| {
    middleware.remove::<EncryptCookies>().append(EncryptCookies::default());
})]
#[tokio::test]
async fn cookies_are_read_as_given_however_the_application_encrypts_them(
    #[case] uri: &str,
    #[case] configure: fn(&mut MiddlewareConfig),
) {
    let app = Application::configure()
        .replace_env(Env::from_iter([("APP_ENV", "testing")]))
        .with_config(|config, _| {
            config.app.key = Some(Encrypter::generate_key(Cipher::Aes256Cbc));
        })
        .with_routing(|routing, _| {
            routing
                .web(|route| {
                    route.get("/theme", theme);
                })
                .api(|route| {
                    route.get("/theme", theme);
                })
                .routes(|route| {
                    route.get("/plain/theme", theme);
                });
        })
        .with_middleware(move |middleware, _| configure(middleware))
        .create();

    app.get(uri).cookie("theme", "dark").await.assert_see("dark");
}

#[tokio::test]
async fn followed_redirects_send_back_every_cookie_set_on_the_way() {
    let app = app();
    let welcome = app.post("/cookies/login").follow_redirects().await;

    welcome.assert_see("welcome").assert_cookie("theme", "dark");
    assert!(welcome.cookie("remember").is_none());
    app.get("/cookies/all")
        .with_cookies_from(&welcome)
        .await
        .assert_see("remember=1 theme=dark tour=");
}

#[tokio::test]
async fn given_cookies_win_over_replayed_ones() {
    let app = app();
    let welcome = app.post("/cookies/login").follow_redirects().await;

    app.get("/cookies/all")
        .cookie("theme", "blue")
        .cookie("tour", "seen")
        .with_cookies_from(&welcome)
        .await
        .assert_see("remember=1 theme=blue tour=seen");
    app.get("/cookies/all")
        .with_cookies_from(&welcome)
        .cookie("theme", "blue")
        .await
        .assert_see("remember=1 theme=blue tour=");
}

#[rstest]
#[case::encrypted("/cookies/set", false)]
#[case::plain("/api/cookies/set", true)]
#[tokio::test]
async fn cookies_are_asserted_as_the_application_set_them(#[case] uri: &str, #[case] plain: bool) {
    let response = app().get(uri).await;

    assert_eq!(received_cookie(&response, "theme").as_deref() == Some("dark"), plain);
    assert_eq!(response.cookie("theme").as_deref(), Some("dark"));
    response.assert_cookie("theme", "dark");
    let message = failure(|| {
        response.assert_cookie("theme", "light");
    });

    assert!(
        message.starts_with("expected the `theme` cookie to be `light`, but it's `dark`\n"),
        "{message}"
    );
}

#[tokio::test]
async fn removed_cookies_are_expired() {
    let app = app();
    let forget = app.get("/api/cookies/forget").await;
    let set = app.get("/api/cookies/set").await;

    forget.assert_cookie_expired("theme");
    let removed = failure(|| {
        forget.assert_cookie("theme", "");
    });
    let kept = failure(|| {
        set.assert_cookie_expired("theme");
    });

    assert!(removed.contains("but the response removes it"), "{removed}");
    assert!(kept.contains("but it sets it"), "{kept}");
}

#[tokio::test]
async fn cookies_expire_at_the_applications_time() {
    let app = app();
    app.travel_to(Timestamp::from_second(1_704_067_200).unwrap());

    let set = app.get("/api/cookies/until-tomorrow").await;

    set.assert_cookie("theme", "dark");
    app.get("/api/cookies/theme")
        .with_cookies_from(&set)
        .await
        .assert_see("dark");

    app.travel(2.days());
    set.assert_cookie("theme", "dark");
    app.get("/api/cookies/theme")
        .with_cookies_from(&set)
        .await
        .assert_see("none");
}

#[rstest]
#[case::quotes("my \"best\" photo.gif", "my %22best%22 photo.gif")]
#[case::line_breaks("two\r\nlines.gif", "two%0D%0Alines.gif")]
#[tokio::test]
async fn multipart_names_arrive_escaped_as_a_browser_sends_them(#[case] name: &str, #[case] received: &str) {
    app()
        .post("/upload")
        .attach("avatar", Attachment::from_data("GIF89a", name))
        .form([(name, "He said \"hi\"")])
        .await
        .assert_ok()
        .assert_exact_json(json!({ "file": received, "input": { received: "He said \"hi\"" } }));
}

#[tokio::test]
async fn bodies_that_fail_part_way_can_be_asserted() {
    let app = app();
    let broken = app.get("/api/broken").await;
    let complete = app.get("/").await;

    broken.assert_ok().assert_body_failed();
    assert_eq!(broken.text(), "first chunk");
    let message = failure(|| {
        complete.assert_body_failed();
    });

    assert!(message.starts_with("expected the body to fail part way"), "{message}");
}

#[tokio::test]
async fn validation_messages_are_matched_by_part() {
    app()
        .post("/invalid")
        .await
        .assert_invalid_messages(&[("title", "required"), ("title", "The title field")]);
    app()
        .post("/api/invalid")
        .await
        .assert_invalid_messages(&[("email", "valid email address")]);

    let response = app().post("/invalid").await;
    let other_text = failure(|| {
        response.assert_invalid_messages(&[("title", "at least 3 characters")]);
    });
    let other_field = failure(|| {
        response.assert_invalid_messages(&[("body", "required")]);
    });

    assert!(
        other_text.starts_with("expected a validation error for `title` containing `at least 3 characters`"),
        "{other_text}"
    );
    assert!(other_text.contains("The title field is required."), "{other_text}");
    assert!(
        other_field.starts_with("expected a validation error for `body`"),
        "{other_field}"
    );
}

#[tokio::test]
async fn session_validation_failures_show_the_errors() {
    let app = app();
    let response = app.post("/invalid").await;

    response.assert_invalid(&["title"]);
    let invalid = failure(|| {
        response.assert_invalid(&["body"]);
    });
    let valid = failure(|| {
        response.assert_valid(&[]);
    });
    let redirect = failure(|| {
        response.assert_redirect_to("/dashboard");
    });

    for message in [invalid, valid, redirect] {
        assert!(message.contains("The title field is required."), "{message}");
    }
}

#[tokio::test]
async fn named_form_errors_are_asserted_in_their_form() {
    let response = app().post("/invalid/login").from("/").await;

    response.assert_invalid_in("login", &["email"]);
    let message = failure(|| {
        response.assert_invalid(&["email"]);
    });
    let without_errors = failure(|| {
        response.assert_redirect_back_without_errors();
    });

    assert!(
        message.contains(
            "expected validation errors, but the `login` form has some: use `assert_invalid_in(\"login\", ..)`"
        ),
        "{message}"
    );
    assert!(
        without_errors.contains("unexpected validation errors in the `login` form"),
        "{without_errors}"
    );
}

#[tokio::test]
async fn failures_show_the_page_rather_than_its_head() {
    let response = app().get("/missing").await;

    let message = failure(|| {
        response.assert_ok();
    });

    assert!(
        message.starts_with("expected status 200 OK, got 404 Not Found\n"),
        "{message}"
    );
    assert!(message.contains("\n<body"), "{message}");
    assert!(!message.contains("<style"), "{message}");
    assert!(
        message.ends_with("The error: Not Found (laravel::error::HttpError)"),
        "{message}"
    );
}

#[tokio::test]
async fn failures_name_a_server_error_without_its_debug_page() {
    let app = Application::configure()
        .replace_env(Env::from_iter([("APP_DEBUG", "true")]))
        .with_routing(|routing, _| {
            routing.routes(|route| {
                route.get("/", || async {
                    Err::<(), _>(laravel::abort_with(500, "the disk is gone"))
                });
            });
        })
        .create();
    let response = app.get("/").await;

    let message = failure(|| {
        response.assert_ok();
    });

    assert_eq!(
        message,
        "expected status 200 OK, got 500 Internal Server Error\n\n500 Internal Server Error\n\nThe error: the disk is gone (laravel::error::HttpError)"
    );
}

#[tokio::test]
async fn requests_send_built_headers_cookies_and_bearer_tokens() {
    let app = Application::configure()
        .replace_env(Env::default())
        .with_routing(|routing, _| {
            routing.api(|route| {
                route.get("/whoami", |request: Request| async move {
                    let header = |name| request.header(name).unwrap_or_default().to_owned();
                    format!(
                        "{} {} {}",
                        header("authorization"),
                        header("x-team"),
                        request.cookie("team").unwrap_or_default()
                    )
                });
            });
        })
        .create();
    let team = 7;

    app.get("/api/whoami")
        .token(format!("token-{team}"))
        .header("x-team", format!("team-{team}"))
        .cookie("team", team.to_string())
        .await
        .assert_see("Bearer token-7 team-7 7");
}

#[cfg(feature = "inertia")]
#[tokio::test]
async fn inertia_assertions_on_other_responses_show_the_response() {
    let response = app().get("/redirect/url").await;

    let message = failure(|| {
        response.assert_inertia();
    });

    assert!(
        message.starts_with("expected an Inertia page\n\n302 Found, redirecting to http://localhost/dashboard"),
        "{message}"
    );
}

#[tokio::test]
async fn seen_text_matches_escaped_values_and_a_templates_own_text() {
    let app = Application::configure()
        .replace_env(Env::default())
        .with_routing(|routing, _| {
            routing.routes(|route| {
                route.get("/", || async {
                    laravel::axum::response::Html("<p>O&#039;Reilly &amp; Sons</p><p>Don't wait</p>")
                });
            });
        })
        .create();

    let response = app.get("/").await;
    response
        .assert_see("O'Reilly & Sons")
        .assert_see("Don't wait")
        .assert_see_in_order(&["O'Reilly", "Don't"])
        .assert_dont_see("O'Reilly & Daughters")
        .assert_see_html("<p>O&#039;Reilly")
        .assert_dont_see_html("O'Reilly");

    let message = failure(|| {
        response.assert_see_in_order(&["Don't", "O'Reilly"]);
    });
    assert!(message.contains("not `O'Reilly` after those before it"), "{message}");
}

fn page(markup: &'static str) -> Application {
    Application::configure()
        .replace_env(Env::default())
        .with_routing(move |routing, _| {
            routing.routes(move |route| {
                route.get("/", move || async move { laravel::axum::response::Html(markup) });
            });
        })
        .create()
}

const TEAM_PAGE: &str = concat!(
    "<?xml version=\"1.0\"?>\n",
    "<!DOCTYPE html>\n",
    "<title>Team</title>\n",
    "<h1>Taylor\n    <em>Otwell</em></h1>\n",
    "<p>O&#039;Reilly&nbsp;&amp; Sons</p>\n",
    "<p>1 < 2 and a <3 b</p>\n",
    "<!-- Draft > hidden -->\n",
    "<a title=\"a > b\">Link</a>\n",
    "<p>&lt;b&gt;bold&lt;/b&gt;</p>\n",
    "<p>One</p><p>Two</p>\n",
    "<script>let total = 1;</script>\n",
);

#[tokio::test]
async fn seen_text_ignores_tags_and_reads_references_and_whitespace_as_a_browser_shows_them() {
    let response = page(TEAM_PAGE).get("/").await;

    response
        .assert_see_text("Taylor Otwell")
        .assert_see_text("Taylor   Otwell")
        .assert_see_text("O'Reilly & Sons")
        .assert_see_text("1 < 2 and a <3 b")
        .assert_see_text("Link")
        .assert_see_text("<b>bold</b>")
        .assert_see_text("OneTwo")
        .assert_see_text("Team")
        .assert_see_text("let total = 1;")
        .assert_see_text("");

    let missing = failure(|| {
        response.assert_see_text("Taylor Swift");
    });
    assert!(
        missing.starts_with("expected the response to contain the text `Taylor Swift`\n\n200 OK"),
        "{missing}"
    );
    let joined = failure(|| {
        response.assert_see_text("One Two");
    });
    assert!(joined.contains("the text `One Two`"), "{joined}");
}

#[tokio::test]
async fn unseen_text_is_text_the_body_doesnt_show() {
    let response = page(TEAM_PAGE).get("/").await;

    response
        .assert_dont_see_text("Taylor Swift")
        .assert_dont_see_text("Draft")
        .assert_dont_see_text("hidden")
        .assert_dont_see_text("DOCTYPE")
        .assert_dont_see_text("xml version")
        .assert_dont_see_text("a > b")
        .assert_dont_see_text("b\">")
        .assert_dont_see_text("<em>")
        .assert_dont_see_text(" ");

    let shown = failure(|| {
        response.assert_dont_see_text("Taylor Otwell");
    });
    assert!(
        shown.starts_with("expected the response not to contain the text `Taylor Otwell`\n\n200 OK"),
        "{shown}"
    );

    page("<p>Shown</p><!-- never closed <p>Hidden</p>")
        .get("/")
        .await
        .assert_see_text("Shown")
        .assert_dont_see_text("Hidden");
    page("<p>Shown</p><a title=\"never closed>Hidden</a>")
        .get("/")
        .await
        .assert_see_text("Shown")
        .assert_dont_see_text("Hidden");
}

#[tokio::test]
async fn text_seen_in_order_is_sought_after_the_text_before_it() {
    let response = page(TEAM_PAGE).get("/").await;

    response.assert_see_text_in_order(&["Taylor Otwell", "", "O'Reilly", "Link"]);

    let out_of_order = failure(|| {
        response.assert_see_text_in_order(&["Link", "Taylor Otwell"]);
    });
    assert!(
        out_of_order.contains("not `Taylor Otwell` after those before it"),
        "{out_of_order}"
    );
    let once = failure(|| {
        response.assert_see_text_in_order(&["Taylor", "Taylor"]);
    });
    assert!(once.contains("not `Taylor` after those before it"), "{once}");
}

#[track_caller]
fn assert_failed_at(message: &str, reason: &str, line: u32) {
    assert!(message.contains(reason), "{message}");
    assert!(message.contains(&format!("\n\nat {}:{line}:", file!())), "{message}");
}

#[tokio::test]
async fn awaited_request_failures_say_why_and_name_the_line_that_made_the_request() {
    let app = app();

    let line = line!() + 1;
    let message = awaited_failure(app.get("/redirect/loop").follow_redirects()).await;
    assert_failed_at(&message, "followed 10 redirects without arriving at a page", line);

    let line = line!() + 2;
    let message = awaited_failure(
        app.post("/echo")
            .json(json!({ "title": "Hello" }))
            .attach("avatar", Attachment::from_data("GIF89a", "taylor.gif")),
    )
    .await;
    assert_failed_at(&message, "files can't be attached to a JSON or raw body", line);

    let line = line!() + 1;
    let message = awaited_failure(app.post("/echo").attach("avatar", Attachment::from_path("missing.gif"))).await;
    assert_failed_at(&message, "missing.gif", line);

    let line = line!() + 1;
    let message = awaited_failure(app.get("/api/broken")).await;
    assert_failed_at(
        &message,
        "the response's body failed: the disk is gone; use `assert_body_failed()`",
        line,
    );

    let failing = Application::configure()
        .replace_env(Env::default())
        .booted(|_| async { Err(laravel::Error::from(std::io::Error::other("no database"))) })
        .create();
    let line = line!() + 1;
    let message = awaited_failure(failing.get("/")).await;
    assert_failed_at(&message, "no database", line);
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Note {
    #[serde(skip_serializing)]
    text: String,
}

#[derive(Queueable)]
struct Lossy {
    note: Note,
}

#[laravel::queue::callback]
impl Lossy {
    async fn then(self, _batch: &laravel::queue::Batch) -> laravel::Result<()> {
        Err(laravel::abort_with(500, self.note.text))
    }
}

#[tokio::test]
async fn test_callbacks_fail_when_a_worker_couldnt_decode_them() {
    use laravel::testing::RunsJobs;

    let app = Application::configure().replace_env(Env::default()).create();

    let note = Note { text: "kept".into() };
    let error = app.callback(Lossy { note }).then().await.unwrap_err();

    assert!(
        error.to_string().contains("field `note`: missing field `text`"),
        "{error}"
    );
}

#[derive(Queueable)]
struct FinishedCheck;

#[laravel::queue::callback]
impl FinishedCheck {
    async fn finally(self, batch: &laravel::queue::Batch) -> laravel::Result<()> {
        if batch.is_finished() {
            Ok(())
        } else {
            Err(laravel::abort_with(500, "unfinished"))
        }
    }
}

#[tokio::test]
async fn test_callbacks_see_a_batch_whose_jobs_have_all_run_as_finished() {
    use laravel::testing::RunsJobs;

    let app = Application::configure().replace_env(Env::default()).create();

    app.callback(FinishedCheck)
        .total_jobs(3)
        .failed_jobs(1)
        .finally()
        .await
        .unwrap();
    let unfinished = app
        .callback(FinishedCheck)
        .total_jobs(3)
        .failed_jobs(1)
        .pending_jobs(2)
        .finally()
        .await;
    assert!(unfinished.is_err());
}

#[tokio::test]
async fn json_and_form_bodies_arrive_with_their_content_types() {
    let app = app();

    app.post("/plain/body")
        .json(json!({ "name": "Taylor & Abigail" }))
        .await
        .assert_see("application/json application/json Taylor & Abigail");
    app.post("/plain/body")
        .form([("name", "Taylor & Abigail")])
        .await
        .assert_see("application/x-www-form-urlencoded  Taylor & Abigail");
}

#[tokio::test]
async fn failures_show_short_bodies_whole_and_cut_long_ones_at_a_character() {
    let app = app();

    let short = app.get("/plain/cookies/theme").await;
    let message = failure(|| {
        short.assert_not_found();
    });
    assert!(message.ends_with("\n\n200 OK\nnone"), "{message}");

    let long = app.get("/plain/long").await;
    let message = failure(|| {
        long.assert_not_found();
    });
    assert!(message.ends_with("é…"), "{message}");
}

#[tokio::test]
async fn status_shortcuts_assert_their_status_and_no_other() {
    type Assertion = fn(&TestResponse) -> &TestResponse;

    let app = app();
    let shortcuts: [(u16, Assertion); 17] = [
        (202, TestResponse::assert_accepted),
        (301, TestResponse::assert_moved_permanently),
        (302, TestResponse::assert_found),
        (304, TestResponse::assert_not_modified),
        (307, TestResponse::assert_temporary_redirect),
        (308, TestResponse::assert_permanent_redirect),
        (400, TestResponse::assert_bad_request),
        (402, TestResponse::assert_payment_required),
        (406, TestResponse::assert_not_acceptable),
        (408, TestResponse::assert_request_timeout),
        (409, TestResponse::assert_conflict),
        (410, TestResponse::assert_gone),
        (415, TestResponse::assert_unsupported_media_type),
        (424, TestResponse::assert_failed_dependency),
        (429, TestResponse::assert_too_many_requests),
        (500, TestResponse::assert_internal_server_error),
        (503, TestResponse::assert_service_unavailable),
    ];

    for (status, assertion) in shortcuts {
        assertion(&app.get(format!("/status/{status}")).await);
        let neighbour = app.get(format!("/status/{}", status + 1)).await;
        let message = failure(|| {
            assertion(&neighbour);
        });

        assert!(message.starts_with(&format!("expected status {status}")), "{message}");
    }
}

#[rstest]
#[case::successful(TestResponse::assert_successful, &[200, 204, 299], &[199, 302, 404])]
#[case::client_error(TestResponse::assert_client_error, &[400, 422, 499], &[399, 500])]
#[case::server_error(TestResponse::assert_server_error, &[500, 503, 599], &[499, 200])]
#[tokio::test]
async fn status_classes_assert_any_status_in_their_range(
    #[case] assertion: for<'a> fn(&'a TestResponse) -> &'a TestResponse,
    #[case] inside: &[u16],
    #[case] outside: &[u16],
) {
    let app = app();

    for status in inside {
        assertion(&app.get(format!("/status/{status}")).await);
    }
    for status in outside {
        let response = app.get(format!("/status/{status}")).await;
        let message = failure(|| {
            assertion(&response);
        });
        assert!(message.contains(&format!("status, got {status}")), "{message}");
    }
}

#[tokio::test]
async fn no_content_needs_an_empty_body() {
    let app = app();

    app.get("/status/204").await.assert_no_content();
    let with_body = app.get("/no-content-with-body").await;
    let message = failure(|| {
        with_body.assert_no_content();
    });

    assert!(
        message.starts_with("expected no content, but the body isn't empty"),
        "{message}"
    );
}

#[tokio::test]
async fn redirects_back_go_to_the_page_the_request_came_from() {
    let app = app();

    app.post("/back")
        .from("/posts/1/edit")
        .await
        .assert_found()
        .assert_redirect_back();
    app.post("/back")
        .from("http://localhost/posts?page=2")
        .await
        .assert_redirect_back_without_errors()
        .assert_redirect_contains("page=2");

    let elsewhere = app.get("/redirect/slash").from("/posts/1/edit").await;
    let other_page = failure(|| {
        elsewhere.assert_redirect_back();
    });
    let without_referer = app.post("/back").await;
    let unknown = failure(|| {
        without_referer.assert_redirect_back();
    });
    let not_containing = failure(|| {
        elsewhere.assert_redirect_contains("edit");
    });

    assert!(
        other_page
            .contains("expected a redirect to http://localhost/posts/1/edit, but it redirects to http://localhost/"),
        "{other_page}"
    );
    assert!(unknown.contains("send it `from` the page"), "{unknown}");
    assert!(not_containing.contains("a URL containing `edit`"), "{not_containing}");
}

#[derive(serde::Deserialize, laravel::validation::Validate)]
#[validate(anyone)]
struct ChangePassword {
    account: Account,
}

#[derive(serde::Deserialize, laravel::validation::Validate)]
struct Account {
    #[validate(required)]
    name: String,
    #[validate(required, confirmed)]
    new_password: laravel::hash::Password,
}

#[tokio::test]
async fn redirecting_back_with_the_input_leaves_out_nested_passwords() {
    app()
        .post("/back/invalid/account")
        .from("/account")
        .form([
            ("account[name]", "Taylor"),
            ("account[new_password]", "hunter22"),
            ("account[new_password_confirmation]", "hunter22"),
        ])
        .await
        .assert_redirect_back_with_errors(&["account.name"])
        .assert_session_has_input("account.name", "Taylor")
        .assert_session_missing_input("account.new_password")
        .assert_session_missing_input("account.new_password_confirmation");
}

#[tokio::test]
async fn redirects_back_with_errors_flash_the_errors_and_the_input() {
    let response = app()
        .post("/back/invalid")
        .from("/sign-up")
        .form([("email", "taylor"), ("name", "Taylor"), ("password", "secret")])
        .await;

    response
        .assert_redirect_back_with_errors(&["email"])
        .assert_session_has_input("email", "taylor")
        .assert_session_has_input("name", "Taylor")
        .assert_session_missing_input("password");
    let without_errors = failure(|| {
        response.assert_redirect_back_without_errors();
    });
    let other_field = failure(|| {
        response.assert_redirect_back_with_errors(&["name"]);
    });
    let other_input = failure(|| {
        response.assert_session_has_input("email", "abigail");
    });
    let flashed_input = failure(|| {
        response.assert_session_missing_input("name");
    });

    assert!(
        without_errors.contains("unexpected validation errors for `email`"),
        "{without_errors}"
    );
    assert!(
        other_field.contains("expected validation errors for `name`"),
        "{other_field}"
    );
    assert!(
        other_input.contains(r#"expected the old input `email` to be "abigail", but it's "taylor""#),
        "{other_input}"
    );
    assert!(
        flashed_input.contains(r#"expected no old input `name`, but it's "Taylor""#),
        "{flashed_input}"
    );
}

#[tokio::test]
async fn signed_redirects_need_a_valid_unexpired_signature_for_the_given_route() {
    let app = app();

    let signed = app.get("/redirect/signed").await;
    signed.assert_redirect_to_signed_route(home, ());
    let wrong_route = failure(|| {
        signed.assert_redirect_to_signed_route(created, ());
    });

    let expiring = app.get("/redirect/expiring").await;
    expiring.assert_redirect_to_signed_route(home, ());

    app.travel(2.minutes());
    let expired = failure(|| {
        expiring.assert_redirect_to_signed_route(home, ());
    });
    let forged = app.get("/redirect/forged").await;
    let invalid = failure(|| {
        forged.assert_redirect_to_signed_route(home, ());
    });
    let unsigned = app.get("/redirect/route").await;
    let missing = failure(|| {
        unsigned.assert_redirect_to_signed_route(home, ());
    });

    assert!(
        wrong_route.contains("expected a redirect to a signed URL of http://localhost/posts/1, but"),
        "{wrong_route}"
    );
    assert!(expired.contains("but its signature is expired"), "{expired}");
    assert!(invalid.contains("but its signature is invalid"), "{invalid}");
    assert!(missing.contains("but its signature is invalid"), "{missing}");
}

#[tokio::test]
async fn headers_are_asserted_by_value_presence_or_part_of_their_value() {
    let response = app().get("/api/list").await;

    response
        .assert_header("content-type", "application/json")
        .assert_header_present("content-type")
        .assert_header_contains("content-type", "json");
    let missing = failure(|| {
        response.assert_header("x-missing", "1");
    });
    let absent = failure(|| {
        response.assert_header_present("x-powered-by");
    });
    let other_value = failure(|| {
        response.assert_header_contains("content-type", "html");
    });

    assert!(
        missing.starts_with("expected the `x-missing` header to be `1`, but it's missing\n\n200 OK"),
        "{missing}"
    );
    assert!(absent.contains("expected a `x-powered-by` header"), "{absent}");
    assert!(
        other_value.contains("expected the `content-type` header to contain `html`, but it's `application/json`"),
        "{other_value}"
    );
}

#[tokio::test]
async fn header_contains_checks_every_value_of_a_repeated_header() {
    let app = Application::configure()
        .replace_env(Env::default())
        .with_routing(|routing, _| {
            routing.routes(|route| {
                route.get("/", || async {
                    laravel::axum::http::Response::builder()
                        .header("vary", "Origin")
                        .header("vary", "Accept")
                        .body(Body::empty())
                        .unwrap()
                });
            });
        })
        .create();
    let response = app.get("/").await;

    response
        .assert_header_contains("vary", "Origin")
        .assert_header_contains("vary", "Accept");
    let neither = failure(|| {
        response.assert_header_contains("vary", "Cookie");
    });
    let across = failure(|| {
        response.assert_header_contains("vary", "Origin, Accept");
    });

    assert!(
        neither.starts_with("expected the `vary` header to contain `Cookie`, but it's `Origin` and `Accept`\n\n200 OK"),
        "{neither}"
    );
    assert!(across.contains("to contain `Origin, Accept`"), "{across}");
}

#[tokio::test]
async fn downloads_preserve_their_bytes_and_match_the_exact_file_name() {
    let app = app();

    let download = app.post("/download").await;
    download.assert_ok().assert_download("Résumé 2026.pdf");
    assert_eq!(download.bytes().as_ref(), b"%PDF-1.7\n%\xff\x80\0");
    app.get("/report").await.assert_download("report; final.csv");
    let other_name = failure(|| {
        download.assert_download("Resume 2026.pdf");
    });
    let inline = app.get("/inline").await;
    let not_a_download = failure(|| {
        inline.assert_download("r.pdf");
    });
    let page = app.get("/").await;
    let no_disposition = failure(|| {
        page.assert_download("r.pdf");
    });

    assert!(
        other_name.contains("but it downloads `Résumé 2026.pdf`"),
        "{other_name}"
    );
    assert!(
        not_a_download.contains(r#"its `content-disposition` is `inline; filename="r.pdf"`"#),
        "{not_a_download}"
    );
    assert!(
        no_disposition.contains("the response has no `content-disposition` header"),
        "{no_disposition}"
    );
}

#[tokio::test]
async fn cookies_are_asserted_set_or_not_set_whatever_their_value() {
    let app = app();
    let set = app.get("/cookies/set").await;
    let forgotten = app.get("/api/cookies/forget").await;
    let page = app.get("/").await;

    set.assert_cookie_present("theme");
    page.assert_cookie_missing("theme");
    let removed = failure(|| {
        forgotten.assert_cookie_present("theme");
    });
    let removing = failure(|| {
        forgotten.assert_cookie_missing("theme");
    });
    let setting = failure(|| {
        set.assert_cookie_missing("theme");
    });

    assert!(
        removed.contains("set the `theme` cookie, but it removes it"),
        "{removed}"
    );
    assert!(
        removing.contains("not to set the `theme` cookie, but it removes it"),
        "{removing}"
    );
    assert!(
        setting.contains("not to set the `theme` cookie, but it sets it"),
        "{setting}"
    );
}

#[tokio::test]
async fn session_values_are_asserted_present_or_by_a_check() {
    let response = app().post("/cart").await;

    response
        .assert_session_present("cart")
        .assert_session_present("cart.1")
        .assert_session_where("cart", |cart: Vec<u64>| cart == [7, 9]);
    let missing = failure(|| {
        response.assert_session_present("coupon");
    });
    let failing = failure(|| {
        response.assert_session_where("cart", |cart: Vec<u64>| cart.contains(&8));
    });
    let other_type = failure(|| {
        response.assert_session_where("cart", |_: String| true);
    });

    assert!(missing.contains("expected the session to have `coupon`"), "{missing}");
    assert!(
        failing.contains("expected the session's `cart` to pass the check, but it's [7,9]"),
        "{failing}"
    );
    assert!(other_type.contains("string::String`, but it's [7,9]"), "{other_type}");
}

#[tokio::test]
async fn errors_are_asserted_not_reported_by_type() {
    let response = app().get("/redirect/reporting").await;

    response.assert_not_reported::<std::fmt::Error>();
    let message = failure(|| {
        response.assert_not_reported::<std::io::Error>();
    });

    assert!(
        message.contains("io::error::Error` to be reported, but `the mail server is down` was"),
        "{message}"
    );
}

#[tokio::test]
async fn json_paths_are_asserted_missing_or_by_a_check() {
    let response = app().get("/api/users").await;

    response
        .assert_json_path_where("meta.total", |total: u64| total == 2)
        .assert_json_path_where("data.1.team", |team: Option<Value>| team.is_none())
        .assert_json_path_where("", |_: serde_json::Map<String, Value>| true)
        .assert_json_missing_path("data.2")
        .assert_json_missing_path("data.0.password");
    let null = failure(|| {
        response.assert_json_missing_path("meta.next");
    });
    let failing = failure(|| {
        response.assert_json_path_where("data.0.name", |name: String| name == "Abigail");
    });
    let missing = failure(|| {
        response.assert_json_path_where("data.0.email", |_: String| true);
    });

    assert!(
        null.contains("expected the JSON response to have no `meta.next`, but it's null"),
        "{null}"
    );
    assert!(
        failing.contains(r#"`data.0.name` of the JSON response to pass the check, but it's "Taylor""#),
        "{failing}"
    );
    assert!(
        missing.contains("`data.0.email` of the JSON response to pass the check, but it's missing"),
        "{missing}"
    );
}

#[rstest]
#[case::nested_object(json!({ "name": "Laravel" }), Some("`data.0.team`"))]
#[case::list_item(json!({ "id": 2, "name": "Abigail" }), Some("`data.1`"))]
#[case::part_of_an_item(json!({ "name": "Taylor", "team": { "id": 7 } }), Some("`data.0`"))]
#[case::nested_value(json!(7), Some("`data.0.team.id`"))]
#[case::values_from_two_items(json!({ "id": 1, "name": "Abigail" }), None)]
#[case::other_value(json!({ "name": "Jess" }), None)]
#[tokio::test]
async fn json_fragments_are_found_anywhere(#[case] fragment: Value, #[case] found_at: Option<&str>) {
    let response = app().get("/api/users").await;

    if let Some(location) = found_at {
        response.assert_json_fragment(&fragment);
        let message = failure(|| {
            response.assert_json_missing(&fragment);
        });
        assert!(
            message.contains("expected the JSON response not to contain the fragment"),
            "{message}"
        );
        assert!(message.contains(&format!("but {location} contains it")), "{message}");
    } else {
        response.assert_json_missing(&fragment);
        let message = failure(|| {
            response.assert_json_fragment(&fragment);
        });
        assert!(
            message.contains("expected the JSON response to contain the fragment"),
            "{message}"
        );
    }
}

#[tokio::test]
async fn json_structures_name_keys_with_wildcards_for_items() {
    let response = app().get("/api/users").await;

    response
        .assert_json_structure(json!({ "data": { "*": ["id", "name", "team"] }, "meta": ["total"] }))
        .assert_exact_json_structure(json!({ "data": { "*": ["id", "name", "team"] }, "meta": ["total", "next"] }));
    let missing_in_an_item = failure(|| {
        response.assert_json_structure(json!({ "data": { "*": { "team": ["id"] } } }));
    });
    let missing_key = failure(|| {
        response.assert_json_structure(json!(["data", "links"]));
    });
    let extra_key = failure(|| {
        response.assert_exact_json_structure(json!({ "data": { "*": ["id", "name"] }, "meta": ["total", "next"] }));
    });

    assert!(
        missing_in_an_item.contains("but `data.1.team` is null, not an object with `id`"),
        "{missing_in_an_item}"
    );
    assert!(missing_key.contains("but `links` is missing"), "{missing_key}");
    assert!(extra_key.contains("but it has `data.0.team` too"), "{extra_key}");
}

#[tokio::test]
async fn fluent_json_asserts_on_every_key_unless_told_to_allow_others() {
    let response = app().get("/api/users").await;

    response.assert_json_matches(|json| {
        json.has_count("data", 2)
            .has_count_in("data", 1..=3)
            .first("data", |user| {
                user.equals("id", 1)
                    .equals("name", "Taylor")
                    .missing("password")
                    .scope("team", |team| {
                        team.equals("name", "Laravel").satisfies("id", |id: u64| id == 7)
                    })
            })
            .each("data", |user| user.satisfies("id", |id: u64| id > 0).has("team").etc())
            .scope("meta", |meta| meta.equals("total", 2).has("next"))
    });
    let unexpected_root = failure(|| {
        response.assert_json_matches(|json| json.has("data"));
    });
    let unexpected_in_scope = failure(|| {
        response.assert_json_matches(|json| json.first("data", |user| user.has("id").has("name")).etc());
    });

    assert!(
        unexpected_root.contains("unexpected keys in the JSON: `meta`. Assert on them, or call `etc()` to allow them"),
        "{unexpected_root}"
    );
    assert!(
        unexpected_in_scope.contains("unexpected keys in `data.0`: `data.0.team`"),
        "{unexpected_in_scope}"
    );
}

#[tokio::test]
async fn fluent_json_failures_name_the_full_path() {
    let response = app().get("/api/users").await;

    let wrong_value = failure(|| {
        response.assert_json_matches(|json| json.each("data", |user| user.equals("name", "Taylor").etc()).etc());
    });
    let not_missing = failure(|| {
        response.assert_json_matches(|json| json.scope("meta", |meta| meta.missing("next").etc()).etc());
    });
    let wrong_count = failure(|| {
        response.assert_json_matches(|json| json.has_count("data", 3).etc());
    });
    let not_contained = failure(|| {
        response.assert_json_matches(|json| json.contains("data", json!({ "id": 3 })).etc());
    });

    assert!(
        wrong_value.contains(r#"expected `data.1.name` to be "Taylor", but it's "Abigail""#),
        "{wrong_value}"
    );
    assert!(
        not_missing.contains("expected the JSON to have no `meta.next`, but it's null"),
        "{not_missing}"
    );
    assert!(
        wrong_count.contains("expected `data` to have 3 items, but it has 2"),
        "{wrong_count}"
    );
    assert!(
        not_contained.contains(r#"expected `data` to contain {"id":3}"#),
        "{not_contained}"
    );
}
