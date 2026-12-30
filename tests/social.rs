use std::collections::HashMap;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use laravel::auth::social::{self, Provider, User};
use laravel::config::social::Credentials;
use laravel::foundation::ApplicationBuilder;
use laravel::http::client;
use laravel::testing::TestResponse;
use laravel::testing::prelude::*;
use laravel::time::Timestamp;
use rstest::rstest;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use url::Url;

const CONSUMER_TENANT: &str = "9188040d-6c67-4c5b-b112-36a304b66dad";
const WORK_TENANT: &str = "c2e6a8f5-2b1d-4f5e-9a3b-1d2c3e4f5a6b";

async fn redirect(Params(provider): Params<Provider>) -> laravel::Result<Redirect> {
    social::redirect(provider)
}

async fn callback(Params(provider): Params<Provider>) -> laravel::Result<Response> {
    let user = match social::user(provider).await {
        Ok(user) => user,
        Err(social::Error::Denied) => return Ok(Redirect::to("/login").into_response()),
        Err(error) => return Err(error.into()),
    };

    Ok(Json(json!({
        "provider": user.provider,
        "id": user.id,
        "name": user.name,
        "nickname": user.nickname,
        "email": user.email.as_ref().map(|email| &email.address),
        "verified_email": user.verified_email(),
        "avatar": user.avatar,
        "token": user.token.access,
        "expires_at": user.token.expires_at.map(|expires_at| expires_at.to_string()),
        "scopes": user.token.scopes,
        "raw": user.raw,
    }))
    .into_response())
}

fn configure() -> ApplicationBuilder {
    Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_envs([
            ("GOOGLE_CLIENT_ID", "google-id"),
            ("GOOGLE_CLIENT_SECRET", "google-secret"),
            ("GITHUB_CLIENT_ID", "github-id"),
            ("GITHUB_CLIENT_SECRET", "github-secret"),
            ("MICROSOFT_CLIENT_ID", "microsoft-id"),
            ("MICROSOFT_CLIENT_SECRET", "microsoft-secret"),
        ])
        .with_routing(|routing, _| {
            routing.web(|route| {
                route.get("/auth/{provider}/redirect", redirect);
                route.get("/auth/{provider}/callback", callback);
            });
        })
}

fn id_token(claims: Value) -> String {
    let encode = |value: Value| URL_SAFE_NO_PAD.encode(value.to_string());

    format!("{}.{}.signature", encode(json!({ "alg": "RS256" })), encode(claims))
}

/// Visit the redirect route, and return its response with the authorization URL's query.
async fn start(app: &Application, provider: Provider) -> (TestResponse, HashMap<String, String>) {
    let response = app.get(format!("/auth/{provider}/redirect")).await;
    let location = Url::parse(response.header("location").expect("the redirect has a location")).unwrap();
    let query = location.query_pairs().into_owned().collect();

    (response, query)
}

async fn finish(app: &Application, provider: Provider, started: &TestResponse, query: &str) -> TestResponse {
    app.get(format!("/auth/{provider}/callback?{query}"))
        .with_cookies_from(started)
        .await
}

#[tokio::test]
async fn google_logins_exchange_the_code_with_pkce_and_read_the_id_token() {
    let app = configure().create();
    app.travel_to(Timestamp::from_second(1_800_000_000).unwrap());
    app.scope(async || {
        let claims = json!({
            "iss": "https://accounts.google.com",
            "aud": "google-id",
            "sub": "110169484474386276334",
            "name": "Taylor Otwell",
            "email": "taylor@laravel.com",
            "email_verified": true,
            "picture": "https://lh3.googleusercontent.com/a/taylor",
            "hd": "laravel.com",
        });
        let http = client::fake()
            .with(
                "oauth2.googleapis.com/token",
                json!({
                    "access_token": "ya29.token",
                    "expires_in": 3599,
                    "scope": "openid https://www.googleapis.com/auth/userinfo.email",
                    "token_type": "Bearer",
                    "id_token": id_token(claims.clone()),
                }),
            )
            .prevent_stray_requests();

        let (started, query) = start(&app, Provider::GOOGLE).await;

        assert!(
            started
                .header("location")
                .unwrap()
                .starts_with("https://accounts.google.com/o/oauth2/v2/auth?")
        );
        assert_eq!(query["client_id"], "google-id");
        assert_eq!(query["redirect_uri"], "http://localhost/auth/google/callback");
        assert_eq!(query["response_type"], "code");
        assert_eq!(query["scope"], "openid email profile");
        assert_eq!(query["state"].len(), 40);
        assert_eq!(query["code_challenge_method"], "S256");

        let callback = format!("state={}&code=4%2F0Ab", query["state"]);
        finish(&app, Provider::GOOGLE, &started, &callback)
            .await
            .assert_ok()
            .assert_exact_json(json!({
                "provider": "google",
                "id": "110169484474386276334",
                "name": "Taylor Otwell",
                "nickname": null,
                "email": "taylor@laravel.com",
                "verified_email": "taylor@laravel.com",
                "avatar": "https://lh3.googleusercontent.com/a/taylor",
                "token": "ya29.token",
                "expires_at": "2027-01-15T08:59:59Z",
                "scopes": ["openid", "https://www.googleapis.com/auth/userinfo.email"],
                "raw": claims,
            }));

        let sent = http.sent();
        assert_eq!(sent.len(), 1);
        let form = sent[0].data();
        assert_eq!(form["grant_type"], "authorization_code");
        assert_eq!(form["code"], "4/0Ab");
        assert_eq!(form["redirect_uri"], "http://localhost/auth/google/callback");
        assert_eq!(form["client_id"], "google-id");
        assert_eq!(form["client_secret"], "google-secret");
        let verifier = form["code_verifier"].as_str().unwrap();
        assert_eq!(
            URL_SAFE_NO_PAD.encode(Sha256::digest(verifier)),
            query["code_challenge"]
        );

        finish(&app, Provider::GOOGLE, &started, &callback)
            .await
            .assert_forbidden();
    })
    .await;
}

#[tokio::test]
async fn inertia_visits_leave_for_the_provider_with_a_full_page_load() {
    let app = configure().create();
    app.scope(async || {
        let _http = client::fake().with(
            "oauth2.googleapis.com/token",
            json!({
                "access_token": "ya29.token",
                "id_token": id_token(json!({
                    "iss": "https://accounts.google.com",
                    "aud": "google-id",
                    "sub": "110169484474386276334",
                })),
            }),
        );

        let started = app.get("/auth/google/redirect").header("x-inertia", "true").await;

        started.assert_status(409);
        let location = Url::parse(started.header("x-inertia-location").unwrap()).unwrap();
        assert_eq!(location.host_str(), Some("accounts.google.com"));
        let state = location
            .query_pairs()
            .find(|(key, _)| key == "state")
            .unwrap()
            .1
            .into_owned();

        finish(&app, Provider::GOOGLE, &started, &format!("state={state}&code=4%2F0Ab"))
            .await
            .assert_ok();
    })
    .await;
}

#[tokio::test]
async fn callbacks_with_another_state_are_forbidden_and_cancelled_logins_are_denied() {
    let app = configure().create();
    app.scope(async || {
        let _http = client::fake().prevent_stray_requests();

        let (started, _) = start(&app, Provider::GOOGLE).await;
        finish(&app, Provider::GOOGLE, &started, "state=forged&code=4%2F0Ab")
            .await
            .assert_forbidden();

        let (started, query) = start(&app, Provider::GOOGLE).await;
        let cancelled = format!("state={}&error=access_denied", query["state"]);
        finish(&app, Provider::GOOGLE, &started, &cancelled)
            .await
            .assert_redirect_to("http://localhost/login");
    })
    .await;
}

async fn log_in_with_microsoft(app: &Application, claims: Value) -> TestResponse {
    let _http = client::fake()
        .with(
            "login.microsoftonline.com/common/oauth2/v2.0/token",
            json!({ "access_token": "eyJ0", "expires_in": 3600, "id_token": id_token(claims) }),
        )
        .prevent_stray_requests();
    let (started, query) = start(app, Provider::MICROSOFT).await;

    finish(
        app,
        Provider::MICROSOFT,
        &started,
        &format!("state={}&code=M.C5", query["state"]),
    )
    .await
}

fn microsoft_claims(tenant: &str) -> Value {
    json!({
        "iss": format!("https://login.microsoftonline.com/{tenant}/v2.0"),
        "aud": "microsoft-id",
        "tid": tenant,
        "oid": "00000000-0000-0000-66f3-3332eca7ea81",
        "name": "Taylor Otwell",
        "email": "taylor@laravel.com",
    })
}

#[rstest]
#[case::work_account(None, WORK_TENANT, None)]
#[case::work_account_with_a_verified_domain(Some(json!(true)), WORK_TENANT, Some("taylor@laravel.com"))]
#[case::personal_account(None, CONSUMER_TENANT, Some("taylor@laravel.com"))]
#[tokio::test]
async fn microsoft_verifies_emails_of_personal_accounts_and_verified_domains(
    #[case] xms_edov: Option<Value>,
    #[case] tenant: &str,
    #[case] verified: Option<&str>,
) {
    let app = configure().create();
    app.scope(async || {
        let mut claims = microsoft_claims(tenant);
        if let Some(xms_edov) = xms_edov {
            claims["xms_edov"] = xms_edov;
        }

        let response = log_in_with_microsoft(&app, claims).await;

        response.assert_ok();
        assert_eq!(response.json()["id"], "00000000-0000-0000-66f3-3332eca7ea81");
        assert_eq!(response.json()["email"], "taylor@laravel.com");
        assert_eq!(response.json()["verified_email"], json!(verified));
    })
    .await;
}

#[tokio::test]
async fn id_tokens_for_another_client_are_rejected() {
    let app = configure().create();
    app.scope(async || {
        let mut claims = microsoft_claims(CONSUMER_TENANT);
        claims["aud"] = json!("another-app");

        log_in_with_microsoft(&app, claims)
            .await
            .assert_status(502)
            .assert_error_where(|error: &social::Error| {
                error.to_string() == "Microsoft's ID token has an unexpected `aud`: \"another-app\""
            });
    })
    .await;
}

#[tokio::test]
async fn github_logins_read_the_profile_and_the_primary_email() {
    let app = configure().create();
    app.scope(async || {
        let http = client::fake()
            .with(
                "github.com/login/oauth/access_token",
                json!({ "access_token": "gho_token", "scope": "read:user,user:email", "token_type": "bearer" }),
            )
            .with(
                "api.github.com/user/emails",
                json!([
                    { "email": "taylor@example.com", "primary": false, "verified": true },
                    { "email": "taylor@laravel.com", "primary": true, "verified": true },
                ]),
            )
            .with(
                "api.github.com/user",
                json!({
                    "id": 463230,
                    "login": "taylorotwell",
                    "name": "Taylor Otwell",
                    "email": null,
                    "avatar_url": "https://avatars.githubusercontent.com/u/463230",
                }),
            )
            .prevent_stray_requests();
        let (started, query) = start(&app, Provider::GITHUB).await;
        assert_eq!(query["scope"], "read:user user:email");

        let response = finish(
            &app,
            Provider::GITHUB,
            &started,
            &format!("state={}&code=a1b2", query["state"]),
        )
        .await;

        response.assert_ok().assert_exact_json(json!({
            "provider": "github",
            "id": "463230",
            "name": "Taylor Otwell",
            "nickname": "taylorotwell",
            "email": "taylor@laravel.com",
            "verified_email": "taylor@laravel.com",
            "avatar": "https://avatars.githubusercontent.com/u/463230",
            "token": "gho_token",
            "expires_at": null,
            "scopes": ["read:user", "user:email"],
            "raw": {
                "id": 463230,
                "login": "taylorotwell",
                "name": "Taylor Otwell",
                "email": null,
                "avatar_url": "https://avatars.githubusercontent.com/u/463230",
            },
        }));
        http.assert_sent(|request| {
            request.url() == "https://api.github.com/user"
                && request.has_header("authorization", "Bearer gho_token")
                && request.has_header("user-agent", "Laravel")
        });
    })
    .await;
}

#[tokio::test]
async fn unconfigured_providers_are_not_found() {
    let app = configure()
        .with_config(|config, _| {
            config.social.clients.remove("github");
        })
        .create();

    app.get("/auth/github/redirect")
        .await
        .assert_not_found()
        .assert_error_where(|error: &social::Error| matches!(error, social::Error::NotConfigured(provider) if *provider == Provider::GITHUB))
        .assert_see("Not Found")
        .assert_dont_see("GITHUB_CLIENT_ID");
    app.get("/auth/gitlab/redirect")
        .await
        .assert_not_found()
        .assert_error_where(
            |error: &social::Error| matches!(error, social::Error::UnknownProvider(provider) if *provider == "gitlab"),
        );
}

#[tokio::test]
async fn redirect_uris_replace_the_default_callback_url() {
    let app = configure()
        .with_env("GITHUB_REDIRECT_URI", "https://auth.example.com/github/done")
        .create();
    app.scope(async || {
        let (_, query) = start(&app, Provider::GITHUB).await;

        assert_eq!(query["redirect_uri"], "https://auth.example.com/github/done");
    })
    .await;
}

#[laravel::query]
struct SignIn {
    context: Option<String>,
}

/// The client of a sign-in from the site, or from the control panel with `?context=cp`. Both call
/// back to the site.
fn client_for(sign_in: &SignIn) -> Credentials {
    let (id, redirect) = match sign_in.context.as_deref() {
        Some("cp") => ("cp-id", "/sso/callback?context=cp"),
        _ => ("site-id", "/sso/callback"),
    };

    Credentials {
        client_id: id.into(),
        client_secret: format!("{id}-secret"),
        redirect: Some(redirect.into()),
    }
}

#[tokio::test]
async fn each_login_may_choose_its_client_and_callback_url() {
    async fn redirect(Query(sign_in): Query<SignIn>) -> laravel::Result<Redirect> {
        social::provider(Provider::GOOGLE)
            .client(client_for(&sign_in))
            .redirect()
    }

    async fn callback(Query(sign_in): Query<SignIn>) -> laravel::Result<Response> {
        let user = social::provider(Provider::GOOGLE)
            .client(client_for(&sign_in))
            .user()
            .await?;

        Ok(Json(json!({ "id": user.id })).into_response())
    }

    let app = configure()
        .with_config(|config, _| {
            config.social.clients.remove("google");
        })
        .with_routing(|routing, _| {
            routing.web(|route| {
                route.get("/sso/redirect", redirect);
                route.get("/sso/callback", callback);
            });
        })
        .create();
    app.scope(async || {
        let claims = json!({ "iss": "https://accounts.google.com", "aud": "cp-id", "sub": "1234" });
        let http = client::fake()
            .with(
                "oauth2.googleapis.com/token",
                json!({ "access_token": "ya29.token", "id_token": id_token(claims) }),
            )
            .prevent_stray_requests();

        let site = app.get("/sso/redirect").await;
        let site = Url::parse(site.header("location").unwrap()).unwrap();
        let site: HashMap<_, _> = site.query_pairs().into_owned().collect();
        assert_eq!(site["client_id"], "site-id");
        assert_eq!(site["redirect_uri"], "http://localhost/sso/callback");

        let started = app.get("/sso/redirect?context=cp").await;
        let location = Url::parse(started.header("location").unwrap()).unwrap();
        let query: HashMap<_, _> = location.query_pairs().into_owned().collect();
        assert_eq!(query["client_id"], "cp-id");
        assert_eq!(query["redirect_uri"], "http://localhost/sso/callback?context=cp");

        app.get(format!(
            "/sso/callback?context=cp&state={}&code=4%2F0Ab",
            query["state"]
        ))
        .with_cookies_from(&started)
        .await
        .assert_ok()
        .assert_exact_json(json!({ "id": "1234" }));

        let form = http.sent()[0].data();
        assert_eq!(form["client_id"], "cp-id");
        assert_eq!(form["client_secret"], "cp-id-secret");
        assert_eq!(form["redirect_uri"], "http://localhost/sso/callback?context=cp");
    })
    .await;
}

#[tokio::test]
async fn fakes_skip_the_provider() {
    let app = configure()
        .with_config(|config, _| {
            config.social.clients.remove("google");
        })
        .create();
    app.scope(async || {
        let social = social::fake()
            .with(
                Provider::GITHUB,
                User::fake("463230")
                    .name("Taylor")
                    .verified_email("taylor@laravel.com")
                    .raw(json!({ "company": "Laravel" })),
            )
            .denied(Provider::GOOGLE);

        app.get("/auth/github/redirect")
            .await
            .assert_redirect_to("https://social.fake/github/authorize");
        app.get("/auth/github/callback").await.assert_exact_json(json!({
            "provider": "github",
            "id": "463230",
            "name": "Taylor",
            "nickname": null,
            "email": "taylor@laravel.com",
            "verified_email": "taylor@laravel.com",
            "avatar": null,
            "token": "fake-token",
            "expires_at": null,
            "scopes": [],
            "raw": { "company": "Laravel" },
        }));
        app.get("/auth/google/callback")
            .await
            .assert_redirect_to("http://localhost/login");

        social.assert_redirected(Provider::GITHUB);
        let missing = std::panic::catch_unwind(|| social.assert_redirected(Provider::GOOGLE));
        assert!(missing.is_err());
    })
    .await;
}

/// A local OAuth 2.0 server, like GitLab's, that checks every step of a login: the client and
/// PKCE challenge at its authorization endpoint, the client secret and code verifier at its token
/// endpoint, and the access token it issued at its user info endpoint.
mod oauth_server {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    use axum::extract::{Form, Query, State};
    use axum::http::{HeaderMap, StatusCode, header};
    use axum::response::{IntoResponse, Response};
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use base64::Engine as _;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use serde_json::{Value, json};
    use sha2::{Digest, Sha256};

    pub const ACCESS_TOKEN: &str = "glpat-issued";

    #[derive(Default)]
    struct Codes {
        /// The challenge and callback URL of each code the server issued.
        issued: HashMap<String, (String, String)>,
    }

    type Shared = Arc<Mutex<Codes>>;

    /// Starts the server and returns its address, serving `user` at `user_info_path` (such as
    /// `/oauth/userinfo` for GitLab or `/api/v3/user` for GitHub Enterprise).
    pub async fn start(user_info_path: &'static str, user: Value) -> String {
        let shared = Shared::default();
        let router = Router::new()
            .route("/oauth/authorize", get(authorize))
            .route("/login/oauth/authorize", get(authorize))
            .route("/oauth/token", post(token))
            .route("/login/oauth/access_token", post(token))
            .route(
                user_info_path,
                get(move |headers: HeaderMap| async move {
                    let bearer = headers.get(header::AUTHORIZATION).and_then(|value| value.to_str().ok());
                    if bearer != Some(&format!("Bearer {ACCESS_TOKEN}")) {
                        return StatusCode::UNAUTHORIZED.into_response();
                    }
                    Json(user).into_response()
                }),
            )
            .with_state(shared);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        format!("http://{address}")
    }

    async fn authorize(State(shared): State<Shared>, Query(query): Query<HashMap<String, String>>) -> Response {
        if query.get("client_id").map(String::as_str) != Some("oauth-id")
            || query.get("response_type").map(String::as_str) != Some("code")
            || query.get("code_challenge_method").map(String::as_str) != Some("S256")
        {
            return (StatusCode::BAD_REQUEST, "invalid authorization request").into_response();
        }
        let redirect_uri = query["redirect_uri"].clone();
        let code = format!("code-{}", shared.lock().unwrap().issued.len() + 1);
        shared
            .lock()
            .unwrap()
            .issued
            .insert(code.clone(), (query["code_challenge"].clone(), redirect_uri.clone()));
        let location = format!("{redirect_uri}?code={code}&state={}", query["state"]);

        (StatusCode::FOUND, [(header::LOCATION, location)]).into_response()
    }

    async fn token(State(shared): State<Shared>, Form(form): Form<HashMap<String, String>>) -> Response {
        let refuse = |error: &str| (StatusCode::BAD_REQUEST, Json(json!({ "error": error }))).into_response();
        if form.get("client_id").map(String::as_str) != Some("oauth-id")
            || form.get("client_secret").map(String::as_str) != Some("oauth-secret")
        {
            return refuse("invalid_client");
        }
        let Some((challenge, redirect_uri)) = shared.lock().unwrap().issued.remove(&form["code"]) else {
            return refuse("invalid_grant");
        };
        let verified = URL_SAFE_NO_PAD.encode(Sha256::digest(&form["code_verifier"])) == challenge;
        if !verified || form["redirect_uri"] != redirect_uri || form["grant_type"] != "authorization_code" {
            return refuse("invalid_grant");
        }

        Json(json!({
            "access_token": ACCESS_TOKEN,
            "token_type": "Bearer",
            "expires_in": 7200,
            "refresh_token": "glrt-refresh",
            "scope": "openid profile email",
        }))
        .into_response()
    }
}

/// Logs in through the local OAuth server: visits the redirect route, follows it to the server's
/// authorization endpoint, and visits the callback the server sends the user back to.
async fn log_in_through(app: &Application, provider: &str) -> TestResponse {
    let started = app.get(format!("/auth/{provider}/redirect")).await;
    let authorize = started
        .header("location")
        .expect("the redirect has a location")
        .to_owned();
    let approved = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap()
        .get(&authorize)
        .send()
        .await
        .unwrap();
    assert_eq!(approved.status(), 302, "the server refused {authorize}");
    let callback = Url::parse(approved.headers()["location"].to_str().unwrap()).unwrap();

    app.get(format!("{}?{}", callback.path(), callback.query().unwrap()))
        .with_cookies_from(&started)
        .await
}

/// GitLab's address, read from the application's own configuration section.
struct GitLabSettings {
    url: String,
}

struct GitLab {
    url: String,
}

impl social::Driver for GitLab {
    fn authorize_url(&self) -> String {
        format!("{}/oauth/authorize", self.url)
    }

    fn token_url(&self) -> String {
        format!("{}/oauth/token", self.url)
    }

    fn scopes(&self) -> &[&str] {
        &["openid", "profile", "email"]
    }

    async fn user(&self, tokens: &social::Tokens<'_>) -> Result<social::Profile, social::Error> {
        tokens.user_info(format!("{}/oauth/userinfo", self.url)).await
    }
}

fn with_gitlab(url: &str) -> ApplicationBuilder {
    let url = url.to_owned();
    configure()
        .with_envs([
            ("GITLAB_CLIENT_ID", "oauth-id"),
            ("GITLAB_CLIENT_SECRET", "oauth-secret"),
        ])
        .with_config(move |config, _| {
            config.set(GitLabSettings { url });
        })
        .with_services(|app| {
            app.social().extend("gitlab", |config| GitLab {
                url: config.section::<GitLabSettings>().url.clone(),
            });
        })
}

#[tokio::test]
async fn added_providers_log_in_through_the_real_oauth_flow() {
    let claims = json!({
        "sub": "1234",
        "name": "Taylor Otwell",
        "preferred_username": "taylor",
        "email": "taylor@laravel.com",
        "email_verified": true,
        "picture": "https://gitlab.example.com/uploads/taylor.png",
        "groups": ["laravel"],
    });
    let server = oauth_server::start("/oauth/userinfo", claims.clone()).await;
    let app = with_gitlab(&server).create();
    app.travel_to(Timestamp::from_second(1_800_000_000).unwrap());
    app.scope(async || {
        let (_, query) = start(&app, Provider::new("gitlab")).await;
        assert_eq!(query["scope"], "openid profile email");
        assert_eq!(query["redirect_uri"], "http://localhost/auth/gitlab/callback");

        log_in_through(&app, "gitlab")
            .await
            .assert_ok()
            .assert_exact_json(json!({
                "provider": "gitlab",
                "id": "1234",
                "name": "Taylor Otwell",
                "nickname": "taylor",
                "email": "taylor@laravel.com",
                "verified_email": "taylor@laravel.com",
                "avatar": "https://gitlab.example.com/uploads/taylor.png",
                "token": oauth_server::ACCESS_TOKEN,
                "expires_at": "2027-01-15T10:00:00Z",
                "scopes": ["openid", "profile", "email"],
                "raw": claims,
            }));

        let (started, query) = start(&app, Provider::new("gitlab")).await;
        finish(
            &app,
            Provider::new("gitlab"),
            &started,
            &format!("state={}&code=forged", query["state"]),
        )
        .await
        .assert_status(502)
        .assert_error_where(|error: &social::Error| {
            error
                .to_string()
                .starts_with("gitlab refused the token exchange with HTTP 400 and `invalid_grant`")
        });
    })
    .await;
}

#[tokio::test]
async fn added_providers_without_credentials_are_not_found() {
    let app = with_gitlab("http://127.0.0.1:9")
        .with_config(|config, _| {
            config.social.clients.remove("gitlab");
        })
        .create();

    app.get("/auth/gitlab/redirect")
        .await
        .assert_not_found()
        .assert_error_where(
            |error: &social::Error| matches!(error, social::Error::NotConfigured(provider) if *provider == "gitlab"),
        );
}

#[tokio::test]
async fn profiles_without_an_id_fail_the_login() {
    let server = oauth_server::start("/oauth/userinfo", json!({ "email": "taylor@laravel.com" })).await;
    let app = with_gitlab(&server).create();
    app.scope(async || {
        log_in_through(&app, "gitlab")
            .await
            .assert_status(502)
            .assert_error_where(|error: &social::Error| error.to_string() == "gitlab's profile has no ID");
    })
    .await;
}

#[tokio::test]
async fn github_logs_in_through_an_enterprise_server() {
    let server = oauth_server::start(
        "/api/v3/user",
        json!({ "id": 7, "login": "taylor", "name": "Taylor Otwell", "email": "taylor@laravel.com" }),
    )
    .await;
    let app = configure()
        .with_envs([
            ("GITHUB_URL", server.as_str()),
            ("GITHUB_CLIENT_ID", "oauth-id"),
            ("GITHUB_CLIENT_SECRET", "oauth-secret"),
        ])
        .create();
    app.scope(async || {
        let response = log_in_through(&app, "github").await;

        // The server has no `/api/v3/user/emails`, so the profile's own address stays unverified...
        response.assert_ok();
        assert_eq!(response.json()["id"], "7");
        assert_eq!(response.json()["nickname"], "taylor");
        assert_eq!(response.json()["email"], "taylor@laravel.com");
        assert_eq!(response.json()["verified_email"], Value::Null);
    })
    .await;
}

#[tokio::test]
async fn an_added_provider_replaces_a_built_in_one_of_the_same_name() {
    let server = oauth_server::start("/oauth/userinfo", json!({ "sub": "mock-google-user" })).await;
    let app = configure()
        .with_envs([
            ("GOOGLE_CLIENT_ID", "oauth-id"),
            ("GOOGLE_CLIENT_SECRET", "oauth-secret"),
        ])
        .with_services(move |app| {
            app.social().extend(Provider::GOOGLE, move |_| GitLab { url: server });
        })
        .create();
    app.scope(async || {
        let response = log_in_through(&app, "google").await;

        response.assert_ok();
        assert_eq!(response.json()["provider"], "google");
        assert_eq!(response.json()["id"], "mock-google-user");
    })
    .await;
}

#[tokio::test]
async fn fakes_replace_added_providers() {
    let app = with_gitlab("http://127.0.0.1:9").create();
    app.scope(async || {
        let social = social::fake().with("gitlab", User::fake("42").name("Taylor"));

        app.get("/auth/gitlab/redirect")
            .await
            .assert_redirect_to("https://social.fake/gitlab/authorize");
        let response = app.get("/auth/gitlab/callback").await;
        assert_eq!(response.json()["provider"], "gitlab");
        assert_eq!(response.json()["id"], "42");
        social.assert_redirected("gitlab");

        app.get("/auth/bitbucket/redirect").await.assert_not_found();
    })
    .await;
}
