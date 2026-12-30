use laravel::Application;
use laravel::config::Env;
use laravel::crypt::{Cipher, Encrypter};
use laravel::http::middleware::{LimitBody, ValidateSignature};
use laravel::http::{Json, Method, Middleware, Next, Redirect, Request, Response};
use laravel::routing::{Params, Router};
use laravel::testing::{MakesConsoleRequests, MakesHttpRequests};
use serde::Deserialize;
use serde_json::json;

fn configure(routes: impl FnOnce(&mut Router) + Send + 'static) -> laravel::foundation::ApplicationBuilder {
    Application::configure()
        .replace_env(Env::from_iter([("APP_ENV", "testing")]))
        .with_config(|config, _| {
            config.app.url = "http://example.com:8000".to_owned();
            config.app.key = Some(Encrypter::generate_key(Cipher::Aes256Cbc));
        })
        .with_routing(move |routing, _| {
            routing.routes(routes);
        })
}

#[derive(Deserialize)]
struct TenantUser {
    account: String,
    user: u64,
}

async fn user(Params(params): Params<TenantUser>, request: Request) -> Json<serde_json::Value> {
    Json(json!({
        "account": params.account,
        "user": params.user,
        "domain": request.current_route().unwrap().domain(),
        "uri": request.current_route().unwrap().uri(),
    }))
}

#[tokio::test]
async fn domains_take_precedence_and_supply_parameters_to_handlers_and_middleware() {
    struct Account;
    impl Middleware for Account {
        async fn handle(&self, request: Request, next: Next) -> laravel::Result<Response> {
            assert_eq!(request.route("account"), Some("acme"));
            assert_eq!(request.route("user"), Some("42"));
            Ok(next.run(request).await)
        }
    }
    let app = configure(|route| {
        route.get("/users/{user}", || async { "generic" });
        route
            .domain("{account}.example.com")
            .middleware(Account)
            .group(|route| {
                route.get("/users/{user}", user);
            });
    })
    .create();
    app.get("/users/42")
        .header("host", "ACME.EXAMPLE.COM:9000")
        .await
        .assert_ok()
        .assert_json(json!({"account": "acme", "user": 42,
            "domain": "{account}.example.com", "uri": "/users/{user}"}));
    for host in [
        "example.com",
        "other.test",
        "deep.acme.example.com",
        "acme.example.com.test",
    ] {
        app.get("/users/42")
            .header("host", host)
            .await
            .assert_ok()
            .assert_see("generic");
    }
}

#[tokio::test]
async fn fixed_domains_and_nested_groups_can_share_paths() {
    let app = configure(|route| {
        route.domain("admin.example.com").prefix("/admin").group(|route| {
            route.get("/", || async { "admin" });
            route.group(|route| {
                route.get("/inherited", || async { "inherited" });
            });
            route.domain("staff.example.com").group(|route| {
                route.get("/", || async { "staff" });
            });
        });
    })
    .create();
    app.get("/admin")
        .header("host", "admin.example.com")
        .await
        .assert_see("admin");
    app.get("/admin/inherited")
        .header("host", "admin.example.com")
        .await
        .assert_see("inherited");
    app.get("/admin")
        .header("host", "staff.example.com")
        .await
        .assert_see("staff");
    app.get("/admin").await.assert_not_found();
}

#[tokio::test]
async fn domains_capture_multiple_labels_before_path_parameters() {
    let app = configure(|route| {
        route.domain("{region}.{account}.example.com").group(|route| {
            route.get(
                "/users/{user}",
                |Params((region, account, user)): Params<(String, String, u64)>| async move {
                    format!("{region}/{account}/{user}")
                },
            );
        });
    })
    .create();
    app.get("/users/42")
        .header("host", "eu.acme.example.com")
        .await
        .assert_see("eu/acme/42");
    app.get("/users/invalid")
        .header("host", "eu.acme.example.com")
        .await
        .assert_not_found();
    app.get("/users/%FF")
        .header("host", "eu.acme.example.com")
        .await
        .assert_not_found();
}

#[derive(Deserialize)]
struct Archive {
    year: Option<u16>,
    month: Option<u8>,
}

async fn archive(Params(params): Params<Archive>, request: Request) -> Json<serde_json::Value> {
    Json(json!({"year": params.year, "month": params.month, "uri": request.current_route().unwrap().uri()}))
}

#[tokio::test]
async fn optional_parameters_are_absent_or_typed_and_keep_the_logical_route() {
    let app = configure(|route| {
        route.get("/archive/{year?}/{month?}", archive);
    })
    .create();
    for (uri, year, month) in [
        ("/archive", None, None),
        ("/archive/2026", Some(2026), None),
        ("/archive/2026/10/", Some(2026), Some(10)),
    ] {
        app.get(uri)
            .await
            .assert_ok()
            .assert_json(json!({"year": year, "month": month,
            "uri": "/archive/{year?}/{month?}"}));
    }
    app.get("/archive/no").await.assert_not_found();
    app.get("/archive/2026/999").await.assert_not_found();
    app.get("/archive/2026/10/extra").await.assert_not_found();
}

#[derive(Deserialize)]
struct ArchiveDate(u16, Option<u8>);

#[tokio::test]
async fn requests_parse_one_route_parameter_like_params() {
    let app = configure(|route| {
        route.get("/teams/{team}/{month?}", |request: Request| async move {
            let team: u64 = request.route_as("team")?;
            let month: Option<u8> = request.route_as("month")?;

            Ok::<_, laravel::Error>(Json(json!([team, month])))
        });
        route.get("/missing/{team}", |request: Request| async move {
            let (error, line) = (request.route_as::<u64>("tema").unwrap_err(), line!());
            let location = error.location().map(|location| (location.file(), location.line()));

            Json(json!([error.status().as_u16(), location, [file!(), line]]))
        });
    })
    .create();

    app.get("/teams/42").await.assert_ok().assert_json(json!([42, null]));
    app.get("/teams/42/10").await.assert_ok().assert_json(json!([42, 10]));
    app.get("/teams/laravel").await.assert_not_found();
    app.get("/teams/42/13x").await.assert_not_found();
    let missing = app.get("/missing/42").await.json();
    assert_eq!(missing[0], 500, "a missing parameter is a mistake in the code");
    assert_eq!(missing[1], missing[2], "the error points at the `route_as` call");
}

#[tokio::test]
async fn absent_optional_parameters_are_none_in_tuples() {
    let app = configure(|route| {
        route.get(
            "/tuple/{year}/{month?}",
            |Params(params): Params<(u16, Option<u8>)>| async move { Json(params) },
        );
        route.get(
            "/both/{year?}/{month?}",
            |Params(params): Params<(Option<u16>, Option<u8>)>| async move { Json(params) },
        );
        route.get(
            "/struct/{year}/{month?}",
            |Params(ArchiveDate(year, month))| async move { Json((year, month)) },
        );
        route.get("/month/{month?}", |Params(month): Params<Option<u8>>| async move {
            Json(month)
        });
    })
    .create();
    app.get("/tuple/2026")
        .await
        .assert_ok()
        .assert_json(json!([2026, null]));
    app.get("/tuple/2026/10")
        .await
        .assert_ok()
        .assert_json(json!([2026, 10]));
    app.get("/tuple/2026/999").await.assert_not_found();
    app.get("/both").await.assert_ok().assert_json(json!([null, null]));
    app.get("/both/2026").await.assert_ok().assert_json(json!([2026, null]));
    app.get("/struct/2026")
        .await
        .assert_ok()
        .assert_json(json!([2026, null]));
    app.get("/struct/2026/10")
        .await
        .assert_ok()
        .assert_json(json!([2026, 10]));
    app.get("/month").await.assert_ok().assert_json(json!(null));
    app.get("/month/10").await.assert_ok().assert_json(json!(10));
}

#[tokio::test]
async fn tuples_that_dont_fit_the_route_are_server_errors() {
    let app = configure(|route| {
        route.get(
            "/required/{year}/{month?}",
            |Params(params): Params<(u16, u8)>| async move { Json(params) },
        );
        route.get("/short/{year}/{month?}", |Params(params): Params<(u16,)>| async move {
            Json(params)
        });
        route.get(
            "/month/{month?}",
            |Params(month): Params<u8>| async move { Json(month) },
        );
    })
    .with_config(|config, _| config.app.debug = true)
    .create();
    let failure = |message: &str| json!({ "message": format!("the route's parameters don't fit the handler's `Params`: {message}") });

    app.get("/required/2026/10")
        .await
        .assert_ok()
        .assert_json(json!([2026, 10]));
    app.get("/required/2026")
        .header("accept", "application/json")
        .await
        .assert_internal_server_error()
        .assert_json(failure("expected 2 parameters, got 1"));
    app.get("/short/2026").await.assert_ok().assert_json(json!([2026]));
    app.get("/short/2026/10")
        .header("accept", "application/json")
        .await
        .assert_internal_server_error()
        .assert_json(failure("expected 1 parameters, got 2"));
    app.get("/month")
        .header("accept", "application/json")
        .await
        .assert_internal_server_error()
        .assert_json(failure("expected 1 parameters, got 0"));
}

#[tokio::test]
async fn root_optional_parameters_and_static_routes_work() {
    let app = configure(|route| {
        route.get("/{name?}", |Params(name): Params<Option<String>>| async move {
            name.unwrap_or("World".to_owned())
        });
        route.get("/about", || async { "About" });
    })
    .create();
    app.get("/").await.assert_see("World");
    app.get("/Taylor").await.assert_see("Taylor");
    app.get("/about").await.assert_see("About");
}

async fn home() -> &'static str {
    "Home"
}

#[tokio::test]
async fn root_route_urls_match_url_to() {
    let app = configure(|route| {
        route.get("/", home);
    })
    .create();
    app.scope(async || {
        assert_eq!(laravel::url::route(home, ()).unwrap(), laravel::url::to("/"));
        assert_eq!(
            laravel::url::route(home, [("page", 2)]).unwrap(),
            laravel::url::to("/?page=2")
        );
    })
    .await;
}

#[tokio::test]
async fn borrowed_named_parameters_generate_urls_without_consuming_the_collection() {
    let app = configure(|route| {
        route.get("/users/{user}", home);
    })
    .create();

    app.scope(async || {
        let parameters = [
            (String::from("user"), String::from("a/b")),
            (String::from("tab"), String::from("open orders")),
        ];
        let expected = "http://example.com:8000/users/a%2Fb?tab=open+orders";

        assert_eq!(laravel::url::route(home, &parameters).unwrap(), expected);
        assert_eq!(laravel::url::route(home, parameters.as_slice()).unwrap(), expected);

        let parameters = Vec::from(parameters);

        assert_eq!(laravel::url::route(home, &parameters).unwrap(), expected);
        assert_eq!(laravel::url::route(home, parameters).unwrap(), expected);
        assert_eq!(
            laravel::url::route(home, [("user", "a/b"), ("tab", "open orders")]).unwrap(),
            expected,
        );
    })
    .await;
}

#[tokio::test]
async fn redirects_to_the_root_route_match_their_assertions() {
    let app = configure(|route| {
        route.get("/", home);
        route.post("/logout", || async { Redirect::route(home, ()) });
        route.get("/first", || async { Redirect::route(home, [("page", 1)]) });
    })
    .create();
    app.post("/logout").await.assert_redirect_to_route(home, ());
    app.get("/first").await.assert_redirect_to_route(home, [("page", 1)]);
}

#[tokio::test]
async fn redirect_routes_fill_in_absolute_destinations() {
    let app = configure(|route| {
        route.permanent_redirect("/blog/{*slug}", "https://blog.example.com/{*slug}");
        route.redirect("/feed/{*slug}", "https://blog.example.com/{*slug}.xml");
        route.redirect("/away", "https://example.org/{{nothing}}");
    })
    .create();
    app.get("/blog/2026/hello%20world")
        .await
        .assert_status(301)
        .assert_header("location", "https://blog.example.com/2026/hello%20world");
    app.get("/feed/2026/hello")
        .await
        .assert_redirect_to("https://blog.example.com/2026/hello.xml");
    app.get("/away")
        .await
        .assert_redirect_to("https://example.org/{nothing}");
}

#[tokio::test]
async fn parameters_that_arent_text_match_no_page() {
    let app = configure(|route| {
        route.redirect("/articles/{post}", "/posts/{post}");
        route.get("/teams/{team}", |request: Request| async move {
            request.route("team").unwrap_or("none").to_owned()
        });
    })
    .create();

    app.get("/articles/%FF").await.assert_not_found();
    app.get("/teams/%FF").await.assert_not_found();
}

#[tokio::test]
async fn redirect_routes_keep_wildcard_destinations_on_the_site() {
    let app = configure(|route| {
        route.permanent_redirect("/blog/{*slug}", "/{*slug}");
        route.redirect("/go/{*path}", "{*path}");
    })
    .create();

    app.get("/blog/2026/hello").await.assert_redirect_to("/2026/hello");
    app.get("/blog/%2Fevil.example")
        .await
        .assert_redirect_to("/evil.example");
    app.get("/blog//evil.example").await.assert_redirect_to("/evil.example");
    app.get("/go/%2F%2Fevil.example")
        .await
        .assert_redirect_to("/evil.example");
}

#[tokio::test]
async fn redirect_routes_keep_the_text_around_their_placeholders() {
    let app = configure(|route| {
        route.redirect("/posts/{post}", "/posts/{post}.html");
        route.redirect("/images/{name}/{size}", "/files/{name}-{size}.png");
        route.redirect("/docs/{version}/{*page}", "/v{version}/docs/{*page}.html");
        route.redirect("/archive/{year}/{month?}", "/archive/{year}/month-{month?}");
    })
    .create();
    app.get("/posts/hello").await.assert_redirect_to("/posts/hello.html");
    app.get("/posts/a%20b").await.assert_redirect_to("/posts/a%20b.html");
    app.get("/images/logo/2x")
        .await
        .assert_redirect_to("/files/logo-2x.png");
    app.get("/docs/12/guide/routing")
        .await
        .assert_redirect_to("/v12/docs/guide/routing.html");
    app.get("/archive/2026/10")
        .await
        .assert_redirect_to("/archive/2026/month-10");
    app.get("/archive/2026")
        .await
        .assert_redirect_to("/archive/2026/month-");
}

#[tokio::test]
async fn redirect_routes_keep_the_query_and_fragment_of_their_destination() {
    let app = configure(|route| {
        route.permanent_redirect("/posts/{post}", "/articles/{post}?ref=old#comments");
        route.redirect("/tags/{tag}", "/search?tag={tag}&sort=new");
        route.redirect("/blog/{*slug}", "https://blog.example.com/?post={*slug}#top");
    })
    .create();
    app.get("/posts/a%20b")
        .await
        .assert_status(301)
        .assert_header("location", "/articles/a%20b?ref=old#comments");
    app.get("/tags/rust")
        .await
        .assert_header("location", "/search?tag=rust&sort=new");
    app.get("/blog/2026/hello")
        .await
        .assert_header("location", "https://blog.example.com/?post=2026%2Fhello#top");
}

#[tokio::test]
async fn the_most_specific_route_matches_whatever_the_order() {
    let app = configure(|route| {
        route.get("/users/{user}", || async { "show" });
        route.get("/users/create", || async { "create" });
        route.get("/{*path}", || async { "page" });
    })
    .create();
    app.get("/users/create").await.assert_see("create");
    app.get("/users/1").await.assert_see("show");
    app.get("/about/team").await.assert_see("page");
}

#[derive(Deserialize)]
struct TenantPage {
    account: String,
    page: Option<u64>,
}

async fn page(Params(params): Params<TenantPage>) -> String {
    format!("{}:{}", params.account, params.page.unwrap_or(1))
}

#[tokio::test]
async fn domains_and_optional_parameters_work_together_with_links_and_redirects() {
    let app = configure(|route| {
        route.domain("{account}.example.com").group(|route| {
            route.get("/posts/{page?}", page);
            route.permanent_redirect("/old/{page?}", "/posts/{page?}");
        });
        route.get("/redirect", || async { Redirect::route(page, [("account", "acme")]) });
    })
    .create();
    app.get("/posts")
        .header("host", "acme.example.com")
        .await
        .assert_see("acme:1");
    app.get("/posts/2")
        .header("host", "acme.example.com")
        .await
        .assert_see("acme:2");
    app.get("/old")
        .header("host", "acme.example.com")
        .await
        .assert_redirect_to("/posts");
    app.get("/old/2")
        .header("host", "acme.example.com")
        .await
        .assert_redirect_to("/posts/2");
    app.get("/redirect")
        .await
        .assert_redirect_to_route(page, [("account", "acme")]);
    app.scope(async || {
        assert_eq!(
            laravel::url::route(page, [("account", "acme")]).unwrap(),
            "http://acme.example.com:8000/posts"
        );
        assert_eq!(
            laravel::url::route(page, ("acme", 2)).unwrap(),
            "http://acme.example.com:8000/posts/2"
        );
        assert_eq!(
            laravel::url::route(page, [("account", "acme"), ("tab", "all")]).unwrap(),
            "http://acme.example.com:8000/posts?tab=all"
        );
        assert_eq!(
            laravel::url::route(page, ()).unwrap_err().to_string(),
            "missing parameter `account` for `http::routing::page` ({account}.example.com/posts/{page?})"
        );
        assert_eq!(
            laravel::url::route(page, [("account", "evil.com")])
                .unwrap_err()
                .to_string(),
            "parameter `account` for `http::routing::page` ({account}.example.com/posts/{page?}) can't be \
             filled: `evil.com` isn't a single host label"
        );
    })
    .await;
}

#[tokio::test]
async fn optional_routes_generate_unambiguous_urls() {
    let app = configure(|route| {
        route.get("/archive/{year?}/{month?}", archive);
    })
    .create();
    app.scope(async || {
        assert_eq!(
            laravel::url::route(archive, ()).unwrap(),
            "http://example.com:8000/archive"
        );
        assert_eq!(
            laravel::url::route(archive, 2026).unwrap(),
            "http://example.com:8000/archive/2026"
        );
        assert_eq!(
            laravel::url::route(archive, (2026, 10)).unwrap(),
            "http://example.com:8000/archive/2026/10"
        );
        assert!(laravel::url::route(archive, [("month", 10)]).is_err());
        assert!(laravel::url::route(archive, (2026, 10, 1)).is_err());

        let month: Option<u8> = None;
        assert_eq!(
            laravel::url::route(archive, (2026, month)).unwrap(),
            "http://example.com:8000/archive/2026"
        );
        assert_eq!(
            laravel::url::route(archive, (2026, Some(10))).unwrap(),
            "http://example.com:8000/archive/2026/10"
        );
        assert_eq!(
            laravel::url::route(archive, (None::<u16>, Some(10)))
                .unwrap_err()
                .to_string(),
            "parameter `month` for `http::routing::archive` (/archive/{year?}/{month?}) \
             can't be filled while `year` before it is left out"
        );
    })
    .await;
}

async fn comment() {}

#[tokio::test]
async fn urls_given_more_parameters_than_the_route_has_fail() {
    let app = configure(|route| {
        route.get("/comments/{comment}", comment);
        route.domain("{account}.example.com").group(|route| {
            route.get("/posts/{page?}", page);
        });
    })
    .create();
    app.scope(async || {
        assert_eq!(
            laravel::url::route(comment, (1, 2)).unwrap_err().to_string(),
            "unused parameter `2` for `http::routing::comment` (/comments/{comment})"
        );
        assert_eq!(
            laravel::url::route(page, ("acme", 2, 3)).unwrap_err().to_string(),
            "unused parameter `3` for `http::routing::page` ({account}.example.com/posts/{page?})"
        );
        assert!(laravel::url::signed_route(comment, (1, 2)).is_err());
    })
    .await;
}

#[tokio::test]
async fn empty_values_dont_fill_required_parameters() {
    let app = configure(|route| {
        route.get("/comments/{comment}", comment);
    })
    .create();
    app.scope(async || {
        assert_eq!(
            laravel::url::route(comment, "").unwrap_err().to_string(),
            "missing parameter `comment` for `http::routing::comment` (/comments/{comment})"
        );
    })
    .await;
}

#[tokio::test]
async fn host_matching_respects_proxy_trust() {
    let app = configure(|route| {
        route.domain("{account}.example.com").group(|route| {
            route.get("/posts/{page?}", page);
        });
    })
    .with_middleware(|middleware, _| {
        middleware.trust_proxies(["10.0.0.0/8"]);
    })
    .create();
    app.get("/posts")
        .header("host", "internal.test")
        .header("x-forwarded-host", "acme.example.com")
        .with_ip("10.0.0.1".parse::<std::net::IpAddr>().unwrap())
        .await
        .assert_see("acme:1");
    app.get("/posts")
        .header("x-forwarded-host", "acme.example.com")
        .with_ip("192.0.2.1".parse::<std::net::IpAddr>().unwrap())
        .await
        .assert_not_found();
}

#[tokio::test]
async fn domain_fallbacks_are_scoped_and_do_not_hide_generic_routes_or_files() {
    let directory = tempfile::tempdir().unwrap();
    std::fs::create_dir(directory.path().join("public")).unwrap();
    std::fs::create_dir(directory.path().join("public/admin")).unwrap();
    std::fs::write(directory.path().join("public/admin/hello.txt"), "file").unwrap();
    let base = directory.path().to_owned();
    let app = configure(|route| {
        route.get("/admin/shared", || async { "shared" });
        route.fallback(|| async { "generic fallback" });
        route.domain("{account}.example.com").prefix("/admin").group(|route| {
            route.fallback(|request: Request| async move { format!("{} fallback", request.route("account").unwrap()) });
        });
        route
            .domain("{account}.example.com")
            .prefix("/teams/{team}")
            .group(|route| {
                route.fallback(|request: Request| async move {
                    format!(
                        "{}:{} fallback",
                        request.route("account").unwrap(),
                        request.route("team").unwrap()
                    )
                });
            });
    })
    .with_config(move |config, _| {
        config.app.base_path = base;
    })
    .create();
    app.get("/admin/no")
        .header("host", "acme.example.com")
        .await
        .assert_see("acme fallback");
    app.get("/admin")
        .header("host", "acme.example.com")
        .await
        .assert_redirect_to("/admin/");
    app.get("/administer")
        .header("host", "acme.example.com")
        .await
        .assert_see("generic fallback");
    app.get("/admin/no")
        .header("host", "other.test")
        .await
        .assert_see("generic fallback");
    app.get("/admin/shared")
        .header("host", "acme.example.com")
        .await
        .assert_see("shared");
    app.get("/admin/hello.txt")
        .header("host", "acme.example.com")
        .await
        .assert_see("file");
    app.get("/teams/laravel/missing")
        .header("host", "acme.example.com")
        .await
        .assert_see("acme:laravel fallback");
}

#[tokio::test]
async fn methods_and_limits_survive_domain_dispatch() {
    let app = configure(|route| {
        route.domain("admin.example.com").group(|route| {
            route.get("/users", || async { "admin" });
            route.delete("/users", || async { "deleted" });
            route
                .post("/tiny/{id?}", |request: Request| async move {
                    request
                        .parse::<serde_json::Map<String, serde_json::Value>>()
                        .map_or(0, |input| input.len())
                        .to_string()
                })
                .middleware(LimitBody::bytes(10));
        });
        route.post("/users", || async { "generic POST" });
    })
    .create();
    app.post("/users")
        .header("host", "admin.example.com")
        .await
        .assert_see("generic POST");
    app.request(Method::HEAD, "/users")
        .header("host", "admin.example.com")
        .await
        .assert_ok();
    app.put("/users")
        .header("host", "admin.example.com")
        .await
        .assert_status(405)
        .assert_header("allow", "DELETE, GET, HEAD, POST");
    app.request(Method::OPTIONS, "/users")
        .header("host", "admin.example.com")
        .await
        .assert_ok()
        .assert_header("allow", "DELETE, GET, HEAD, POST");
    app.post("/users")
        .header("host", "admin.example.com")
        .form(json!({"_method": "DELETE"}))
        .await
        .assert_ok()
        .assert_see("deleted");
    app.post("/tiny")
        .header("host", "admin.example.com")
        .form(json!({"long": "abcdefghijkl"}))
        .await
        .assert_status(413);
    app.post("/tiny/1")
        .header("host", "admin.example.com")
        .form(json!({"long": "abcdefghijkl"}))
        .await
        .assert_status(413);
}

#[tokio::test]
async fn signed_urls_cover_the_generated_domain() {
    let app = configure(|route| {
        route.domain("{account}.example.com").group(|route| {
            route.get("/posts/{page?}", page).middleware(ValidateSignature);
        });
    })
    .create();
    let url = app
        .scope(async || laravel::url::signed_route(page, [("account", "acme")]).unwrap())
        .await;
    let path = url.strip_prefix("http://acme.example.com:8000").unwrap();
    app.get(path).header("host", "acme.example.com:8000").await.assert_ok();
    app.get(path)
        .header("host", "other.example.com:8000")
        .await
        .assert_status(403);
}

async fn cafe() -> &'static str {
    "café"
}

async fn literal_braces(Params(id): Params<u64>) -> String {
    format!("braces {id}")
}

async fn signed_cafe() {}

#[tokio::test]
async fn static_route_text_matches_and_links_in_its_percent_encoded_form() {
    let app = configure(|route| {
        route.get("/café", cafe);
        route.get("/{{hello}}/{id}", literal_braces);
        route.get("/signé", signed_cafe).middleware(ValidateSignature);
        route.get("/@team:a+b", || async { "sub-delimiters" });
    })
    .create();
    app.get("/caf%C3%A9").await.assert_ok().assert_see("café");
    app.get("/%7Bhello%7D/1").await.assert_ok().assert_see("braces 1");
    app.get("/@team:a+b").await.assert_ok();

    let (cafe_url, braces_url, signed) = app
        .scope(async || {
            (
                laravel::url::route(cafe, ()).unwrap(),
                laravel::url::route(literal_braces, 1).unwrap(),
                laravel::url::signed_route(signed_cafe, ()).unwrap(),
            )
        })
        .await;
    assert_eq!(cafe_url, "http://example.com:8000/caf%C3%A9");
    assert_eq!(braces_url, "http://example.com:8000/%7Bhello%7D/1");
    assert!(signed.starts_with("http://example.com:8000/sign%C3%A9?"), "{signed}");
    app.get(signed.strip_prefix("http://example.com:8000").unwrap())
        .await
        .assert_ok();

    let result = app.command("route:list --json").await;
    let routes: serde_json::Value = serde_json::from_str(result.output()).unwrap();
    assert_eq!(routes[0]["uri"], "/café");
    assert_eq!(routes[1]["uri"], "/{{hello}}/{id}");
}

#[tokio::test]
async fn route_listing_includes_domains_and_logical_optional_patterns() {
    let app = configure(|route| {
        route.domain("{account}.example.com").group(|route| {
            route.get("/posts/{page?}", page);
        });
    })
    .create();
    let result = app.command("route:list --json").await;
    result.assert_successful();
    let routes: serde_json::Value = serde_json::from_str(result.output()).unwrap();
    assert_eq!(routes.as_array().unwrap().len(), 2, "with the workflow resume route");
    assert_eq!(routes[0]["domain"], "{account}.example.com");
    assert_eq!(routes[0]["uri"], "/posts/{page?}");
    app.command("route:list")
        .await
        .assert_successful()
        .assert_output_contains("{account}.example.com");
}

#[test]
fn malformed_patterns_and_optional_route_conflicts_fail_at_startup() {
    for (uri, message) in [
        ("/posts/{id?}/edit", "only trailing"),
        ("/posts/post-{id?}", "whole trailing"),
        ("/posts/{*path?}", "whole trailing"),
        ("/users/:id", "in braces"),
        ("/files/*", "in braces"),
        ("/posts/{id", "unmatched brace"),
        ("/posts/a}b", "unmatched brace"),
        ("/posts/{post:}", "isn't a field name"),
        ("/posts/{post:title-slug}", "isn't a field name"),
        ("/files/{*path:name}", "a wildcard parameter can't bind a model"),
    ] {
        let error = configure(move |route| {
            route.get(uri, || async {});
        })
        .try_create()
        .unwrap_err();
        assert!(error.to_string().contains(message), "{error}");
    }
    let error = configure(|route| {
        route.prefix("/:locale").group(|route| {
            route.fallback(|| async {});
        });
    })
    .try_create()
    .unwrap_err();
    assert!(error.to_string().contains("in braces"), "{error}");
    let error = configure(|route| {
        route.get("/posts", || async {});
        route.get("/posts/{page?}", || async {});
    })
    .try_create()
    .unwrap_err();
    assert!(error.to_string().contains("registered twice"), "{error}");
    for domain in [
        "https://example.com",
        "example.com:8000",
        "{account}.{account}.example.com",
        "{account?}.example.com",
    ] {
        let error = configure(move |route| {
            route.domain(domain).group(|route| {
                route.get("/", || async {});
            });
        })
        .try_create()
        .unwrap_err();
        assert!(error.to_string().contains("domain"), "{error}");
    }
    let error = configure(|route| {
        route.domain("{account}.example.com").group(|route| {
            route.get("/{account}", || async {});
        });
    })
    .try_create()
    .unwrap_err();
    assert!(error.to_string().contains("both the domain and path"), "{error}");
}

#[test]
fn redirect_destinations_the_route_cant_fill_fail_at_startup() {
    for (from, to, message) in [
        (
            "/away",
            "https://example.org/{nothing}",
            "the route has no `nothing` parameter",
        ),
        (
            "/blog/{*slug}",
            "/posts/{*slug}?from={source}",
            "the route has no `source` parameter",
        ),
        (
            "/old/{page?}",
            "/posts/{page}",
            "`page` is optional in the route, so write `{page?}`",
        ),
        (
            "/old/{post}/{page?}",
            "/posts/{page?}/{post}",
            "`{page?}` can be left out, but not while `{post}` after it is filled in",
        ),
        ("/old/{post}", "/posts/{post", "a `{` is never closed"),
        (
            "/old/{account}",
            "https://{account}.example.com",
            "the destination's scheme and host can't use parameters",
        ),
    ] {
        let error = configure(move |route| {
            route.redirect(from, to);
        })
        .try_create()
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains(&format!("`{from}` redirects to `{to}`: {message}")),
            "{error}"
        );
    }

    configure(|route| {
        route.domain("{account}.example.com").group(|route| {
            route.redirect("/old/{post}", "/{account}/posts/{post}");
        });
    })
    .try_create()
    .unwrap();
}

#[test]
fn route_paths_with_text_after_a_parameter_fail_at_startup() {
    for uri in ["/posts/{post}.html", "/files/{name}-{size}"] {
        let error = configure(move |route| {
            route.get(uri, || async {});
        })
        .try_create()
        .unwrap_err();
        assert!(error.to_string().contains("has text after a parameter"), "{error}");
    }
}

#[tokio::test]
async fn fallbacks_take_route_middleware_and_opt_out_of_their_groups() {
    struct Stamp(&'static str);
    impl Middleware for Stamp {
        async fn handle(&self, request: Request, next: Next) -> laravel::Result<Response> {
            Ok(next.run(request).await.with_header(format!("x-{}", self.0), "yes"))
        }
    }
    struct Group;
    impl Middleware for Group {
        async fn handle(&self, request: Request, next: Next) -> laravel::Result<Response> {
            Ok(next.run(request).await.with_header("x-group", "yes"))
        }
    }

    let app = configure(|route| {
        route.middleware(Group).group(|route| {
            route.fallback(|| async { "root" }).middleware(Stamp("root"));
            route.prefix("/admin").group(|route| {
                route.fallback(|| async { "admin" }).without_middleware::<Group>();
            });
            route.domain("{account}.example.com").group(|route| {
                route
                    .fallback(|request: Request| async move { request.route("account").unwrap().to_owned() })
                    .middleware(Stamp("account"))
                    .without_middleware::<Group>();
            });
        });
    })
    .create();

    app.get("/nowhere")
        .await
        .assert_see("root")
        .assert_header("x-root", "yes")
        .assert_header("x-group", "yes");
    app.get("/admin/nowhere")
        .await
        .assert_see("admin")
        .assert_header_missing("x-group")
        .assert_header_missing("x-root");
    app.get("/nowhere")
        .header("host", "acme.example.com")
        .await
        .assert_see("acme")
        .assert_header("x-account", "yes")
        .assert_header_missing("x-group");
}

#[tokio::test]
async fn handlers_on_different_domains_require_distinct_identities() {
    let app = configure(|route| {
        for domain in ["one.example.com", "two.example.com"] {
            route.domain(domain).group(|route| {
                route.get("/posts/{page?}", page);
            });
        }
    })
    .create();
    let error = app.scope(async || laravel::url::route(page, ()).unwrap_err()).await;
    assert!(error.to_string().contains("more than one route"), "{error}");
}

#[tokio::test]
async fn root_domain_fallbacks_compose_with_parameterized_prefixes() {
    let app = configure(|route| {
        route.domain("{account}.example.com").group(|route| {
            route.fallback(|request: Request| async move { format!("{} root", request.route("account").unwrap()) });
            route.prefix("/{locale}").group(|route| {
                route.fallback(|request: Request| async move {
                    format!(
                        "{} {}",
                        request.route("account").unwrap(),
                        request.route("locale").unwrap()
                    )
                });
            });
        });
    })
    .create();
    app.get("/")
        .header("host", "acme.example.com")
        .await
        .assert_see("acme root");
    app.get("/en/missing")
        .header("host", "acme.example.com")
        .await
        .assert_see("acme en");
    app.get("/en/missing")
        .header("host", "example.com")
        .await
        .assert_not_found();
}

async fn pairs(Params(params): Params<Vec<(String, String)>>) -> Json<Vec<(String, String)>> {
    Json(params)
}

#[tokio::test]
async fn interleaved_domains_follow_matching_route_registration_order() {
    let app = configure(|route| {
        route.domain("{account}.example.com").group(|route| {
            route.get("/other", || async { "other" });
        });
        route.domain("admin.example.com").group(|route| {
            route.get("/dashboard", || async { "specific" });
            route.fallback(|| async { "specific fallback" });
        });
        route.domain("{account}.example.com").group(|route| {
            route.get("/dashboard", || async { "broad" });
            route.fallback(|| async { "broad fallback" });
        });
    })
    .create();
    app.get("/dashboard")
        .header("host", "admin.example.com")
        .await
        .assert_see("specific");
    app.get("/missing")
        .header("host", "admin.example.com")
        .await
        .assert_see("specific fallback");
}

#[tokio::test]
async fn a_later_fallback_for_the_same_prefix_replaces_an_earlier_one() {
    let app = configure(|route| {
        route.fallback(|| async { "package" });
        route.prefix("/api").group(|route| {
            route.fallback(|| async { "api" });
        });
        route.fallback(|| async { "application" });
    })
    .create();

    app.get("/missing").await.assert_see("application");
    app.get("/api/missing").await.assert_see("api");
    assert_eq!(
        app.routes().len(),
        3,
        "the two fallbacks that remain and the workflow resume route"
    );
}

#[tokio::test]
async fn optional_parameters_can_be_collected_as_named_pairs() {
    let app = configure(|route| {
        route.get("/archive/{year?}/{month?}", pairs);
    })
    .create();
    app.get("/archive").await.assert_ok().assert_json(json!([]));
    app.get("/archive/2026").await.assert_json(json!([["year", "2026"]]));
    app.get("/archive/2026/10")
        .await
        .assert_json(json!([["year", "2026"], ["month", "10"]]));
}

#[tokio::test]
async fn domain_parameters_preserve_supported_path_types_and_programmer_errors() {
    #[derive(Deserialize)]
    struct Unsupported {
        id: Vec<String>,
    }
    let app = configure(|route| {
        route.domain("admin.example.com").group(|route| {
            route.get("/pairs/{id}", |Params(params): Params<Vec<(String, u64)>>| async move {
                Json(params)
            });
            route.get("/values/{id}", |Params(params): Params<Vec<u64>>| async move {
                Json(params)
            });
            route.get("/ignored/{id}", |Params(()): Params<()>| async { "ignored" });
            route.get("/unsupported/{id}", |Params(params): Params<Unsupported>| async move {
                Json(params.id)
            });
        });
        route.domain("{account}.example.com").group(|route| {
            route.get("/named/{id}", pairs);
        });
    })
    .create();
    app.get("/pairs/42")
        .header("host", "admin.example.com")
        .await
        .assert_json(json!([["id", 42]]));
    app.get("/values/42")
        .header("host", "admin.example.com")
        .await
        .assert_json(json!([42]));
    app.get("/ignored/42")
        .header("host", "admin.example.com")
        .await
        .assert_see("ignored");
    app.get("/unsupported/42")
        .header("host", "admin.example.com")
        .await
        .assert_status(500);
    app.get("/named/42")
        .header("host", "acme.example.com")
        .await
        .assert_json(json!([["account", "acme"], ["id", "42"]]));
}

#[tokio::test]
async fn params_that_dont_fit_the_route_are_server_errors() {
    #[derive(Deserialize)]
    struct Member {
        member: u64,
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Strict {
        #[expect(dead_code, reason = "only deserialized")]
        account: String,
    }
    let member = |Params(params): Params<Member>| async move { params.member.to_string() };
    let app = configure(move |route| {
        route.get("/members/{id}", member);
        route.domain("{account}.example.com").group(|route| {
            route.get("/members/{id}", member);
            route.get("/strict/{id}", |Params(_): Params<Strict>| async { "strict" });
        });
    })
    .with_config(|config, _| config.app.debug = true)
    .create();
    app.get("/members/1")
        .header("accept", "application/json")
        .await
        .assert_internal_server_error()
        .assert_json(json!({
            "message": "the route's parameters don't fit the handler's `Params`: missing field `member`"
        }));
    app.get("/members/1")
        .header("host", "acme.example.com")
        .await
        .assert_internal_server_error();
    app.get("/strict/1")
        .header("host", "acme.example.com")
        .await
        .assert_internal_server_error();
}

#[tokio::test]
async fn request_route_helpers_keep_route_parameters_separate_from_input() {
    #[derive(serde::Deserialize, laravel::validation::Validate)]
    struct Submitted {
        account: Option<String>,
        user: Option<i64>,
    }

    struct BeforeRouting;
    impl Middleware for BeforeRouting {
        async fn handle(&self, request: Request, next: Next) -> laravel::Result<Response> {
            assert!(request.current_route().is_none());
            assert_eq!(request.route("account"), None);
            assert_eq!(request.route("user"), None);
            Ok(next.run(request).await)
        }
    }

    let app = configure(|route| {
        route.domain("{account}.example.com").group(|route| {
            route.post(
                "/users/{user}",
                |Params(params): Params<TenantUser>, request: Request| async move {
                    let route = request.current_route().unwrap();
                    Json(json!({
                        "typed_account": params.account,
                        "typed_user": params.user,
                        "route_account": request.route("account"),
                        "route_user": request.route("user"),
                        "missing": request.route("missing"),
                        "input_account": request.parse::<Submitted>().ok().and_then(|input| input.account),
                        "input_user": request.parse::<Submitted>().ok().and_then(|input| input.user),
                        "uri": route.uri(),
                        "domain": route.domain(),
                    }))
                },
            );
        });
    })
    .with_middleware(|middleware, _| {
        middleware.append(BeforeRouting);
    })
    .create();
    app.post("/users/42")
        .json(json!({"account": "submitted", "user": 99}))
        .header("host", "acme.example.com")
        .await
        .assert_ok()
        .assert_json(json!({
            "typed_account": "acme", "typed_user": 42,
            "route_account": "acme", "route_user": "42", "missing": null,
            "input_account": "submitted", "input_user": 99,
            "uri": "/users/{user}", "domain": "{account}.example.com",
        }));
}

async fn file(Params(path): Params<String>) -> String {
    path
}

#[tokio::test]
async fn generated_urls_keep_dot_segment_parameters_on_their_route() {
    let app = configure(|route| {
        route.get("/files/{*path}", file);
        route.get("/link", || async { laravel::url::route(file, "a/../../admin") });
    })
    .create();

    app.get("/link")
        .await
        .assert_see("http://example.com:8000/files/a/%2E%2E/%2E%2E/admin");
    app.get("/files/a/%2E%2E/%2E%2E/admin")
        .await
        .assert_see("a/../../admin");
}

#[cfg(feature = "database-sqlite")]
mod scoped_custom_key_ancestors {
    use std::sync::{Arc, Mutex};

    use laravel::Application;
    use laravel::config::Env;
    use laravel::config::database::ConnectionConfig;
    use laravel::db;
    use laravel::model::{BelongsTo, HasMany, create, model};
    use laravel::testing::MakesHttpRequests;

    #[model]
    pub struct Org {
        pub id: i64,
        pub name: String,
        #[has_many]
        pub members: HasMany<Member>,
    }

    #[model]
    pub struct Member {
        pub id: i64,
        pub org_id: i64,
        pub name: String,
        #[belongs_to]
        pub org: BelongsTo<Org>,
        #[has_many]
        pub notes: HasMany<Note>,
    }

    #[model]
    pub struct Note {
        pub id: i64,
        pub member_id: i64,
        pub slug: String,
        #[belongs_to]
        pub member: BelongsTo<Member>,
    }

    #[tokio::test]
    async fn custom_key_scoping_does_not_scope_unscoped_ancestors_or_requery_them() -> laravel::Result<()> {
        let selects = Arc::new(Mutex::new(Vec::new()));
        let app = Application::configure()
            .replace_env(Env::from_iter([("APP_ENV", "testing")]))
            .with_config(|config, _| {
                let mut connection = ConnectionConfig::new("sqlite::memory:");
                connection.max_connections = 1;
                config.database.default = "sqlite".to_owned();
                config.database.add_connection("sqlite", connection);
            })
            .with_routing(|routing, _| {
                routing.routes(|route| {
                    route.get(
                        "/orgs/{org}/members/{member}/notes/{note:slug}",
                        |org: Org, member: Member, note: Note| async move {
                            format!("{}:{}:{}", org.name, member.name, note.slug)
                        },
                    );
                });
            })
            .create();

        app.scope(async || -> laravel::Result<()> {
            db::query!("CREATE TABLE orgs (id INTEGER PRIMARY KEY, name TEXT NOT NULL)")
                .statement()
                .await?;
            db::query!("CREATE TABLE members (id INTEGER PRIMARY KEY, org_id INTEGER NOT NULL, name TEXT NOT NULL)")
                .statement()
                .await?;
            db::query!("CREATE TABLE notes (id INTEGER PRIMARY KEY, member_id INTEGER NOT NULL, slug TEXT NOT NULL)")
                .statement()
                .await?;

            let acme = create!(Org { name: "Acme" }).await?;
            let beta = create!(Org { name: "Beta" }).await?;
            let alice = create!(Member {
                org_id: acme.id,
                name: "Alice"
            })
            .await?;
            let bob = create!(Member {
                org_id: beta.id,
                name: "Bob"
            })
            .await?;
            let _ = create!(Note {
                member_id: alice.id,
                slug: "intro"
            })
            .await?;
            let _ = create!(Note {
                member_id: bob.id,
                slug: "hello"
            })
            .await?;

            let recorded = Arc::clone(&selects);
            db::listen(move |query| {
                if query.sql.starts_with("select") {
                    recorded.lock().unwrap().push(query.sql.clone());
                }
            });

            Ok(())
        })
        .await?;

        // `{member}` binds by primary key (not scoped to `{org}`), while `{note:slug}` scopes to `{member}`...
        app.get("/orgs/1/members/2/notes/hello")
            .await
            .assert_ok()
            .assert_see("Acme:Bob:hello");
        assert_eq!(
            selects.lock().unwrap().len(),
            3,
            "each model should be queried once: org, member, and note"
        );

        // `{note:slug}` still belongs to `{member}`: Bob doesn't own Alice's note...
        app.get("/orgs/1/members/2/notes/intro").await.assert_not_found();

        Ok(())
    }
}

#[tokio::test]
async fn each_method_matches_its_own_paths() {
    let app = configure(|route| {
        route.get("/onboarding/{step}", |Params(step): Params<String>| async move {
            format!("step:{step}")
        });
        route.post("/onboarding/basics", || async { "saved basics" });
        route.get("/posts/{post}", |Params(post): Params<String>| async move {
            format!("show:{post}")
        });
        route.delete("/posts/{id}", |Params(id): Params<String>| async move {
            format!("delete:{id}")
        });
    })
    .create();

    app.get("/onboarding/basics")
        .await
        .assert_ok()
        .assert_see("step:basics");
    app.post("/onboarding/basics")
        .await
        .assert_ok()
        .assert_see("saved basics");
    app.request(Method::HEAD, "/onboarding/basics").await.assert_ok();
    app.request(Method::OPTIONS, "/onboarding/basics")
        .await
        .assert_ok()
        .assert_header("allow", "GET, HEAD, POST");
    app.delete("/onboarding/basics")
        .await
        .assert_status(405)
        .assert_header("allow", "GET, HEAD, POST");

    app.get("/posts/7").await.assert_ok().assert_see("show:7");
    app.delete("/posts/7").await.assert_ok().assert_see("delete:7");
}

#[tokio::test]
async fn head_reaches_the_route_that_get_reaches() {
    let app = configure(|route| {
        route.get("/blog/feed", || async { "feed" });
        route.redirect("/blog/{slug}", "/posts/{slug}");
        route.get("/hooks/status", || async { "status" });
        route.any("/hooks/{provider}", || async { laravel::prelude::StatusCode::ACCEPTED });
        // These `GET` paths clash with the `HEAD` catch-all and parameter beside them...
        route.get("/files/{id}/download", || async { "download" });
        route.on(&[Method::HEAD, Method::POST], "/files/{*rest}", || async {
            laravel::prelude::StatusCode::ACCEPTED
        });
        route.get("/archive/{*path}", || async { "archive" });
        route.on(&[Method::HEAD], "/archive/{year}", || async {
            laravel::prelude::StatusCode::ACCEPTED
        });
        route.get("/reports/doc-{id}", || async { "doc" });
        route.on(&[Method::HEAD], "/reports/doc-{*rest}", || async {
            laravel::prelude::StatusCode::ACCEPTED
        });
        route.get("/docs/v2-{*rest}", || async { "v2" });
        route.on(&[Method::HEAD], "/docs/{page}", || async {
            laravel::prelude::StatusCode::ACCEPTED
        });
    })
    .create();

    app.get("/blog/feed").await.assert_ok().assert_see("feed");
    app.request(Method::HEAD, "/blog/feed").await.assert_ok();
    app.request(Method::HEAD, "/blog/hello").await.assert_status(302);

    app.get("/hooks/status").await.assert_ok().assert_see("status");
    app.request(Method::HEAD, "/hooks/status").await.assert_ok();
    app.request(Method::HEAD, "/hooks/github").await.assert_status(202);

    // ...so the app still starts, and `HEAD` takes whichever of the two is more specific.
    app.request(Method::HEAD, "/files/7/download").await.assert_ok();
    app.request(Method::HEAD, "/files/7/preview").await.assert_status(202);
    app.request(Method::HEAD, "/archive/2026").await.assert_status(202);
    app.request(Method::HEAD, "/archive/2026/12").await.assert_ok();
    app.request(Method::HEAD, "/reports/doc-7").await.assert_ok();
    app.request(Method::HEAD, "/reports/doc-7/preview")
        .await
        .assert_status(202);
    app.request(Method::HEAD, "/docs/v2-intro").await.assert_ok();
    app.request(Method::HEAD, "/docs/v1-intro").await.assert_status(202);
}

#[tokio::test]
async fn head_follows_domain_registration_order_and_explicit_head_routes() {
    let app = configure(|route| {
        route.get("/users", || async { "users" });
        route.on(&[Method::HEAD], "/users", || async {
            laravel::prelude::StatusCode::ACCEPTED
        });

        route.domain("api.example.com").group(|route| {
            route.get("/blog/feed", || async { "feed" });
        });
        route.domain("{account}.example.com").group(|route| {
            route.redirect("/blog/{slug}", "/posts/{slug}");
        });
    })
    .create();

    app.get("/users").await.assert_ok().assert_see("users");
    app.request(Method::HEAD, "/users").await.assert_status(202);

    app.get("/blog/feed")
        .header("host", "api.example.com")
        .await
        .assert_ok()
        .assert_see("feed");
    app.request(Method::HEAD, "/blog/feed")
        .header("host", "api.example.com")
        .await
        .assert_ok();
    app.request(Method::HEAD, "/blog/hello")
        .header("host", "api.example.com")
        .await
        .assert_status(302);
}

#[tokio::test]
async fn each_method_matches_its_own_paths_across_domains_and_api_routes() {
    let app = Application::configure()
        .replace_env(Env::from_iter([("APP_ENV", "testing")]))
        .with_routing(|routing, _| {
            routing
                .api(|route| {
                    route.get("/items/{item}", |Params(item): Params<String>| async move {
                        Json(json!({ "item": item }))
                    });
                    route.post("/items/special", || async { Json(json!({ "special": true })) });
                })
                .routes(|route| {
                    route.domain("admin.example.com").group(|route| {
                        route.post("/people/invite", || async { "invited" });
                    });
                    route.domain("{account}.example.com").group(|route| {
                        route.get(
                            "/people/{person}",
                            |Params((account, person)): Params<(String, String)>| async move {
                                format!("{account}:{person}")
                            },
                        );
                    });
                });
        })
        .create();

    app.get("/api/items/special")
        .await
        .assert_ok()
        .assert_json(json!({ "item": "special" }));
    app.post("/api/items/special")
        .await
        .assert_ok()
        .assert_json(json!({ "special": true }));
    app.delete("/api/items/special")
        .await
        .assert_status(405)
        .assert_header("allow", "GET, HEAD, POST")
        .assert_json(json!({ "message": "Method Not Allowed" }));

    app.get("/people/invite")
        .header("host", "admin.example.com")
        .await
        .assert_ok()
        .assert_see("admin:invite");
    app.post("/people/invite")
        .header("host", "admin.example.com")
        .await
        .assert_ok()
        .assert_see("invited");
    app.delete("/people/invite")
        .header("host", "admin.example.com")
        .await
        .assert_status(405)
        .assert_header("allow", "GET, HEAD, POST");
}
