#![cfg(feature = "minijinja")]

use std::path::Path;

use http_body_util::BodyExt;
use laravel::Application;
use laravel::config::Env;
use laravel::crypt::{Cipher, Encrypter};
use laravel::foundation::ApplicationBuilder;
use laravel::http::Request;
use laravel::routing::Router;
use laravel::testing::MakesHttpRequests;
use laravel::time::ToSpan;
use laravel::view::{Html, View, data, view};
use tower::ServiceExt;

use crate::support::{Lines, TempDir};

fn root(name: &str, files: &[(&str, &str)]) -> TempDir {
    TempDir::with_files(&format!("views-{name}"), files)
}

fn app(root: &Path, debug: bool) -> Application {
    Application::configure()
        .replace_env(Env::from_iter([
            ("APP_BASE_PATH", root.to_str().unwrap()),
            ("APP_DEBUG", if debug { "true" } else { "false" }),
        ]))
        .with_routing(|routing, _| {
            routing.routes(|route: &mut Router| {
                route.get("/users", || async {
                    view("users.index", data! { users => ["Taylor", "Abigail"] })
                });
                route.get("/missing", || async { view("missing", ()) });
                route.get("/raw", || async { Html::raw("<h1>Raw</h1>") });
            });
        })
        .create()
}

fn with_session(root: &Path) -> ApplicationBuilder {
    Application::configure()
        .replace_env(Env::from_iter([("APP_BASE_PATH", root.to_str().unwrap())]))
        .with_config(|config, _| {
            config.app.key = Some(Encrypter::generate_key(Cipher::Aes256Cbc));
        })
}

async fn render(root: &Path, view: View) -> laravel::Result<String> {
    app(root, false)
        .scope(async move || view.render().map(Html::into_string))
        .await
}

const LAYOUT: (&str, &str) = (
    "resources/views/layouts/app.html",
    "<title>{% block title %}Laravel{% endblock %}</title><main>{% block content %}{% endblock %}</main>",
);

const INDEX: (&str, &str) = (
    "resources/views/users/index.html",
    r#"{% extends "layouts.app" %}{% block title %}Users{% endblock %}{% block content %}{% include "users.nav" %}<ul>{% block list %}{% for user in users %}<li>{{ user }}</li>{% endfor %}{% endblock %}</ul>{% endblock %}"#,
);

const NAV: (&str, &str) = ("resources/views/users/nav.html", "<nav>Users</nav>");

#[tokio::test]
async fn each_rendered_view_is_logged_once_with_its_name() {
    let (lines, _guard) = Lines::capture();
    let root = root("logged", &[LAYOUT, INDEX, NAV]);

    render(&root, view("users.index", data! { users => ["Taylor"] }))
        .await
        .unwrap();

    let logged: Vec<_> = lines
        .json()
        .into_iter()
        .filter(|line| line["target"] == "laravel::view")
        .collect();
    assert_eq!(logged.len(), 1, "layouts and includes aren't logged separately");
    assert_eq!(logged[0]["fields"]["message"], "View rendered");
    assert_eq!(logged[0]["fields"]["view"], "users.index");
}

#[tokio::test]
async fn json_numbers_remain_numeric_in_templates() {
    let root = root(
        "json-numbers",
        &[(
            "resources/views/numbers.html",
            "{{ count + 1 }}|{{ nested.amount * 2 }}|{{ values[0] + 1 }}|{{ precise }}",
        )],
    );
    let exact: laravel::numeric::Decimal = "12345678901234567890.1234567890".parse().unwrap();
    let values = serde_json::json!({
        "count": 404,
        "nested": { "amount": 12.00 },
        "values": [2.5],
        "precise": exact,
    });

    let markup = render(&root, view("numbers", values)).await.unwrap();

    assert_eq!(markup, "405|24.0|3.5|12345678901234567890.1234567890");
}

#[test]
fn view_errors_accept_owned_and_borrowed_messages() {
    let errors = laravel::validation::InvalidInput::new()
        .with("email", "Already taken.")
        .with("email", "Use another address.")
        .with("name", "Required.");
    let borrowed = view("form", ()).with_errors(&errors);
    let owned = view("form", ()).with_errors(errors);
    let expected = serde_json::json!({
        "email": ["Already taken.", "Use another address."],
        "name": ["Required."]
    });

    assert_eq!(borrowed.data().get("errors"), Some(&expected));
    assert_eq!(owned.data().get("errors"), Some(&expected));
}

#[tokio::test]
async fn data_can_be_any_serialize_value() {
    #[derive(serde::Serialize)]
    struct Greeting {
        name: &'static str,
    }
    let root = root(
        "struct",
        &[("resources/views/greeting.html", "<h1>Hello, {{ name }}!</h1>")],
    );

    let html = render(&root, view("greeting", Greeting { name: "Abigail" }))
        .await
        .unwrap();

    assert_eq!(html, "<h1>Hello, Abigail!</h1>");
}

#[tokio::test]
async fn fragments_render_their_block_alone_with_the_templates_imports_and_variables() {
    let root = root(
        "fragment-state",
        &[
            LAYOUT,
            (
                "resources/views/components.html",
                "{% macro badge(label) %}<b>{{ label }}</b>{% endmacro %}",
            ),
            (
                "resources/views/orders.html",
                concat!(
                    r#"{% extends "layouts.app" %}{% import "components" as ui %}{% set heading = "Orders" %}"#,
                    r#"{% block content %}<h1>{{ renders() }}</h1>{% block list %}{{ ui.badge(heading) }} {{ renders() }}{% endblock %}{% endblock %}"#,
                ),
            ),
        ],
    );
    let renders = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let app = Application::configure()
        .replace_env(Env::from_iter([("APP_BASE_PATH", root.to_str().unwrap())]))
        .with_views(move |views, _| {
            views.minijinja(move |environment| {
                let renders = std::sync::Arc::clone(&renders);
                environment.add_function("renders", move || {
                    renders.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1
                });
            });
        })
        .create();

    let html = app
        .scope(async || view("orders", ()).fragment("list").render().map(Html::into_string))
        .await
        .unwrap();

    assert_eq!(html, "<b>Orders</b> 1");
}

#[tokio::test]
async fn applications_choose_between_a_fragment_and_the_whole_page() {
    let root = root("conditional-fragments", &[LAYOUT, INDEX, NAV]);
    let app = Application::configure()
        .replace_env(Env::from_iter([("APP_BASE_PATH", root.to_str().unwrap())]))
        .with_routing(|routing, _| {
            routing.routes(|route: &mut Router| {
                route.get("/users", |request: Request| async move {
                    #[laravel::query]
                    struct Fragment {
                        fragment: Option<String>,
                    }
                    let fragment = request.query::<Fragment>().await.ok().and_then(|query| query.fragment);
                    view("users.index", data! { users => ["Taylor", "Abigail"] })
                        .fragment_if(fragment.as_deref() == Some("list"), "list")
                        .with_header("x-result", "users")
                });
            });
        })
        .create();

    let fragment = app.get("/users?fragment=list").await;
    fragment
        .assert_ok()
        .assert_fragment_is("list")
        .assert_header("x-result", "users");
    assert_eq!(fragment.text(), "<li>Taylor</li><li>Abigail</li>");
    for uri in ["/users", "/users?fragment=other"] {
        let page = app.get(uri).await;
        page.assert_ok().assert_view_is("users.index");
        assert_eq!(
            page.text(),
            "<title>Users</title><main><nav>Users</nav><ul><li>Taylor</li><li>Abigail</li></ul></main>"
        );
    }
}

#[tokio::test]
async fn error_shows_a_fields_first_message_or_nothing() {
    let root = root(
        "error-helper",
        &[(
            "resources/views/form.html",
            "[{{ error('address.city') }}][{{ error('name') }}]{% if error('name') %}!{% endif %}",
        )],
    );
    let errors = laravel::validation::InvalidInput::new()
        .with("address.city", "Required.")
        .with("address.city", "Too short.");

    let html = render(&root, view("form", ()).with_errors(errors)).await.unwrap();
    assert_eq!(html, "[Required.][]");
    assert_eq!(render(&root, view("form", ())).await.unwrap(), "[][]");
}

#[tokio::test]
async fn errors_and_form_errors_work_without_guards_when_empty_or_partial() {
    let root = root(
        "safe-errors",
        &[
            (
                "resources/views/page.html",
                concat!(
                    "e={{ 1 if errors else 0 }}|",
                    "fe={{ 1 if form_errors else 0 }}|",
                    "fl={{ 1 if form_errors.login else 0 }}|",
                    "fr={{ 1 if form_errors.register else 0 }}|",
                    "el={% for m in errors.email %}{{ m }};{% endfor %}|",
                    "en={% for m in errors.name %}{{ m }};{% endfor %}|",
                    "ei={% for f, ms in errors|items %}{{ f }}={{ ms|length }};{% endfor %}|",
                    "fle={% for m in form_errors.login.email %}{{ m }};{% endfor %}|",
                    "flp={% for m in form_errors.login.password %}{{ m }};{% endfor %}|",
                    "fre={% for m in form_errors.register.email %}{{ m }};{% endfor %}|",
                    "fli={% for f, ms in form_errors.login|items %}{{ f }}={{ ms|length }};{% endfor %}|",
                    "len={{ errors|length }}/{{ form_errors|length }}/{{ form_errors.login|length }}|",
                    "fn={{ error('email', form='login') }}/{{ error('email', form='register') }}"
                ),
            ),
            (
                "resources/views/custom.html",
                "{% for item in errors %}{{ item }};{% endfor %}",
            ),
        ],
    );

    assert_eq!(
        render(&root, view("page", ())).await.unwrap(),
        "e=0|fe=0|fl=0|fr=0|el=|en=|ei=|fle=|flp=|fre=|fli=|len=0/0/0|fn=/"
    );

    let default_errors = laravel::validation::InvalidInput::new()
        .with("email", "Required.")
        .with("email", "Invalid.");
    assert_eq!(
        render(&root, view("page", ()).with_errors(default_errors))
            .await
            .unwrap(),
        "e=1|fe=1|fl=0|fr=0|el=Required.;Invalid.;|en=|ei=email=2;|fle=|flp=|fre=|fli=|len=1/1/0|fn=/"
    );

    let login_errors = laravel::validation::InvalidInput::new()
        .with("email", "Bad login.")
        .for_form("login");
    assert_eq!(
        render(&root, view("page", ()).with_errors(login_errors)).await.unwrap(),
        "e=0|fe=1|fl=1|fr=0|el=|en=|ei=|fle=Bad login.;|flp=|fre=|fli=email=1;|len=0/1/1|fn=Bad login./"
    );

    assert_eq!(
        render(&root, view("custom", data! { errors => ["one", "two"] }))
            .await
            .unwrap(),
        "one;two;"
    );

    let app = with_session(&root)
        .with_routing(|routing, _| {
            routing.web(|route| {
                route.get("/account", || async { view("page", ()) });
                route.post("/login", || async {
                    let errors = laravel::validation::InvalidInput::new()
                        .with("email", "Wrong password.")
                        .for_form("login");
                    laravel::http::Redirect::to("/account").with_errors(errors)
                });
            });
        })
        .create();

    app.get("/account")
        .await
        .assert_ok()
        .assert_see("e=0|fe=0|fl=0|fr=0|el=|en=|ei=|fle=|flp=|fre=|fli=|len=0/0/0|fn=/");

    app.post("/login").follow_redirects().await.assert_ok().assert_see(
        "e=0|fe=1|fl=1|fr=0|el=|en=|ei=|fle=Wrong password.;|flp=|fre=|fli=email=1;|len=0/1/1|fn=Wrong password./",
    );
}

#[tokio::test]
async fn misspelled_variables_are_errors_but_may_be_checked() {
    let root = root(
        "undefined",
        &[
            ("resources/views/typo.html", "{{ nmae }}"),
            ("resources/views/reach.html", "{% if user.name %}x{% endif %}"),
            (
                "resources/views/check.html",
                "{% if user is defined %}{{ user.name }}{% else %}Guest{% endif %}|{% if user %}Hi{% endif %}",
            ),
        ],
    );

    let error = render(&root, view("typo", data! { name => "Taylor" }))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("undefined"), "{error}");
    assert!(render(&root, view("reach", ())).await.is_err());

    assert_eq!(render(&root, view("check", ())).await.unwrap(), "Guest|");
    assert_eq!(
        render(&root, view("check", data! { user => data! { name => "Taylor" } }))
            .await
            .unwrap(),
        "Taylor|Hi"
    );
}

#[tokio::test]
async fn views_build_urls() {
    let root = root(
        "urls",
        &[(
            "resources/views/link.html",
            r#"<a href="{{ url("/about") }}">About</a>"#,
        )],
    );

    let html = render(&root, view("link", ())).await.unwrap();

    assert_eq!(html, r#"<a href="http://localhost/about">About</a>"#);
}

mod posts {
    pub async fn index() {}
    pub async fn show() {}
}

mod comments {
    pub async fn show() {}
}

mod admin {
    pub mod posts {
        pub async fn show() {}
    }
}

async fn render_with_routes(root: &Path, view: View) -> laravel::Result<String> {
    render_with_routes_in_order(root, view, false).await
}

async fn render_with_routes_in_order(root: &Path, view: View, reversed: bool) -> laravel::Result<String> {
    Application::configure()
        .replace_env(Env::from_iter([("APP_BASE_PATH", root.to_str().unwrap())]))
        .with_routing(move |routing, _| {
            routing.routes(move |route: &mut Router| {
                let mut routes: [fn(&mut Router); 4] = [
                    |route| {
                        route.get("/posts", posts::index);
                    },
                    |route| {
                        route.get("/posts/{post}", posts::show);
                    },
                    |route| {
                        route.get("/posts/{post}/comments/{comment}", comments::show);
                    },
                    |route| {
                        route.get("/admin/posts/{post:slug}", admin::posts::show);
                    },
                ];
                if reversed {
                    routes.reverse();
                }
                for register in routes {
                    register(route);
                }
            });
        })
        .create()
        .scope(async move || view.render().map(Html::into_string))
        .await
}

#[tokio::test]
async fn views_link_to_routes_by_their_handlers_paths() {
    let root = root(
        "routes",
        &[(
            "resources/views/links.html",
            r#"{{ route("posts::index") }}
{{ route("views::posts::show", post) }}
{{ route("admin::posts::show", 3) }}
{{ route("admin::posts::show", post) }}
{{ route("comments::show", post, "a b") }}
{{ route("posts::index", page=2, sort="new") }}
{{ route("comments::show", post, comment=4) }}"#,
        )],
    );

    let html = render_with_routes(
        &root,
        view(
            "links",
            data! { post => data! { id => 1, slug => "hello", title => "Hello" } },
        ),
    )
    .await
    .unwrap();

    assert_eq!(
        html.lines().collect::<Vec<_>>(),
        [
            "http://localhost/posts",
            "http://localhost/posts/1",
            "http://localhost/admin/posts/3",
            "http://localhost/admin/posts/hello",
            "http://localhost/posts/1/comments/a%20b",
            "http://localhost/posts?page=2&amp;sort=new",
            "http://localhost/posts/1/comments/4",
        ]
    );
}

#[tokio::test]
async fn linking_to_routes_explains_what_went_wrong() {
    let root = root(
        "route-errors",
        &[
            ("resources/views/missing.html", r#"{{ route("comments::show", 1) }}"#),
            (
                "resources/views/no-id.html",
                r#"{{ route("views::posts::show", post) }}"#,
            ),
        ],
    );
    let error = |name: &'static str| {
        let root = &root;
        async move {
            render_with_routes(root, view(name, data! { post => data! { title => "Hello" } }))
                .await
                .unwrap_err()
                .to_string()
        }
    };

    let missing = error("missing").await;
    assert!(missing.contains("missing parameter `comment`"), "{missing}");

    let no_id = error("no-id").await;
    assert!(no_id.contains("uses its `id`, which this one doesn't have"), "{no_id}");
}

#[tokio::test]
async fn views_name_routes_by_whole_parts_of_their_handlers_paths_in_any_order() {
    let root = root(
        "route-names",
        &[
            (
                "resources/views/names.html",
                r#"{{ route("http::views::posts::index") }}
{{ route("views::posts::index") }}
{{ route("posts::index") }}
{{ route("index") }}"#,
            ),
            ("resources/views/partial.html", r#"{{ route("ndex") }}"#),
            ("resources/views/partial-path.html", r#"{{ route("sts::index") }}"#),
            ("resources/views/ambiguous.html", r#"{{ route("posts::show", 1) }}"#),
            ("resources/views/unknown.html", r#"{{ route("users::show", 1) }}"#),
        ],
    );

    for reversed in [false, true] {
        let render = |name: &'static str| render_with_routes_in_order(&root, view(name, ()), reversed);

        let html = render("names").await.unwrap();
        assert_eq!(
            html.lines().collect::<Vec<_>>(),
            ["http://localhost/posts"; 4],
            "{html}"
        );

        let partial = render("partial").await.unwrap_err().to_string();
        assert!(
            partial.contains("no route's handler is `ndex`: `route:list` lists them"),
            "{partial}"
        );

        let partial_path = render("partial-path").await.unwrap_err().to_string();
        assert!(
            partial_path.contains("no route's handler is `sts::index`: did you mean `http::views::posts::index`?"),
            "{partial_path}"
        );

        let ambiguous = render("ambiguous").await.unwrap_err().to_string();
        assert!(
            ambiguous.contains(
                "`posts::show` could be the handler of more than one route: name more of its path, \
                 such as `http::views::admin::posts::show` or `http::views::posts::show`"
            ),
            "{ambiguous}"
        );

        let unknown = render("unknown").await.unwrap_err().to_string();
        assert!(
            unknown.contains("no route's handler is `users::show`: did you mean `http::views::admin::posts::show`, `http::views::comments::show`, `http::views::posts::show`?"),
            "{unknown}"
        );
    }
}

fn vite_files(hot: bool) -> Vec<(&'static str, &'static str)> {
    let mut files = vec![
        (
            "public/build/.vite/manifest.json",
            r#"{"resources/js/app.ts": {"file": "assets/app-1a2b.js", "css": ["assets/app-3c4d.css"]}}"#,
        ),
        (
            "resources/views/head.html",
            r#"{{ vite("resources/js/app.ts") }}|{{ vite(["resources/js/app.ts"]) }}"#,
        ),
    ];
    if hot {
        files.push(("public/hot", "http://localhost:5173"));
    }
    files
}

#[tokio::test]
async fn vite_tags_come_from_the_build_manifest() {
    let root = root("vite-build", &vite_files(false));

    let html = render(&root, view("head", ())).await.unwrap();
    let (strings, list) = html.split_once('|').unwrap();

    assert_eq!(strings, list);
    assert!(
        strings.contains(r#"<link rel="stylesheet" href="/build/assets/app-3c4d.css">"#),
        "{html}"
    );
    assert!(
        strings.contains(r#"<script type="module" src="/build/assets/app-1a2b.js"></script>"#),
        "{html}"
    );
}

#[tokio::test]
async fn vite_uses_the_asset_url_for_built_files() {
    let root = root("vite-cdn", &vite_files(false));
    let app = Application::configure()
        .for_testing(&root)
        .with_env("ASSET_URL", "https://cdn.example.com/shop/")
        .create();

    let html = app
        .scope(async || view("head", ()).render().unwrap().into_string())
        .await;

    assert!(
        html.contains(r#"href="https://cdn.example.com/shop/build/assets/app-3c4d.css""#),
        "{html}"
    );
    assert!(
        html.contains(r#"src="https://cdn.example.com/shop/build/assets/app-1a2b.js""#),
        "{html}"
    );
}

#[tokio::test]
async fn vite_tags_point_at_the_dev_server_while_it_runs() {
    let root = root("vite-hot", &vite_files(true));

    let html = render(&root, view("head", ())).await.unwrap();

    assert!(html.contains(r#"src="http://localhost:5173/@vite/client""#), "{html}");
    assert!(
        html.contains(r#"src="http://localhost:5173/resources/js/app.ts""#),
        "{html}"
    );
}

#[tokio::test]
async fn pages_reload_once_the_server_restarts_while_vite_runs_in_debug() {
    let hot = root("vite-reload", &vite_files(true));
    let built = root("vite-reload-built", &vite_files(false));
    let head = |app: Application| async move {
        app.scope(async || view("head", ()).render().unwrap().into_string())
            .await
    };

    assert!(!head(app(&hot, false)).await.contains("EventSource"));
    assert!(!head(app(&built, true)).await.contains("EventSource"));

    let app = app(&hot, true);
    let html = head(app.clone()).await;
    assert!(html.contains(r#"new EventSource("/_laravel/reload")"#), "{html}");
    assert!(html.contains("laravel:restarted"), "{html}");
    assert!(html.contains(r#"addEventListener("pagehide""#), "{html}");
    assert!(html.contains(r#"addEventListener("pageshow""#), "{html}");

    let response = app.into_router().oneshot(get("/_laravel/reload")).await.unwrap();
    assert_eq!(response.headers()["content-type"], "text/event-stream");
    let frame = tokio::time::timeout(std::time::Duration::from_secs(2), response.into_body().frame())
        .await
        .expect("the ID should arrive while the stream stays open")
        .unwrap()
        .unwrap();
    let event = String::from_utf8(frame.into_data().unwrap().to_vec()).unwrap();
    let boot = event.strip_prefix("event: boot\ndata: ").unwrap().trim_end();
    assert!(html.contains(&format!(r#"let boot = "{boot}";"#)), "{html}\n{event}");
}

#[tokio::test]
async fn the_reload_stream_is_only_answered_in_debug_mode() {
    let root = root("vite-reload-production", &vite_files(true));

    app(&root, false).get("/_laravel/reload").await.assert_not_found();
}

fn get(uri: &str) -> http::Request<laravel::axum::body::Body> {
    http::Request::get(uri)
        .header("host", "localhost")
        .body(laravel::axum::body::Body::empty())
        .unwrap()
}

#[tokio::test]
async fn views_are_html_responses() {
    let root = root("responses", &[LAYOUT, INDEX, NAV]);
    let app = app(&root, false);

    app.get("/users")
        .await
        .assert_ok()
        .assert_header("content-type", "text/html; charset=utf-8")
        .assert_see_html("<li>Abigail</li>");
    app.get("/raw").await.assert_ok().assert_see_html("<h1>Raw</h1>");
}

#[tokio::test]
async fn views_that_fail_to_render_are_server_errors() {
    let root = root("failures", &[]);

    let response = app(&root, false).get("/missing").await;

    response.assert_internal_server_error();
    assert!(
        response
            .error()
            .is_some_and(|error| error.to_string().contains("`missing`"))
    );
}

#[tokio::test]
async fn templates_reload_in_debug_mode_only() {
    for (debug, expected) in [(true, "After"), (false, "Before")] {
        let root = root(&format!("reload-{debug}"), &[("resources/views/page.html", "Before")]);
        let app = app(&root, debug);
        let render = || app.scope(async || view("page", ()).render().unwrap().into_string());

        assert_eq!(render().await, "Before");
        std::fs::write(root.join("resources/views/page.html"), "After").unwrap();

        assert_eq!(render().await, expected, "debug: {debug}");
    }
}

#[tokio::test]
async fn the_jinja_the_docs_show_works() {
    let root = root(
        "jinja",
        &[
            (
                "resources/views/layouts/base.html",
                "<title>{% block title %}Laravel{% endblock %}</title>{% block content %}{% endblock %}",
            ),
            (
                "resources/views/components.html",
                r#"{% macro button(label, type="button") %}<button type="{{ type }}">{{ label }}</button>{% endmacro %}{% macro card(title) %}<section><h2>{{ title }}</h2>{{ caller() }}</section>{% endmacro %}"#,
            ),
            (
                "resources/views/page.html",
                concat!(
                    r#"{% extends "layouts.base" %}{% import "components" as ui %}"#,
                    r#"{% block title %}Orders - {{ super() }}{% endblock %}"#,
                    r#"{% block content %}"#,
                    r#"{% set total = orders|map(attribute="total")|sum %}"#,
                    r#"{% for order in orders %}<i class="{{ loop.cycle("odd", "even") }}">{{ loop.index }}</i>{% if loop.index == 2 %}{% break %}{% endif %}{% endfor %}"#,
                    r#"{% for missing in [] %}x{% else %}<p>None</p>{% endfor %}"#,
                    r#"{{ ui.button("Save", type="submit") }}"#,
                    r#"{% call ui.card("Total") %}{{ total }}{% endcall %}"#,
                    r#"{% include "partials.promo" ignore missing %}"#,
                    r#"{# a comment #}{% endblock %}"#,
                ),
            ),
        ],
    );
    let orders = [data! { total => 5 }, data! { total => 7 }, data! { total => 9 }];

    let html = render(&root, view("page", data! { orders })).await.unwrap();

    assert_eq!(
        html,
        concat!(
            "<title>Orders - Laravel</title>",
            r#"<i class="odd">1</i><i class="even">2</i>"#,
            "<p>None</p>",
            r#"<button type="submit">Save</button>"#,
            "<section><h2>Total</h2>21</section>",
        )
    );
}

#[tokio::test]
async fn templates_have_the_csrf_helpers() {
    let root = root(
        "csrf",
        &[(
            "resources/views/form.html",
            r#"<meta name="csrf-token" content="{{ csrf_token() }}"><form>{{ csrf_field() }}</form>"#,
        )],
    );
    let app = with_session(&root)
        .with_routing(|routing, _| {
            routing.web(|route: &mut Router| {
                route.get("/form", |request: Request| async move {
                    Ok::<_, laravel::Error>(format!("{}{}", request.session()?.token(), view("form", ()).render()?))
                });
            });
            routing.routes(|route: &mut Router| {
                route.get("/sessionless", || async { view("form", ()) });
            });
        })
        .create();

    let response = app.get("/form").await;
    let body = response.assert_ok().text();
    let (token, html) = body.split_at(40);
    assert_eq!(
        html,
        format!(
            r#"<meta name="csrf-token" content="{token}"><form><input type="hidden" name="_token" value="{token}" autocomplete="off"></form>"#
        )
    );

    let response = app.get("/sessionless").await;
    response.assert_internal_server_error();
    assert!(
        response
            .error()
            .is_some_and(|error| error.to_string().contains("needs a session")),
        "{:?}",
        response.error()
    );
}

#[tokio::test]
async fn the_js_filter_is_safe_in_any_attribute_and_script() {
    let root = root(
        "js",
        &[(
            "resources/views/alpine.html",
            r#"<div x-data="{{ data|js }}"></div><div x-data='{{ data|js }}'></div><script>const data = {{ data|js }};</script>"#,
        )],
    );
    let attack = r#"x" onmouseover="alert(1)" y=' autofocus onfocus=alert(2) </script><script>alert(3)</script> ` ${alert(4)} \"#;

    let html = render(&root, view("alpine", data! { data => [attack] })).await.unwrap();

    let expression = html
        .strip_prefix(r#"<div x-data=""#)
        .unwrap()
        .split_once('"')
        .unwrap()
        .0;
    assert_eq!(
        html,
        format!(
            r#"<div x-data="{expression}"></div><div x-data='{expression}'></div><script>const data = {expression};</script>"#
        )
    );
    for character in ['"', '\'', '<', '>', '&'] {
        assert!(!expression.contains(character), "{expression}");
    }

    let literal = expression
        .strip_prefix("JSON.parse(`")
        .unwrap()
        .strip_suffix("`)")
        .unwrap();
    assert!(!literal.contains('`') && !literal.contains('$'), "{literal}");
    assert_eq!(unescape(literal), serde_json::to_string(&[attack]).unwrap());
}

fn unescape(literal: &str) -> String {
    let mut characters = literal.chars();
    let mut unescaped = String::new();
    while let Some(character) = characters.next() {
        if character != '\\' {
            unescaped.push(character);
            continue;
        }
        match characters.next().unwrap() {
            'u' => {
                let code: String = characters.by_ref().take(4).collect();
                unescaped.push(char::from_u32(u32::from_str_radix(&code, 16).unwrap()).unwrap());
            }
            '\\' => unescaped.push('\\'),
            other => panic!("unexpected escape \\{other}"),
        }
    }
    unescaped
}

#[tokio::test]
async fn none_prints_nothing_and_booleans_print_as_in_html() {
    let root = root(
        "none",
        &[(
            "resources/views/input.html",
            "[{{ nickname }}][{{ admin }}][{{ guest }}]",
        )],
    );

    let html = render(
        &root,
        view(
            "input",
            data! { nickname => None::<String>, admin => true, guest => false },
        ),
    )
    .await
    .unwrap();

    assert_eq!(html, "[][true][false]");
}

#[tokio::test]
async fn the_escape_filter_escapes_as_printing_does() {
    let root = root(
        "escape-filter",
        &[("resources/views/note.html", r#"<p title="{{ note }}">{{ note|e }}</p>"#)],
    );

    let html = render(&root, view("note", data! { note => r#"a/b's "<c>""# }))
        .await
        .unwrap();

    let escaped = "a/b&#039;s &quot;&lt;c&gt;&quot;";
    assert_eq!(html, format!(r#"<p title="{escaped}">{escaped}</p>"#));
}

#[tokio::test]
async fn view_data_may_share_a_helpers_name() {
    let root = root(
        "shadow",
        &[
            ("resources/views/link.html", r#"<a href="{{ url }}">Docs</a>"#),
            ("resources/views/both.html", r#"{{ url }} {{ url("/") }}"#),
            ("resources/views/checkout.html", r#"{{ error("email") }}"#),
        ],
    );

    let html = render(&root, view("link", data! { url => "https://example.com" }))
        .await
        .unwrap();
    assert_eq!(html, r#"<a href="https://example.com">Docs</a>"#);

    let error = render(&root, view("both", data! { url => "https://example.com" }))
        .await
        .unwrap_err();
    assert!(
        error
            .to_string()
            .starts_with("`url` is view data here, which hides the `url()` helper"),
        "{error}"
    );

    let error = render(&root, view("checkout", data! { error => "Payment failed" }))
        .await
        .unwrap_err();
    assert!(
        error
            .to_string()
            .starts_with("`error` is view data here, which hides the `error()` helper"),
        "{error}"
    );
}

#[tokio::test]
async fn template_errors_name_the_file_and_line() {
    let root = root(
        "template-errors",
        &[
            (
                "resources/views/layouts/base.html",
                "<main>\n{% block content %}{% endblock %}\n{{ footer }}</main>",
            ),
            (
                "resources/views/page.html",
                "{% extends \"layouts.base\" %}{% block content %}Hi{% endblock %}",
            ),
        ],
    );

    let error = render(&root, view("page", ())).await.unwrap_err();

    let layout = root.join("resources/views/layouts/base.html");
    assert!(error.is::<laravel::view::TemplateError>(), "{error:?}");
    assert!(
        error.to_string().contains(&format!("{}:3", layout.display())),
        "{error}"
    );
}

#[tokio::test]
async fn template_errors_keep_what_caused_them() {
    let root = root(
        "template-causes",
        &[("resources/views/page.html", r#"{% include "notes" %}"#)],
    );
    std::fs::write(root.join("resources/views/notes.html"), b"Caf\xe9").unwrap();

    let error = render(&root, view("page", ())).await.unwrap_err();

    assert!(error.is::<laravel::view::TemplateError>(), "{error:?}");
    assert!(error.to_string().contains("the view `notes` can't be read"), "{error}");
    assert!(
        error.chain().any(|cause| cause.to_string().contains("valid UTF-8")),
        "{error:#}"
    );
}

#[tokio::test]
async fn views_that_fail_to_render_are_located_where_they_were_made() {
    let root = root(
        "failure-location",
        &[("resources/views/broken.html", "{{ missing.name }}")],
    );
    let (broken, line) = (view("broken", ()), line!());
    let (missing, missing_line) = (view("missing", ()), line!());

    let errors = app(&root, true)
        .scope(async move || [broken.render().unwrap_err(), missing.render().unwrap_err()])
        .await;

    let locations = errors
        .each_ref()
        .map(|error| error.location().map(|at| (at.file(), at.line())));
    assert_eq!(locations, [Some((file!(), line)), Some((file!(), missing_line))]);
}

#[tokio::test]
async fn minijinja_renders_whichever_extension_its_registered_for() {
    let root = root(
        "extension",
        &[
            (
                "resources/views/greeting.jinja",
                "{% include \"partials.name\" %}Hi {{ name }}",
            ),
            ("resources/views/partials/name.jinja", "-- "),
            ("resources/views/greeting.html", "<p>HTML</p>"),
        ],
    );
    let app = Application::configure()
        .replace_env(Env::from_iter([("APP_BASE_PATH", root.to_str().unwrap())]))
        .with_views(|views, _| {
            views.engine("jinja", laravel::view::MiniJinja::new());
        })
        .create();

    let html = app
        .scope(async || view("greeting", data! { name => "Taylor" }).render().unwrap())
        .await;

    assert_eq!(html.as_str(), "-- Hi Taylor");
}

struct Shouting;

impl laravel::foundation::ServiceProvider for Shouting {
    fn register(&self, app: &mut laravel::container::Registrar) {
        app.views().minijinja(|environment| {
            environment.add_filter("shout", |text: &str| format!("{}!", text.to_uppercase()));
            environment.add_filter("whisper", |text: &str| text.to_lowercase());
        });
    }
}

#[tokio::test]
async fn packages_and_the_application_configure_minijinja_together() {
    let root = root(
        "configured",
        &[
            (
                "resources/views/greeting.html",
                "{{ name|shout }} {{ name|whisper }} {{ cents|money }}",
            ),
            ("resources/views/note.jinja", "{{ name|shout }}"),
        ],
    );
    let app = Application::configure()
        .replace_env(Env::from_iter([("APP_BASE_PATH", root.to_str().unwrap())]))
        .with_providers(|providers| {
            providers.add(Shouting);
        })
        .with_views(|views, _| {
            views.engine("jinja", laravel::view::MiniJinja::new());
            views.minijinja(|environment| {
                environment.add_filter("money", |cents: i64| format!("${}.{:02}", cents / 100, cents % 100));
                environment.add_filter("whisper", |text: &str| format!("({text})"));
            });
        })
        .create();

    let (greeting, note) = app
        .scope(async || {
            (
                view("greeting", data! { name => "Taylor", cents => 1999 })
                    .render()
                    .unwrap(),
                view("note", data! { name => "Taylor" }).render().unwrap(),
            )
        })
        .await;

    assert_eq!(greeting.as_str(), "TAYLOR! (Taylor) $19.99");
    assert_eq!(note.as_str(), "TAYLOR!");
}

#[tokio::test]
async fn templates_read_the_session() {
    let root = root(
        "session",
        &[(
            "resources/views/status.html",
            r#"{{ session("status") }}{% if not session("missing") %}!{% endif %}"#,
        )],
    );
    let app = with_session(&root)
        .with_routing(|routing, _| {
            routing.web(|route: &mut Router| {
                route.get("/", |request: Request| async move {
                    request.session()?.put("status", "Saved");
                    Ok::<_, laravel::Error>(view("status", ()))
                });
            });
        })
        .create();

    app.get("/").await.assert_ok().assert_see("Saved!");
}

#[tokio::test]
async fn tests_see_which_view_rendered_with_what() {
    let root = root("assertions", &[LAYOUT, INDEX, NAV]);

    app(&root, false)
        .get("/users")
        .await
        .assert_view_is("users.index")
        .assert_view_has("users", ["Taylor", "Abigail"])
        .assert_view_has("users.1", "Abigail")
        .assert_view_missing("users.2")
        .assert_view_missing("title")
        .assert_view_present("users.0")
        .assert_view_where("users", |users: Vec<String>| users.len() == 2);
}

#[tokio::test]
async fn markup_is_displayed_as_it_is() {
    let root = root(
        "markup",
        &[("resources/views/post.html", "<h1>{{ title }}</h1>{{ body }}")],
    );

    let html = render(
        &root,
        view("post", data! { title => "<Hi>", body => "replaced" }).with_html("body", Html::raw("<p>Trusted</p>")),
    )
    .await
    .unwrap();

    assert_eq!(html, "<h1>&lt;Hi&gt;</h1><p>Trusted</p>");
}

#[tokio::test]
async fn minijinja_values_reach_layouts_without_serializing() {
    use std::sync::Arc;

    use laravel::view::minijinja::value::{Object, Value};

    #[derive(Debug)]
    struct Entry(&'static str);

    impl Object for Entry {
        fn call_method(
            self: &Arc<Self>,
            _: &laravel::view::minijinja::State<'_, '_>,
            method: &str,
            args: &[Value],
        ) -> Result<Value, laravel::view::minijinja::Error> {
            assert_eq!(method, "url");
            Ok(Value::from(format!("/{}/{}", args[0], self.0)))
        }
    }

    let root = root(
        "values",
        &[
            (
                "resources/views/layout.html",
                "<a href=\"{{ entry.url('blog') }}\">{{ title }}</a>{% block body %}{% endblock %}",
            ),
            (
                "resources/views/entry.html",
                r#"{% extends "layout" %}{% block body %}{{ body }}{% endblock %}"#,
            ),
        ],
    );

    let html = render(
        &root,
        view("entry", data! { entry => "serialized", title => "Data" })
            .with_value("entry", Value::from_object(Entry("hello")))
            .with_value("title", Value::from("<Value>"))
            .with_value("body", Value::from("replaced"))
            .with_html("body", Html::raw("<p>Trusted</p>")),
    )
    .await
    .unwrap();

    assert_eq!(html, "<a href=\"/blog/hello\">&lt;Value&gt;</a><p>Trusted</p>");
}

#[tokio::test]
async fn templates_have_react_refresh_while_vite_runs() {
    let root = root(
        "refresh",
        &[("resources/views/head.html", "{{ vite_react_refresh() }}")],
    );
    let built = render(&root, view("head", ())).await.unwrap();

    std::fs::create_dir_all(root.join("public")).unwrap();
    std::fs::write(root.join("public/hot"), "http://localhost:5173").unwrap();
    let hot = app(&root, true)
        .scope(async || view("head", ()).render().unwrap().into_string())
        .await;

    assert_eq!(built, "");
    assert!(hot.contains("http://localhost:5173/@react-refresh"), "{hot}");
}

#[tokio::test]
async fn the_views_data_takes_the_place_of_shared_data() {
    let root = root(
        "precedence",
        &[("resources/views/who.html", "{{ app }}: {{ user }}, {{ role }}")],
    );
    let app = Application::configure()
        .replace_env(Env::from_iter([("APP_BASE_PATH", root.to_str().unwrap())]))
        .with_views(|views, _| {
            views
                .share("app", "Laravel")
                .share("user", "nobody")
                .share("role", "guest");
        })
        .create();

    let html = app
        .scope(async || {
            laravel::view::share("user", "Taylor");
            laravel::view::share("role", "member");
            view("who", data! { role => "admin" }).render().unwrap()
        })
        .await;

    assert_eq!(html.as_str(), "Laravel: Taylor, admin");
}

#[tokio::test]
async fn one_engine_serves_each_application_its_own_templates() {
    let engine = std::sync::Arc::new(laravel::view::MiniJinja::new());
    let render_in = |name: &str, greeting: &str| {
        let root = root(name, &[("resources/views/hello.html", greeting)]);
        let engine = std::sync::Arc::clone(&engine);
        let app = Application::configure()
            .replace_env(Env::from_iter([
                ("APP_BASE_PATH", root.to_str().unwrap()),
                ("APP_DEBUG", "false"),
            ]))
            .with_views(move |views, _| {
                views.engine("html", engine);
            })
            .create();
        async move {
            let html = app
                .scope(async || view("hello", ()).render().unwrap().into_string())
                .await;
            drop(root);
            html
        }
    };

    assert_eq!(render_in("shared-engine-a", "Hello from A").await, "Hello from A");
    assert_eq!(render_in("shared-engine-b", "Hello from B").await, "Hello from B");
}

#[tokio::test]
async fn one_engine_finds_each_extensions_own_templates() {
    let root = root(
        "shared-engine-extensions",
        &[
            ("resources/views/page.html", r#"{% include "partials.name" %}"#),
            ("resources/views/partials/name.html", "HTML"),
            ("resources/views/note.jinja", r#"{% include "partials.name" %}"#),
            ("resources/views/partials/name.jinja", "Jinja"),
        ],
    );
    let engine = std::sync::Arc::new(laravel::view::MiniJinja::new());
    let app = Application::configure()
        .replace_env(Env::from_iter([
            ("APP_BASE_PATH", root.to_str().unwrap()),
            ("APP_DEBUG", "false"),
        ]))
        .with_views(move |views, _| {
            views
                .engine("html", std::sync::Arc::clone(&engine))
                .engine("jinja", engine);
        })
        .create();
    let render = |name: &'static str| app.scope(async move || view(name, ()).render().map(Html::into_string));

    assert_eq!(render("page").await.unwrap(), "HTML");
    assert_eq!(render("note").await.unwrap(), "Jinja");
}

const BUTTON: (&str, &str) = (
    "resources/views/components/button.html",
    concat!(
        r#"{% macro button(variant="primary", attrs={}) -%}"#,
        r#"<button {{ attributes(attrs).merge(type="button", class=["btn", {"btn-primary": variant == "primary", "btn-ghost": variant == "ghost"}]) }}>{{ caller() }}</button>"#,
        r#"{%- endmacro %}"#,
    ),
);

#[tokio::test]
async fn safe_attributes_are_markup_that_cant_end_the_attribute() {
    let root = root(
        "attributes-safe",
        &[(
            "resources/views/link.html",
            r#"<a {{ attributes({"title": title, "data-html": html|safe, "data-attack": attack|safe}) }}></a>"#,
        )],
    );

    let html = render(
        &root,
        view(
            "link",
            data! { title => "<b>", html => "a&amp;b", attack => r#"x" onclick="alert(1)"# },
        ),
    )
    .await
    .unwrap();

    assert_eq!(
        html,
        r#"<a title="&lt;b&gt;" data-html="a&amp;b" data-attack="x&quot; onclick=&quot;alert(1)"></a>"#
    );
}

#[tokio::test]
async fn attributes_pass_through_components_and_can_be_picked() {
    let root = root(
        "attributes-methods",
        &[
            BUTTON,
            (
                "resources/views/components/icon_button.html",
                concat!(
                    r#"{% from "components.button" import button %}"#,
                    r#"{% macro icon_button(icon, attrs={}) -%}"#,
                    r#"{% set attrs = attributes(attrs).merge({"aria-label": icon}, class="icon-button") %}"#,
                    r#"{% call button(attrs=attrs.except("id")) %}<i class="icon-{{ icon }}"></i>{% endcall %}"#,
                    r#"<span {{ attrs.only(["id"]) }}></span>"#,
                    r#"{%- endmacro %}"#,
                ),
            ),
            (
                "resources/views/page.html",
                concat!(
                    r#"{% from "components.icon_button" import icon_button %}"#,
                    r#"{{ icon_button("trash", attrs={"id": "delete", "class": "ml-2"}) }}"#,
                    r#"|{% set attrs = attributes({"id": "a", "hidden": true}) %}"#,
                    r#"{{ attrs.has("id") }} {{ attrs.has("class") }} {{ attrs.get("id") }} {{ attrs.get("hidden") }} [{{ attrs.get("title") }}]"#,
                    r#"|{% if attributes() %}some{% else %}none{% endif %} [{{ attributes(none) }}] [{{ attributes({"class": ["a", none, {"b": false}]})|e }}]"#,
                ),
            ),
        ],
    );

    let html = render(&root, view("page", ())).await.unwrap();

    assert_eq!(
        html,
        concat!(
            r#"<button type="button" class="btn btn-primary icon-button ml-2" aria-label="trash"><i class="icon-trash"></i></button>"#,
            r#"<span id="delete"></span>"#,
            r#"|true false a true []"#,
            r#"|none [] [class="a"]"#,
        )
    );
}

#[tokio::test]
async fn attributes_that_cant_be_displayed_are_template_errors() {
    let root = root(
        "attributes-errors",
        &[
            (
                "resources/views/name.html",
                r#"<a {{ attributes({"x onclick": "1"}) }}>"#,
            ),
            ("resources/views/list.html", r#"<a {{ attributes({"title": ["a"]}) }}>"#),
            ("resources/views/plain.html", r#"<a {{ attributes("title") }}>"#),
        ],
    );

    for (name, message) in [
        ("name", "`x onclick` isn't a valid attribute name"),
        (
            "list",
            "the attribute `title` is a sequence: only `class` may be a list or map",
        ),
        ("plain", "attributes are a map of names and values, not string"),
    ] {
        let error = render(&root, view(name, ())).await.unwrap_err();
        assert!(format!("{error:#}").contains(message), "{name}: {error:#}");
    }
}

#[tokio::test]
async fn the_component_attribute_guide_is_accurate() {
    let root = root(
        "attributes-guide",
        &[
            (
                "resources/views/components/button.html",
                r#"{% macro button(variant="primary", attrs={}) -%}
    <button {{ attributes(attrs).merge(type="button", class=["btn", {"btn-primary": variant == "primary", "btn-ghost": variant == "ghost"}]) }}>
        {{ caller() }}
    </button>
{%- endmacro %}

{% macro icon_button(icon, attrs={}) -%}
    {% call button(attrs=attributes(attrs).merge({"aria-label": icon}, class="icon-button")) %}
        <i class="icon-{{ icon }}"></i>
    {% endcall %}
{%- endmacro %}"#,
            ),
            (
                "resources/views/order.html",
                r#"{% from "components.button" import button, icon_button %}

{% call button(variant="ghost", attrs={
    "class": "mr-2",
    "type": "submit",
    "data-order": order.id,
    "title": "Ship to " ~ order.customer,
    "disabled": not order.can_ship,
    "hidden": order.hidden,
}) %}
    Ship order
{% endcall %}
{{ icon_button("trash", attrs={"class": "ml-2"}) }}
{% call button(attrs={
    "title": "Tom &amp; Jerry"|safe,
    "data-label": ("&times; " ~ label)|safe,
    "data-unmarked": "&times; " ~ label|safe,
}) %}
    Close
{% endcall %}"#,
            ),
        ],
    );
    let order = data! { id => 42, customer => "O'Brien & Sons", can_ship => false };

    let html = render(&root, view("order", data! { order, label => "Close" }))
        .await
        .unwrap();

    let html = html.split_whitespace().collect::<Vec<_>>().join(" ");
    assert_eq!(
        html,
        concat!(
            r#"<button type="submit" class="btn btn-ghost mr-2" data-order="42" title="Ship to O&#039;Brien &amp; Sons" disabled> Ship order </button> "#,
            r#"<button type="button" class="btn btn-primary icon-button ml-2" aria-label="trash"> <i class="icon-trash"></i> </button> "#,
            r#"<button type="button" class="btn btn-primary" title="Tom &amp; Jerry" data-label="&times; Close" data-unmarked="&amp;times; Close"> Close </button>"#,
        )
    );
}

fn within_seconds(seconds: u64, test: impl FnOnce() + Send + 'static) {
    let (done, finished) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        test();
        let _ = done.send(());
    });

    finished
        .recv_timeout(std::time::Duration::from_secs(seconds))
        .expect("the test finished in time");
}

#[test]
fn shared_data_can_share_data_as_its_serialized() {
    struct SharesMore;

    impl serde::Serialize for SharesMore {
        fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            laravel::view::share("inner", "shared while serializing");
            serializer.serialize_str("outer")
        }
    }

    within_seconds(5, || {
        let root = root(
            "share-reentrant",
            &[("resources/views/shared.html", "{{ outer }}, {{ inner }}")],
        );

        let html = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(app(&root, false).scope(async || {
                laravel::view::share("outer", SharesMore);
                view("shared", ()).render().map(Html::into_string)
            }));

        assert_eq!(html.unwrap(), "outer, shared while serializing");
    });
}

#[test]
fn configuring_the_engine_can_render_views() {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};

    static RENDERING: AtomicBool = AtomicBool::new(false);
    static FOOTER: Mutex<Option<String>> = Mutex::new(None);

    within_seconds(5, || {
        let root = root(
            "configure-reentrant",
            &[
                ("resources/views/page.html", "Page"),
                ("resources/views/footer.html", "Footer"),
            ],
        );

        let app = Application::configure()
            .replace_env(Env::from_iter([("APP_BASE_PATH", root.to_str().unwrap())]))
            .with_views(|views, _| {
                views.minijinja(|_| {
                    if !RENDERING.swap(true, Ordering::SeqCst) {
                        *FOOTER.lock().unwrap() = Some(view("footer", ()).render().unwrap().into_string());
                    }
                });
            })
            .create();

        let html = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(app.scope(async || view("page", ()).render().map(Html::into_string)));

        assert_eq!(html.unwrap(), "Page");
        assert_eq!(FOOTER.lock().unwrap().as_deref(), Some("Footer"));
    });
}

fn erroring_app(root: &Path, debug: bool) -> Application {
    Application::configure()
        .replace_env(Env::from_iter([
            ("APP_BASE_PATH", root.to_str().unwrap()),
            ("APP_DEBUG", if debug { "true" } else { "false" }),
        ]))
        .with_routing(|routing, _| {
            routing.routes(|route: &mut Router| {
                route.get("/missing", || async { Err::<(), _>(laravel::abort(404)) });
                route.get("/forbidden", || async {
                    Err::<(), _>(laravel::abort_with(403, "Only admins may see this."))
                });
                route.get("/broken", || async {
                    Err::<(), laravel::Error>(std::io::Error::other("the disk is full").into())
                });
            });
        })
        .create()
}

const ERROR_VIEWS: [(&str, &str); 3] = [
    ("resources/views/errors/404.html", "<h1>Lost? {{ status }}</h1>"),
    (
        "resources/views/errors/4xx.html",
        "<h1>{{ status }}: {{ message }}</h1>",
    ),
    ("resources/views/errors/5xx.html", "<h1>Sorry: {{ message }}</h1>"),
];

#[tokio::test]
async fn error_pages_are_the_apps_views_when_it_has_them() {
    let root = root("error-views", &ERROR_VIEWS);
    let app = erroring_app(&root, false);

    app.get("/missing")
        .await
        .assert_not_found()
        .assert_see_html("<h1>Lost? 404</h1>");
    app.get("/forbidden")
        .await
        .assert_status(403)
        .assert_see_html("<h1>403: Only admins may see this.</h1>");
    app.get("/broken")
        .await
        .assert_internal_server_error()
        .assert_see_html("<h1>Sorry: Server Error</h1>");

    app.get("/missing")
        .header("accept", "application/json")
        .await
        .assert_json(serde_json::json!({ "message": "Not Found" }));
}

#[tokio::test]
async fn failures_show_the_debug_page_in_debug_mode_whatever_the_views() {
    let root = root("error-views-debug", &ERROR_VIEWS);
    let app = erroring_app(&root, true);

    let broken = app.get("/broken").await;
    broken.assert_internal_server_error().assert_dont_see("Sorry");
    assert!(broken.text().contains("the disk is full"), "{}", broken.text());

    app.get("/missing").await.assert_see("Lost? 404");
}

#[tokio::test]
async fn without_a_working_view_errors_get_the_built_in_page() {
    for (name, files) in [
        ("none", &[][..]),
        (
            "broken",
            &[("resources/views/errors/404.html", "{{ undefined_variable.oops }}")],
        ),
    ] {
        let root = root(&format!("error-views-{name}"), files);

        let page = erroring_app(&root, false).get("/missing").await;
        page.assert_not_found();
        assert!(page.text().contains("Not Found"), "{name}: {}", page.text());
    }
}

fn dated(timezone: &str) -> (Application, TempDir) {
    let root = root(
        &format!("dates-{}", timezone.replace('/', "-")),
        &[
            ("resources/views/date.html", "{{ when|date }}"),
            (
                "resources/views/formatted.html",
                r#"{{ when|date("%b %-d, %Y %H:%M") }}"#,
            ),
            (
                "resources/views/elsewhere.html",
                r#"{{ when|date("%H:%M %Z", tz="Asia/Tokyo") }}"#,
            ),
            ("resources/views/for_humans.html", "{{ when|for_humans }}"),
            (
                "resources/views/compact_for_humans.html",
                "{{ when|compact_for_humans }}",
            ),
        ],
    );
    let app = Application::configure()
        .replace_env(Env::from_iter([
            ("APP_BASE_PATH", root.to_str().unwrap()),
            ("APP_TIMEZONE", timezone),
        ]))
        .create();

    (app, root)
}

async fn render_date(app: &Application, name: &str, when: serde_json::Value) -> laravel::Result<String> {
    let name = name.to_owned();
    app.scope(async move || view(name.as_str(), data! { when }).render().map(Html::into_string))
        .await
}

#[tokio::test]
async fn dates_default_to_utc_and_allow_explicit_display_conversion() {
    let (utc, _root) = dated("UTC");
    let (chicago, _other) = dated("America/Chicago");
    let late = serde_json::json!("2026-10-06T02:30:00Z");

    assert_eq!(
        render_date(&utc, "date", late.clone()).await.unwrap(),
        "October 6, 2026"
    );
    assert_eq!(
        render_date(&chicago, "date", late.clone()).await.unwrap(),
        "October 6, 2026"
    );
    assert_eq!(
        render_date(&chicago, "formatted", late.clone()).await.unwrap(),
        "Oct 6, 2026 02:30"
    );
    assert_eq!(render_date(&chicago, "elsewhere", late).await.unwrap(), "11:30 JST");
}

#[tokio::test]
async fn dates_come_as_timestamps_dates_or_unix_seconds() {
    let (app, _root) = dated("UTC");

    for when in [
        serde_json::json!("2026-10-05T14:30:00+02:00"),
        serde_json::json!("2026-10-05T12:30:00-00:00[UTC]"),
        serde_json::json!("2026-10-05T12:30:00"),
        serde_json::json!("2026-10-05"),
        serde_json::json!(1_791_210_600),
    ] {
        assert_eq!(render_date(&app, "date", when).await.unwrap(), "October 5, 2026");
    }
    assert_eq!(render_date(&app, "date", serde_json::Value::Null).await.unwrap(), "");

    let error = render_date(&app, "date", serde_json::json!("yesterday"))
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("`date` can't read `yesterday` as a date"),
        "{error}"
    );
}

#[tokio::test]
async fn for_humans_is_relative_to_the_applications_time() {
    let (app, _root) = dated("UTC");
    let posted = laravel::time::Timestamp::from_second(1_791_210_600).unwrap();
    app.travel_to(posted.checked_add(3.minutes()).unwrap());

    assert_eq!(
        render_date(&app, "for_humans", serde_json::json!(1_791_210_600))
            .await
            .unwrap(),
        "3 minutes ago"
    );
    app.travel(2.days());
    assert_eq!(
        render_date(&app, "for_humans", serde_json::json!(1_791_210_600))
            .await
            .unwrap(),
        "2 days ago"
    );

    app.travel_to("2026-10-05T18:00:00Z".parse::<laravel::time::Timestamp>().unwrap());
    for (date, expected) in [
        ("2026-10-05", "today"),
        ("2026-10-04", "1 day ago"),
        ("2026-10-20", "in 2 weeks"),
        ("2026-10-05T12:00:00", "6 hours ago"),
    ] {
        assert_eq!(
            render_date(&app, "for_humans", serde_json::json!(date)).await.unwrap(),
            expected,
            "{date}"
        );
    }
}

#[tokio::test]
async fn compact_for_humans_renders_timestamps_and_calendar_dates() {
    let (app, _root) = dated("UTC");
    app.travel_to("2026-10-05T18:00:00Z".parse::<laravel::time::Timestamp>().unwrap());

    for (value, expected) in [
        (serde_json::json!("2026-10-05T17:55:30Z"), "4m ago"),
        (serde_json::json!("2026-10-05T20:45:00Z"), "in 2h"),
        (serde_json::json!("2026-10-05"), "today"),
        (serde_json::json!("2026-10-20"), "in 2w"),
        (serde_json::Value::Null, ""),
    ] {
        assert_eq!(render_date(&app, "compact_for_humans", value).await.unwrap(), expected);
    }
}

#[tokio::test]
async fn view_routes_render_a_view_with_only_the_shared_data() {
    use laravel::testing::MakesConsoleRequests;

    let root = root(
        "view-route",
        &[("resources/views/about.html", "<h1>About {{ company }}</h1>")],
    );
    let app = Application::configure()
        .replace_env(Env::from_iter([("APP_BASE_PATH", root.to_str().unwrap())]))
        .with_views(|views, _| {
            views.share("company", "Laravel");
        })
        .with_routing(|routing, _| {
            routing.routes(|route| {
                route.view("/about", "about");
                route.view("/missing", "missing");
            });
        })
        .create();

    app.get("/about")
        .await
        .assert_ok()
        .assert_view_is("about")
        .assert_see_html("<h1>About Laravel</h1>");
    app.request(laravel::http::Method::HEAD, "/about").await.assert_ok();
    app.post("/about").await.assert_method_not_allowed();
    app.get("/missing").await.assert_internal_server_error();
    app.command("route:list")
        .await
        .assert_successful()
        .assert_output_contains("view about");
}

#[tokio::test]
async fn views_render_attached_old_input_without_leaking_passwords_or_files() {
    use std::collections::BTreeMap;

    use laravel::http::client::Attachment;
    use laravel::http::{IntoResponse, StatusCode, UploadedFile};
    use laravel::validation::{Validate, ValidationError};

    #[derive(Debug, serde::Deserialize, Validate)]
    struct Account {
        label: String,
        pin: laravel::hash::Password,
    }

    #[derive(Debug, serde::Deserialize, Validate)]
    #[validate(anyone)]
    struct PostForm {
        #[validate(min_length(10))]
        title: String,
        password: Option<String>,
        secret: Option<String>,
        accounts: BTreeMap<String, Account>,
        avatar: Option<UploadedFile>,
    }

    let root = root(
        "view-with-input",
        &[(
            "resources/views/form.html",
            concat!(
                r#"title={{ old("title") }}|"#,
                r#"pw={{ old("password") }}|"#,
                r#"secret={{ old("secret") }}|"#,
                r#"primary={{ old("accounts.primary.label") }}/{{ old("accounts.primary.pin") }}|"#,
                r#"dotted={{ old("accounts")["foo.bar"]|tojson }}|"#,
                r#"avatar={{ old("avatar") }}|"#,
                r#"err={{ error("title") }}"#,
            ),
        )],
    );

    let app = with_session(&root)
        .with_config(|config, _| {
            config.session.driver = laravel::config::session::Driver::Memory;
        })
        .with_errors(|errors, _| {
            errors.dont_flash(["secret"]);
        })
        .with_routing(|routing, _| {
            routing.web(|route| {
                route.post("/posts", |request: laravel::http::Request| async move {
                    match request.validate::<PostForm>().await {
                        Ok(_) => Ok(laravel::http::Response::new("ok")),
                        Err(ValidationError::Invalid(errors)) => Ok(view("form", ())
                            .with_errors(errors)
                            .with_input(&request)
                            .into_response()
                            .with_status(StatusCode::UNPROCESSABLE_ENTITY)),
                        Err(ValidationError::Failed(error)) => Err(error),
                    }
                });
            });
        })
        .create();

    app.post("/posts")
        .form([
            ("title", "Short"),
            ("password", "hunter2"),
            ("secret", "dont-flash-me"),
            ("accounts[primary][label]", "Home"),
            ("accounts[primary][pin]", "home-secret"),
            ("accounts[foo.bar][label]", "Work"),
            ("accounts[foo.bar][pin]", "nested-secret"),
        ])
        .attach("avatar", Attachment::fake("avatar.txt", 4))
        .await
        .assert_status(422)
        .assert_see(
            r#"title=Short|pw=|secret=|primary=Home/|dotted={"label":"Work"}|avatar=|err=The title field must be at least 10 characters."#,
        );
}

#[tokio::test]
async fn view_and_into_response_support_with_status() {
    use laravel::http::{IntoResponse, Json, StatusCode};

    let dir = root("with-status", &[("resources/views/errors.html", "err={{ message }}")]);

    let app = Application::configure()
        .replace_env(Env::from_iter([("APP_BASE_PATH", dir.to_str().unwrap())]))
        .with_routing(|routing, _| {
            routing.routes(|route: &mut Router| {
                route.get("/view-status", || async {
                    view("errors", data! { message => "invalid" }).with_status(422)
                });
                route.get("/text-status", || async { "Database unavailable".with_status(503) });
                route.get("/json-status", || async {
                    Json(serde_json::json!({ "queued": true })).with_status(StatusCode::ACCEPTED)
                });
            });
        })
        .create();

    app.get("/view-status")
        .await
        .assert_status(422)
        .assert_view_is("errors")
        .assert_see("err=invalid");

    app.get("/text-status")
        .await
        .assert_status(503)
        .assert_see("Database unavailable");

    app.get("/json-status")
        .await
        .assert_status(202)
        .assert_json_path("queued", true);
}

#[tokio::test]
async fn vite_includes_sri_hashes_and_request_scoped_csp_nonces() {
    let manifest = r#"{
        "resources/js/app.tsx": {
            "file": "assets/app-1a2b.js",
            "css": ["assets/app-3c4d.css"],
            "imports": ["_vendor.js"],
            "integrity": "sha384-appjs"
        },
        "_vendor.js": {
            "file": "assets/vendor-9e0f.js",
            "integrity": "sha384-vendorjs"
        },
        "resources/css/app.css": {
            "file": "assets/app-3c4d.css",
            "integrity": "sha384-appcss"
        }
    }"#;
    let root = root(
        "vite-sri-csp",
        &[
            ("public/build/.vite/manifest.json", manifest),
            (
                "resources/views/page.html",
                r#"{{ vite("resources/js/app.tsx") }}|<script nonce="{{ csp_nonce() }}">ok()</script>"#,
            ),
        ],
    );

    let nonce = std::process::id().to_string();
    let route_nonce = nonce.clone();

    let app = Application::configure()
        .for_testing(&root)
        .with_routing(move |routing, _| {
            routing.web(move |route| {
                route.get("/with-nonce", move || {
                    let route_nonce = route_nonce.clone();
                    async move {
                        laravel::view::use_csp_nonce(&route_nonce);
                        assert_eq!(laravel::view::csp_nonce().as_deref(), Some(route_nonce.as_str()));
                        view("page", ())
                    }
                });
                route.get("/without-nonce", || async {
                    assert_eq!(laravel::view::csp_nonce(), None);
                    view("page", ())
                });
            });
        })
        .create();

    let with_nonce = app.get("/with-nonce").await.assert_ok().text();
    assert!(
        with_nonce.contains(&format!(
            r#"<link rel="stylesheet" href="/build/assets/app-3c4d.css" integrity="sha384-appcss" nonce="{nonce}">"#
        )),
        "{with_nonce}"
    );
    assert!(
        with_nonce.contains(&format!(
            r#"<link rel="modulepreload" href="/build/assets/vendor-9e0f.js" integrity="sha384-vendorjs" nonce="{nonce}">"#
        )),
        "{with_nonce}"
    );
    assert!(
        with_nonce.contains(&format!(
            r#"<script type="module" src="/build/assets/app-1a2b.js" integrity="sha384-appjs" nonce="{nonce}"></script>"#
        )),
        "{with_nonce}"
    );
    assert!(
        with_nonce.contains(&format!(r#"<script nonce="{nonce}">ok()</script>"#)),
        "{with_nonce}"
    );

    let without_nonce = app.get("/without-nonce").await.assert_ok().text();
    assert!(
        without_nonce
            .contains(r#"<link rel="stylesheet" href="/build/assets/app-3c4d.css" integrity="sha384-appcss">"#),
        "{without_nonce}"
    );
    assert!(
        without_nonce
            .contains(r#"<script type="module" src="/build/assets/app-1a2b.js" integrity="sha384-appjs"></script>"#),
        "{without_nonce}"
    );
    assert!(
        without_nonce.contains(r#"<script nonce="">ok()</script>"#),
        "{without_nonce}"
    );
}

#[tokio::test]
async fn csp_nonce_applies_to_hot_vite_tags_react_refresh_and_reload_script() {
    let root = root(
        "vite-hot-csp",
        &[
            ("public/hot", "http://localhost:5173"),
            (
                "resources/views/hot.html",
                r#"{{ vite_react_refresh() }}|{{ vite("resources/js/app.tsx") }}"#,
            ),
        ],
    );

    let pid = std::process::id();
    let mut nonce = pid.to_string();
    nonce.push('"');
    nonce.push_str(&pid.to_string());
    let escaped = format!("{pid}&quot;{pid}");

    let app = Application::configure()
        .for_testing(&root)
        .with_env("APP_DEBUG", "true")
        .with_routing(move |routing, _| {
            routing.web(move |route| {
                route.get("/hot", move || {
                    let nonce = nonce.clone();
                    async move {
                        laravel::view::use_csp_nonce(&nonce);
                        view("hot", ())
                    }
                });
            });
        })
        .create();

    let html = app.get("/hot").await.assert_ok().text();
    let (refresh, tags) = html.split_once('|').unwrap();
    assert!(
        refresh.starts_with(&format!(r#"<script type="module" nonce="{escaped}">"#)),
        "{refresh}"
    );
    assert!(
        tags.contains(&format!(
            r#"<script type="module" src="http://localhost:5173/@vite/client" nonce="{escaped}"></script>"#
        )),
        "{tags}"
    );
    assert!(
        tags.contains(&format!(
            r#"<script type="module" src="http://localhost:5173/resources/js/app.tsx" nonce="{escaped}"></script>"#
        )),
        "{tags}"
    );
    assert!(
        tags.contains(&format!(r#"<script type="module" nonce="{escaped}">"#)),
        "dev reload script should include the escaped CSP nonce: {tags}"
    );
}
