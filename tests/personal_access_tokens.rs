use std::sync::LazyLock;

use laravel::auth::{
    Auth, Authenticatable, Authenticate, Authenticated, Passwords, PersonalAccessToken, RememberToken, RequireScopes,
    Scopes,
};
use laravel::config::database::ConnectionConfig;
use laravel::foundation::ApplicationBuilder;
use laravel::hash::{Password, PasswordHash};
use laravel::http::middleware::Throttle;
use laravel::http::{Json, NoContent};
use laravel::model::{self, Faker, IntoCreate, create, factory, model};
use laravel::rate_limit::Limit;
use laravel::str::random;
use laravel::testing::TestResponse;
use laravel::testing::prelude::*;
use laravel::time::{Timestamp, ToSpan};
use laravel::validation::{Valid, Validate, ValidatesRequest, invalid};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

laravel::auth::tokens_table!();

static PASSWORD: LazyLock<String> = LazyLock::new(|| random(24));

#[model]
#[derive(Authenticatable)]
pub struct User {
    pub id: i64,
    pub email: String,
    #[serde(skip)]
    pub password: PasswordHash,
    #[serde(skip)]
    pub remember_token: Option<RememberToken>,
}

#[factory(User)]
pub struct UserFactory;

impl UserFactory {
    fn definition(fake: &mut Faker) -> impl IntoCreate<User> {
        create!(User {
            email: fake.unique().email(),
            password: PASSWORD.as_str()
        })
    }
}

/// A second user type, which the session guard doesn't log in.
#[derive(Clone, Authenticatable)]
pub struct Team {
    pub id: i64,
    pub password: Option<PasswordHash>,
    pub remember_token: Option<RememberToken>,
}

#[derive(Deserialize, Validate)]
struct Credentials {
    #[validate(required)]
    email: String,
    #[validate(required)]
    password: Password,
}

impl ValidatesRequest for Credentials {
    async fn authorize(_: &Request) -> laravel::Result<bool> {
        Ok(true)
    }
}

async fn issue(auth: Auth<User>, Valid(form): Valid<Credentials>) -> laravel::Result<Json<Value>> {
    let Some(user) = auth.validate(&form.email, &form.password).await? else {
        invalid!(email => "These credentials do not match our records.");
    };

    let token = PersonalAccessToken::create(&user, "iPhone").await?;

    Ok(Json(json!({ "token": token.plain_text() })))
}

async fn log_in(auth: Auth<User>, Valid(form): Valid<Credentials>) -> laravel::Result<NoContent> {
    auth.attempt(&form.email, &form.password).remember(true).await?;

    Ok(NoContent)
}

async fn me(Authenticated(user): Authenticated<User>) -> String {
    user.email
}

async fn revoke_current(auth: Auth<User>) -> laravel::Result<NoContent> {
    if let Some(token) = auth.token().await? {
        token.revoke().await?;
    }

    Ok(NoContent)
}

async fn log_out(auth: Auth<User>) -> laravel::Result<NoContent> {
    auth.logout().await?;

    Ok(NoContent)
}

async fn can_cancel(auth: Auth<User>) -> laravel::Result<String> {
    Ok(auth.token_can("orders:cancel").await?.to_string())
}

async fn change_password(auth: Auth<User>) -> laravel::Result<Json<Value>> {
    let password = Password::from(random(24));
    auth.update_password(&password).await?;

    Ok(Json(json!({
        "changed": auth.check_password(&password).await?,
        "token": auth.token().await?.map(|token| token.name),
        "can_cancel": auth.token_can("orders:cancel").await?,
    })))
}

fn configure() -> ApplicationBuilder {
    let mut connection = ConnectionConfig::new("sqlite::memory:");
    connection.max_connections = 1;

    configure_on(connection)
}

fn configure_on(connection: ConnectionConfig) -> ApplicationBuilder {
    Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_config(move |config, _| {
            config.database.default = "app".into();
            config.database.add_connection("app", connection);
        })
        .with_auth(|auth, _| {
            auth.session::<model::Users<User>>();
            auth.tokens().prefix("acme_");
        })
        .with_routing(|routing, _| {
            routing.web(|route| {
                route.post("/login", log_in);
                route.get("/dashboard", me).middleware(Authenticate);
            });
            routing.api(|route| {
                route.post("/tokens", issue);
                route.middleware(Authenticate).group(|route| {
                    route.get("/user", me);
                    route.post("/password", change_password);
                    route.delete("/tokens/current", revoke_current);
                    route.post("/logout", log_out);
                    route.get("/can-cancel", can_cancel);
                    route
                        .get("/throttled", || async { "ok" })
                        .middleware(Throttle::new(Limit::per_minute(1)));
                    route
                        .get("/orders", || async { "orders" })
                        .middleware(RequireScopes::all(["orders:read"]));
                    route
                        .post("/orders", || async { "created" })
                        .middleware(RequireScopes::any(["orders:create", "orders:admin"]));
                });
            });
        })
}

async fn with_users(builder: ApplicationBuilder) -> laravel::Result<(Application, User, User)> {
    let app = builder.create();
    app.travel_to("2026-11-15T09:00:00Z".parse::<Timestamp>().unwrap());
    let (taylor, abigail) = app
        .scope(async || {
            let connection = laravel::db::default_connection()?;
            connection
                .schema()
                .create("users", |table| {
                    table.id();
                    table.string("email").unique();
                    table.string("password");
                    table.remember_token();
                })
                .await?;
            laravel::db::transaction(async |tx| migrate(tx).await).await?;

            let taylor = User::factory().create().await?;
            let abigail = User::factory().create().await?;

            Ok::<_, laravel::Error>((taylor, abigail))
        })
        .await?;

    Ok((app, taylor, abigail))
}

async fn token_for(app: &Application, user: &User, scopes: &[&str]) -> laravel::Result<String> {
    let user = user.clone();
    let scopes: Vec<String> = scopes.iter().map(|scope| (*scope).to_owned()).collect();

    app.scope(async move || {
        let token = PersonalAccessToken::create(&user, "test").scopes(scopes).await?;

        Ok(token.plain_text().to_owned())
    })
    .await
}

async fn user(app: &Application, token: &str) -> TestResponse {
    app.get("/api/user").token(token).await
}

/// Issue a token on another database, whose `user_id` column has its own integer type, such as
/// MySQL's unsigned `BIGINT`, and authenticate with it.
#[cfg(any(feature = "database-postgres", feature = "database-mysql"))]
async fn tokens_authenticate_on(connection: ConnectionConfig) -> laravel::Result<()> {
    let (app, taylor, abigail) = with_users(configure_on(connection)).await?;
    let token = token_for(&app, &taylor, &["orders:read"]).await?;

    user(&app, &token).await.assert_ok().assert_see(&taylor.email);
    app.get("/api/orders").token(&token).await.assert_ok();
    app.post("/api/orders").token(&token).await.assert_forbidden();
    let (mine, theirs) = app
        .scope(async || {
            Ok::<_, laravel::Error>((
                PersonalAccessToken::of(&taylor).await?,
                PersonalAccessToken::of(&abigail).await?,
            ))
        })
        .await?;
    assert_eq!(mine.len(), 1);
    assert!(mine[0].last_used_at.is_some());
    assert!(theirs.is_empty());

    Ok(())
}

#[cfg(feature = "database-postgres")]
#[tokio::test]
#[ignore = "requires LARAVEL_TEST_POSTGRES_URL pointing to a disposable database"]
async fn tokens_authenticate_on_postgres() -> laravel::Result<()> {
    let url = std::env::var("LARAVEL_TEST_POSTGRES_URL")?;

    tokens_authenticate_on(crate::support::fresh_database(&url, "omega_personal_access_tokens").await?).await
}

#[cfg(feature = "database-mysql")]
#[tokio::test]
#[ignore = "requires LARAVEL_TEST_MYSQL_URL pointing to a disposable MySQL or MariaDB database"]
async fn tokens_authenticate_on_mysql() -> laravel::Result<()> {
    let url = crate::support::mysql_or_mariadb_url().await?;

    tokens_authenticate_on(crate::support::fresh_database(&url, "omega_personal_access_tokens").await?).await
}

#[tokio::test]
async fn mobile_apps_exchange_credentials_for_a_token_and_revoke_it_to_log_out() -> laravel::Result<()> {
    let (app, taylor, _) = with_users(configure()).await?;

    app.post("/api/tokens")
        .json(json!({ "email": taylor.email, "password": "wrong-password" }))
        .await
        .assert_invalid(&["email"]);
    let response = app
        .post("/api/tokens")
        .json(json!({ "email": taylor.email, "password": PASSWORD.as_str() }))
        .await;
    let token = response.assert_ok().json()["token"].as_str().unwrap().to_owned();
    assert!(
        token.starts_with("acme_") && !token.starts_with("acme_000") && token.len() == "acme_".len() + 59,
        "{token}"
    );

    user(&app, &token).await.assert_ok().assert_see(&taylor.email);
    app.get("/api/user")
        .await
        .assert_unauthorized()
        .assert_header("www-authenticate", "Bearer");
    user(&app, "acme_wrong")
        .await
        .assert_unauthorized()
        .assert_header("www-authenticate", r#"Bearer error="invalid_token""#);
    let another = token_for(&app, &taylor, &["*"]).await?;
    user(&app, &format!("{}{}", &another[..16], &token[16..]))
        .await
        .assert_unauthorized();
    user(&app, &token[..token.len() - 1]).await.assert_unauthorized();

    app.delete("/api/tokens/current")
        .token(&token)
        .await
        .assert_no_content();
    user(&app, &token).await.assert_unauthorized();

    Ok(())
}

#[tokio::test]
async fn only_the_token_guard_challenges_guests_on_api_routes() {
    struct ApiKeys;

    impl laravel::auth::RequestGuard for ApiKeys {
        type User = User;

        async fn user(&self, _: &mut Request) -> laravel::Result<Option<User>> {
            Ok(None)
        }
    }

    let app = configure()
        .with_services(|services| {
            services.instance(ApiKeys);
        })
        .with_routing(|routing, _| {
            routing.api(|route| {
                route.get("/me", me);
                route
                    .get("/keys", me)
                    .middleware(Authenticate::via::<ApiKeys>().optional());
            });
        })
        .create();

    app.get("/api/me")
        .header("authorization", "bEaReR invalid")
        .await
        .assert_unauthorized()
        .assert_header("www-authenticate", r#"Bearer error="invalid_token""#);
    app.get("/api/keys")
        .token("invalid")
        .await
        .assert_unauthorized()
        .assert_header_missing("www-authenticate");
}

#[tokio::test]
async fn tokens_store_only_their_sha256() -> laravel::Result<()> {
    let (app, taylor, _) = with_users(configure()).await?;
    let token = token_for(&app, &taylor, &["*"]).await?;

    let stored: Vec<(String, String)> = app
        .scope(async || {
            laravel::db::table("personal_access_tokens")
                .select(["token", "scopes"])
                .get()
                .await
        })
        .await?;
    let entropy = &token["acme_".len() + 11..token.len() - 8];

    assert_eq!(
        stored,
        [(
            hex::encode(Sha256::digest(format!("acme_{entropy}"))),
            r#"["*"]"#.to_owned()
        )]
    );
    user(&app, &token[5..]).await.assert_unauthorized();
    user(&app, &token.replacen("acme_", "fake_", 1))
        .await
        .assert_unauthorized();

    Ok(())
}

#[tokio::test]
async fn scopes_limit_what_a_token_may_do() -> laravel::Result<()> {
    let (app, taylor, _) = with_users(configure()).await?;
    let reader = token_for(&app, &taylor, &["orders:read"]).await?;
    let admin = token_for(&app, &taylor, &["orders:admin", "orders:cancel"]).await?;
    let everything = token_for(&app, &taylor, &["*"]).await?;

    app.get("/api/orders").token(&reader).await.assert_ok();
    app.post("/api/orders")
        .token(&reader)
        .await
        .assert_forbidden()
        .assert_header(
            "www-authenticate",
            r#"Bearer error="insufficient_scope", scope="orders:create orders:admin""#,
        )
        .assert_see("Invalid scope provided.");
    app.get("/api/orders").token(&admin).await.assert_forbidden();
    app.post("/api/orders").token(&admin).await.assert_ok();
    app.get("/api/orders").token(&everything).await.assert_ok();
    app.post("/api/orders").token(&everything).await.assert_ok();

    app.get("/api/can-cancel").token(&reader).await.assert_see("false");
    app.get("/api/can-cancel").token(&admin).await.assert_see("true");

    Ok(())
}

#[tokio::test]
async fn routes_without_a_group_or_session_accept_tokens() -> laravel::Result<()> {
    let (app, taylor, _) = with_users(configure().with_routing(|routing, _| {
        routing.api(|route| {
            route
                .post("/session", me)
                .middleware(laravel::session::StartSession)
                .middleware(Authenticate);
        });
        routing.routes(|route| {
            route.post("/rpc/user", me).middleware(Authenticate);
            route
                .post("/rpc/session", me)
                .middleware(laravel::session::StartSession)
                .middleware(Authenticate);
            route
                .post("/rpc/orders", me)
                .middleware(RequireScopes::all(["orders:read", "orders:create"]));
            route
                .post("/rpc/quoted", me)
                .middleware(RequireScopes::all(["orders:read", r#"say "hi""#]));
        });
    }))
    .await?;
    let admin = token_for(&app, &taylor, &["orders:read", "orders:create"]).await?;
    let reader = token_for(&app, &taylor, &["orders:read"]).await?;

    app.post("/rpc/user")
        .token(&reader)
        .await
        .assert_ok()
        .assert_see(&taylor.email)
        .assert_header_missing("set-cookie");
    app.post("/rpc/user")
        .await
        .assert_unauthorized()
        .assert_header("www-authenticate", "Bearer");
    app.post("/rpc/session")
        .token(&reader)
        .await
        .assert_unauthorized()
        .assert_header_missing("www-authenticate");
    app.post("/api/session")
        .token(&reader)
        .await
        .assert_unauthorized()
        .assert_header_missing("www-authenticate");
    app.post("/rpc/orders").token(&admin).await.assert_ok();
    app.post("/rpc/orders")
        .token(&reader)
        .await
        .assert_forbidden()
        .assert_header(
            "www-authenticate",
            r#"Bearer error="insufficient_scope", scope="orders:read orders:create""#,
        );
    app.post("/rpc/orders")
        .await
        .assert_unauthorized()
        .assert_header("www-authenticate", r#"Bearer scope="orders:read orders:create""#);
    app.post("/rpc/orders")
        .token("invalid")
        .await
        .assert_unauthorized()
        .assert_header(
            "www-authenticate",
            r#"Bearer error="invalid_token", scope="orders:read orders:create""#,
        );
    app.post("/rpc/quoted")
        .await
        .assert_unauthorized()
        .assert_header("www-authenticate", "Bearer");

    Ok(())
}

#[tokio::test]
async fn a_request_guards_scopes_limit_its_user() -> laravel::Result<()> {
    struct ApiKeys;
    struct AdminKeys;

    impl laravel::auth::RequestGuard for ApiKeys {
        type User = User;

        async fn user(&self, request: &mut Request) -> laravel::Result<Option<User>> {
            let scopes: Scopes = ["orders:read"].into_iter().collect();
            request.extensions_mut().insert(scopes);

            User::find(1).await
        }
    }

    impl laravel::auth::RequestGuard for AdminKeys {
        type User = User;

        async fn user(&self, _: &mut Request) -> laravel::Result<Option<User>> {
            User::find(1).await
        }
    }

    let (app, ..) = with_users(
        configure()
            .with_services(|services| {
                services.instance(ApiKeys);
                services.instance(AdminKeys);
            })
            .with_routing(|routing, _| {
                routing.api(|route| {
                    route.middleware(Authenticate::via::<ApiKeys>()).group(|route| {
                        route.get("/keys/can-cancel", can_cancel);
                        route
                            .post("/keys/orders", || async { "created" })
                            .middleware(RequireScopes::all(["orders:create"]));
                        route
                            .post("/keys/admin/orders", || async { "created" })
                            .middleware(Authenticate::via::<AdminKeys>())
                            .middleware(RequireScopes::all(["orders:create"]));
                    });
                });
            }),
    )
    .await?;

    app.post("/api/keys/orders")
        .await
        .assert_forbidden()
        .assert_header_missing("www-authenticate");
    app.get("/api/keys/can-cancel").await.assert_see("false");
    app.post("/api/keys/admin/orders").await.assert_ok();

    Ok(())
}

#[tokio::test]
async fn a_token_authenticates_once_on_api_routes_only() -> laravel::Result<()> {
    let (app, taylor, _) = with_users(configure()).await?;
    let token = token_for(&app, &taylor, &["orders:read"]).await?;

    app.scope(async || {
        let fake = laravel::event::fake();
        app.get("/dashboard")
            .token(&token)
            .await
            .assert_unauthorized()
            .assert_header_missing("www-authenticate");
        user(&app, &token).await.assert_ok().assert_header_missing("set-cookie");
        fake.assert_dispatched_times::<laravel::auth::events::UserAuthenticated<User>>(1);
    })
    .await;
    Ok(())
}

#[tokio::test]
async fn changing_a_password_from_a_phone_keeps_tokens_but_invalidates_browser_logins() -> laravel::Result<()> {
    let (app, taylor, _) = with_users(stateful()).await?;
    let session = log_in_on_the_web(&app, &taylor).await;
    let phone = token_for(&app, &taylor, &["profile:update"]).await?;
    let export = token_for(&app, &taylor, &["orders:read"]).await?;

    app.post("/api/password")
        .token(&phone)
        .await
        .assert_ok()
        .assert_json(json!({
            "changed": true, "token": "test", "can_cancel": false,
        }));
    user(&app, &phone).await.assert_ok();
    user(&app, &export).await.assert_ok();
    app.get("/api/user")
        .with_cookies_from(&session)
        .await
        .assert_unauthorized();
    app.get("/api/user")
        .cookie("remember_web", session.cookie("remember_web").unwrap())
        .await
        .assert_unauthorized();
    Ok(())
}

#[tokio::test]
async fn browser_logout_and_password_resets_leave_personal_access_tokens_valid() -> laravel::Result<()> {
    async fn reset(passwords: Passwords<User>, axum::Json(email): axum::Json<String>) -> laravel::Result<NoContent> {
        let mut link = String::new();
        passwords
            .send_reset_link_with(&email, |_, token| {
                link = token;
                async { Ok(()) }
            })
            .await?;
        passwords.reset(&email, &link, &Password::from(random(24))).await?;
        Ok(NoContent)
    }

    let (app, taylor, _) = with_users(stateful().with_routing(|routing, _| {
        routing.web(|route| {
            route.post("/reset", reset);
        });
    }))
    .await?;
    let phone = token_for(&app, &taylor, &["orders:read"]).await?;
    let session = log_in_on_the_web(&app, &taylor).await;

    app.post("/api/logout")
        .with_cookies_from(&session)
        .await
        .assert_no_content();
    user(&app, &phone).await.assert_ok();
    app.post("/reset").json(&taylor.email).await.assert_no_content();
    user(&app, &phone).await.assert_ok().assert_see(&taylor.email);
    Ok(())
}

#[tokio::test]
async fn tests_act_as_a_user_with_every_scope_or_only_some() -> laravel::Result<()> {
    let (app, taylor, _) = with_users(configure()).await?;

    app.post("/api/orders").acting_as(&taylor).await.assert_ok();
    app.post("/api/orders")
        .acting_as(&taylor)
        .with_scopes(["orders:create"])
        .await
        .assert_ok();
    app.get("/api/orders")
        .acting_as(&taylor)
        .with_scopes(["orders:create"])
        .await
        .assert_forbidden()
        .assert_header(
            "www-authenticate",
            r#"Bearer error="insufficient_scope", scope="orders:read""#,
        );
    app.get("/api/can-cancel")
        .acting_as(&taylor)
        .with_scopes(["orders:read"])
        .await
        .assert_see("false");
    app.get("/api/orders").await.assert_unauthorized();

    Ok(())
}

#[tokio::test]
async fn expired_tokens_stop_working_and_the_prune_command_deletes_them_a_day_later() -> laravel::Result<()> {
    let (app, taylor, _) = with_users(configure()).await?;
    app.travel_to("2026-11-15T09:00:00.750Z".parse::<Timestamp>()?);
    let (hourly, forever) = app
        .scope(async || {
            let hourly = PersonalAccessToken::create(&taylor, "hourly")
                .expires_in(1.hour())
                .await?;
            let forever = PersonalAccessToken::create(&taylor, "forever").await?;

            Ok::<_, laravel::Error>((hourly.plain_text().to_owned(), forever.plain_text().to_owned()))
        })
        .await?;

    app.travel_to("2026-11-15T10:00:00.749999Z".parse::<Timestamp>()?);
    user(&app, &hourly).await.assert_ok();
    app.travel_to("2026-11-15T10:00:00.750Z".parse::<Timestamp>()?);
    user(&app, &hourly)
        .await
        .assert_unauthorized()
        .assert_header("www-authenticate", r#"Bearer error="invalid_token""#);
    user(&app, &forever).await.assert_ok();

    app.travel_to("2026-11-16T09:59:00Z".parse::<Timestamp>().unwrap());
    app.command("auth:prune-tokens")
        .await
        .assert_successful()
        .assert_error_output_contains("No expired personal access tokens found.");
    app.travel_to("2026-11-16T10:00:01Z".parse::<Timestamp>().unwrap());
    app.command("auth:prune-tokens")
        .await
        .assert_successful()
        .assert_error_output_contains("1 expired personal access token deleted.");

    let names: Vec<String> = app
        .scope(async || {
            Ok::<_, laravel::Error>(
                PersonalAccessToken::of(&taylor)
                    .await?
                    .into_iter()
                    .map(|token| token.name)
                    .collect(),
            )
        })
        .await?;
    assert_eq!(names, ["forever"]);

    Ok(())
}

#[tokio::test]
async fn tokens_are_found_and_revoked_only_through_their_owner() -> laravel::Result<()> {
    let (app, taylor, abigail) = with_users(configure()).await?;
    token_for(&app, &taylor, &["orders:read"]).await?;
    token_for(&app, &taylor, &["*"]).await?;
    let abigails = token_for(&app, &abigail, &["*"]).await?;

    app.scope(async || {
        let tokens = PersonalAccessToken::of(&taylor).await?;
        assert_eq!(tokens.iter().map(|token| token.id).collect::<Vec<_>>(), [1, 2]);
        assert_eq!(tokens[0].scopes, ["orders:read"].into_iter().collect::<Scopes>());
        assert_eq!(serde_json::to_value(&tokens[1])?["scopes"], json!(["*"]));
        assert!(serde_json::to_value(&tokens[1])?.get("token").is_none());

        assert!(PersonalAccessToken::find(&abigail, 1).await?.is_none());
        assert_eq!(
            PersonalAccessToken::find(&taylor, 1).await?.map(|token| token.id),
            Some(1)
        );

        assert_eq!(PersonalAccessToken::revoke_all(&taylor).await?, 2);
        assert!(PersonalAccessToken::of(&taylor).await?.is_empty());

        Ok::<_, laravel::Error>(())
    })
    .await?;
    user(&app, &abigails).await.assert_ok();

    Ok(())
}

#[tokio::test]
async fn created_tokens_hold_the_times_that_were_stored() -> laravel::Result<()> {
    let connection = ConnectionConfig::new("sqlite::memory:").time_precision(3);
    let (app, taylor, _) = with_users(configure_on(connection)).await?;
    app.travel_to("2026-11-15T09:00:00.750999Z".parse::<Timestamp>()?);

    app.scope(async || {
        let created = PersonalAccessToken::create(&taylor, "iPhone")
            .expires_in(30.days())
            .await?
            .into_token();

        assert_eq!(created.created_at, "2026-11-15T09:00:00.750Z".parse::<Timestamp>()?);
        assert_eq!(created.expires_at, Some("2026-12-15T09:00:00.750Z".parse()?));
        assert_eq!(PersonalAccessToken::find(&taylor, created.id).await?, Some(created));

        Ok::<_, laravel::Error>(())
    })
    .await
}

#[tokio::test]
async fn tokens_record_when_they_were_last_used_to_the_minute() -> laravel::Result<()> {
    let (app, taylor, _) = with_users(configure()).await?;
    let token = token_for(&app, &taylor, &["*"]).await?;
    let last_used = async || {
        app.scope(async || Ok::<_, laravel::Error>(PersonalAccessToken::of(&taylor).await?[0].last_used_at))
            .await
    };

    assert_eq!(last_used().await?, None);
    user(&app, &token).await.assert_ok();
    assert_eq!(last_used().await?, Some("2026-11-15T09:00:00Z".parse()?));

    app.travel_to("2026-11-15T09:00:59Z".parse::<Timestamp>().unwrap());
    user(&app, &token).await.assert_ok();
    assert_eq!(last_used().await?, Some("2026-11-15T09:00:00Z".parse()?));

    app.travel_to("2026-11-15T09:01:00Z".parse::<Timestamp>().unwrap());
    user(&app, &token).await.assert_ok();
    assert_eq!(last_used().await?, Some("2026-11-15T09:01:00Z".parse()?));

    Ok(())
}

#[tokio::test]
async fn deleted_users_tokens_stop_working() -> laravel::Result<()> {
    let (app, taylor, _) = with_users(configure()).await?;
    let token = token_for(&app, &taylor, &["*"]).await?;

    app.scope(async || {
        laravel::db::table("users")
            .filter(laravel::db::col("id").eq(1))
            .delete()
            .await?;
        assert!(PersonalAccessToken::of(&taylor).await?.is_empty());
        Ok::<_, laravel::Error>(())
    })
    .await?;

    user(&app, &token).await.assert_unauthorized();

    Ok(())
}

#[tokio::test]
async fn logging_out_needs_a_session_so_token_clients_revoke_their_token_instead() -> laravel::Result<()> {
    let (app, taylor, _) = with_users(configure()).await?;
    let token = token_for(&app, &taylor, &["*"]).await?;

    app.post("/api/logout")
        .token(&token)
        .await
        .assert_internal_server_error()
        .assert_see("revoke the token");

    Ok(())
}

#[tokio::test]
async fn tokens_belong_only_to_the_session_guards_users_while_tokens_are_on() -> laravel::Result<()> {
    let (app, taylor, _) = with_users(configure()).await?;
    let team = Team {
        id: 1,
        password: None,
        remember_token: None,
    };
    let error = app
        .scope(async || PersonalAccessToken::create(&team, "deploy").await)
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("belong to the session guard's users"),
        "{error}"
    );

    let off = Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_auth(|auth, _| {
            auth.session::<model::Users<User>>();
        })
        .create();
    let error = off
        .scope(async || PersonalAccessToken::of(&taylor).await)
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("turn them on with `auth.tokens()`"),
        "{error}"
    );

    Ok(())
}

fn stateful() -> ApplicationBuilder {
    configure().with_middleware(|middleware, _| {
        middleware.stateful_api();
    })
}

async fn log_in_on_the_web(app: &Application, user: &User) -> TestResponse {
    let response = app
        .post("/login")
        .json(json!({ "email": user.email, "password": PASSWORD.as_str() }))
        .await;
    response.assert_no_content();
    response
}

#[tokio::test]
async fn the_stateful_api_authenticates_the_frontend_by_its_session_cookie() -> laravel::Result<()> {
    let (app, taylor, abigail) = with_users(stateful()).await?;
    let session = log_in_on_the_web(&app, &taylor).await;

    app.get("/api/user")
        .with_cookies_from(&session)
        .await
        .assert_ok()
        .assert_see(&taylor.email);
    app.post("/api/orders").with_cookies_from(&session).await.assert_ok();
    app.post("/api/orders")
        .with_cookies_from(&session)
        .header("sec-fetch-site", "same-site")
        .await
        .assert_forbidden()
        .assert_header("X-CSRF-Error", "token-mismatch");

    app.get("/api/user")
        .with_cookies_from(&session)
        .header("sec-fetch-site", "cross-site")
        .await
        .assert_unauthorized();

    app.get("/api/user")
        .cookie("remember_web", session.cookie("remember_web").unwrap())
        .await
        .assert_ok();
    let token = token_for(&app, &abigail, &["orders:read"]).await?;
    app.get("/api/user")
        .with_cookies_from(&session)
        .token(&token)
        .await
        .assert_ok()
        .assert_see(&abigail.email);
    app.post("/api/orders")
        .with_cookies_from(&session)
        .token(&token)
        .await
        .assert_forbidden();
    app.delete("/api/tokens/current")
        .token(&token)
        .await
        .assert_no_content();
    app.get("/api/user")
        .with_cookies_from(&session)
        .token(&token)
        .await
        .assert_unauthorized()
        .assert_header("www-authenticate", r#"Bearer error="invalid_token""#);
    app.get("/api/user")
        .with_cookies_from(&session)
        .header("Authorization", "Basic invalid")
        .await
        .assert_unauthorized()
        .assert_header("www-authenticate", "Bearer");

    Ok(())
}

#[tokio::test]
async fn stateful_api_works_without_tokens_and_keeps_the_previous_web_page() -> laravel::Result<()> {
    let app = Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_auth(|auth, _| {
            auth.session::<model::Users<User>>();
        })
        .with_middleware(|middleware, _| {
            middleware.stateful_api();
        })
        .with_routing(|routing, _| {
            routing.web(|route| {
                route.get("/dashboard", async || "home");
                route.post("/back", async || laravel::http::Redirect::back());
            });
            routing.api(|route| {
                route.get("/user", me).middleware(Authenticate);
                route.get("/ping", async || "pong");
            });
        })
        .create();

    app.get("/api/user")
        .await
        .assert_unauthorized()
        .assert_header_missing("www-authenticate")
        .assert_header_missing("set-cookie");
    let dashboard = app.get("/dashboard").await;
    let ping = app.get("/api/ping").with_cookies_from(&dashboard).await;
    ping.assert_ok();
    app.post("/back")
        .with_cookies_from(&ping)
        .await
        .assert_redirect_to("/dashboard");
    Ok(())
}

#[tokio::test]
async fn without_the_stateful_api_session_cookies_dont_authenticate_api_routes() -> laravel::Result<()> {
    let (app, taylor, _) = with_users(configure()).await?;
    let session = log_in_on_the_web(&app, &taylor).await;

    app.get("/api/user")
        .with_cookies_from(&session)
        .await
        .assert_unauthorized();

    Ok(())
}

#[tokio::test]
async fn throttles_count_each_tokens_user_separately() -> laravel::Result<()> {
    let (app, taylor, abigail) = with_users(configure()).await?;
    let taylors = token_for(&app, &taylor, &["*"]).await?;
    let abigails = token_for(&app, &abigail, &["*"]).await?;

    app.get("/api/throttled").token(&taylors).await.assert_ok();
    app.get("/api/throttled").token(&taylors).await.assert_status(429);
    app.get("/api/throttled").token(&abigails).await.assert_ok();

    Ok(())
}

#[tokio::test]
async fn user_token_can_works_in_policies_for_tokens_sessions_and_tests() -> laravel::Result<()> {
    struct Order {
        user_id: i64,
    }

    struct OrderPolicy;

    #[laravel::auth::policy]
    impl OrderPolicy {
        pub fn update(user: &User, order: &Order) -> bool {
            user.id == order.user_id && user.token_can("orders:update")
        }
    }

    async fn update_order(auth: Auth<User>, Params(owner_id): Params<i64>) -> laravel::Result<&'static str> {
        let order = Order { user_id: owner_id };
        auth.authorize(OrderPolicy::update, &order).await?;

        Ok("updated")
    }

    let (app, taylor, abigail) = with_users(
        configure()
            .with_middleware(|middleware, _| {
                middleware.stateful_api();
            })
            .with_routing(|routing, _| {
                routing.api(|route| {
                    route.post("/orders/{owner_id}", update_order).middleware(Authenticate);
                });
            }),
    )
    .await?;

    let read_only = token_for(&app, &taylor, &["orders:read"]).await?;
    let writable = token_for(&app, &taylor, &["orders:update"]).await?;

    app.post(format!("/api/orders/{}", taylor.id))
        .token(&writable)
        .await
        .assert_ok();
    app.post(format!("/api/orders/{}", taylor.id))
        .token(&read_only)
        .await
        .assert_forbidden();
    app.post(format!("/api/orders/{}", abigail.id))
        .token(&writable)
        .await
        .assert_forbidden();

    let session = log_in_on_the_web(&app, &taylor).await;
    app.post(format!("/api/orders/{}", taylor.id))
        .with_cookies_from(&session)
        .await
        .assert_ok();
    app.post(format!("/api/orders/{}", abigail.id))
        .with_cookies_from(&session)
        .await
        .assert_forbidden();

    app.post(format!("/api/orders/{}", taylor.id))
        .acting_as(&taylor)
        .with_scopes(["orders:read"])
        .await
        .assert_forbidden();
    app.post(format!("/api/orders/{}", taylor.id))
        .acting_as(&taylor)
        .with_scopes(["orders:update"])
        .await
        .assert_ok();

    Ok(())
}
