//! `model::Users` as the session guard's provider. A test binary of its own, because the
//! verification pages it marks are discovered per crate.

use std::sync::Mutex;

use laravel::auth::VerificationEmail;
use laravel::auth::{
    self, Auth, Authenticatable, Authenticate, Authenticated, EmailVerification, MustVerifyEmail, Passwords,
    RememberToken, UserProvider,
};
use laravel::config::database::ConnectionConfig;
use laravel::container::Inject;
use laravel::event::Event;
use laravel::foundation::ApplicationBuilder;
use laravel::hash::{Password, PasswordHash};
use laravel::mail::{self, Address};
use laravel::model::{self, Updated, create, model, update};
use laravel::rate_limit::Limit;
use laravel::testing::TestResponse;
use laravel::testing::prelude::*;
use laravel::time::Timestamp;
use laravel::validation::{Valid, Validate};
use serde::Deserialize;
use serde_json::json;

#[model]
#[derive(Authenticatable, MustVerifyEmail)]
pub struct User {
    pub id: i64,
    pub name: String,
    pub email: String,
    pub email_verified_at: Option<Timestamp>,
    #[serde(skip)]
    pub password: PasswordHash,
    #[serde(skip)]
    pub remember_token: Option<RememberToken>,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
}

impl From<&User> for Address {
    fn from(user: &User) -> Self {
        Self::new(&user.email)
    }
}

/// The columns of each `Updated<User>`, in order.
#[derive(Default)]
struct Updates(Mutex<Vec<Vec<&'static str>>>);

#[derive(Deserialize, Validate)]
#[validate(anyone)]
struct Login {
    #[validate(required)]
    email: String,
    #[validate(required)]
    password: Password,
    #[serde(default)]
    remember: bool,
}

#[derive(Deserialize, Validate)]
#[validate(anyone)]
struct UpdatePassword {
    #[validate(required)]
    password: Password,
}

#[auth::page(login)]
async fn show_login() -> &'static str {
    "Log in"
}

async fn login(auth: Auth<User>, Valid(form): Valid<Login>) -> laravel::Result<Redirect> {
    auth.attempt(&form.email, &form.password)
        .remember(form.remember)
        .await?;

    Ok(Redirect::to("/dashboard"))
}

async fn dashboard(user: Authenticated<User>) -> String {
    format!("Hello, {}", user.name)
}

async fn update_password(auth: Auth<User>, Valid(form): Valid<UpdatePassword>) -> laravel::Result<Redirect> {
    auth.update_password(&form.password).await?;

    Ok(Redirect::to("/dashboard"))
}

async fn logout(auth: Auth<User>) -> laravel::Result<Redirect> {
    auth.logout().await?;

    Ok(Redirect::to("/"))
}

#[auth::page(verification_notice)]
async fn verification_notice() -> &'static str {
    "Verify your email"
}

async fn send_verification(
    user: Authenticated<User>,
    verification: EmailVerification<User>,
) -> laravel::Result<Redirect> {
    verification.send_link(&user).await?;

    Ok(Redirect::back())
}

#[auth::page(verify_email)]
async fn verify_email(verification: EmailVerification<User>) -> laravel::Result<String> {
    let user = verification.verify().await?;

    Ok(format!("Verified {}", user.has_verified_email()))
}

fn sqlite_app() -> ApplicationBuilder {
    Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_config(|config, _| {
            let mut connection = ConnectionConfig::new("sqlite::memory:");
            connection.max_connections = 1;
            config.database.default = "app".into();
            config.database.add_connection("app", connection);
        })
}

fn app() -> Application {
    sqlite_app()
        .with_services(|app| {
            app.instance(Updates::default());
        })
        .with_events(|events, _| {
            events.listen(|event: Event<Updated<User>>, updates: Inject<Updates>| async move {
                let columns = event.changes.iter().map(|change| change.column).collect();
                updates.0.lock().unwrap().push(columns);
            });
        })
        .with_auth(|auth, _| {
            auth.session::<model::Users<User>>().discover(env!("CARGO_CRATE_NAME"));
        })
        .with_routing(|routing, _| {
            routing.web(|route| {
                route.get("/login", show_login);
                route.post("/login", login);
                route.post("/logout", logout);
                route.middleware(Authenticate).group(|route| {
                    route.get("/dashboard", dashboard);
                    route.post("/password", update_password);
                    route.get("/verify-email", verification_notice);
                    route.post("/verify-email", send_verification);
                    route.get("/verify-email/{id}/{hash}", verify_email);
                });
            });
        })
        .create()
}

/// An application with Taylor's account, whose password is `secret-password`, created at
/// 09:00.
async fn with_taylor() -> laravel::Result<(Application, User)> {
    let app = app();
    app.travel_to("2026-11-03T09:00:00Z".parse::<Timestamp>().unwrap());
    let taylor = app
        .scope(async || {
            laravel::db::default_connection()?
                .schema()
                .create("users", |table| {
                    table.id();
                    table.string("name");
                    table.string("email").unique();
                    table.timestamp("email_verified_at").nullable();
                    table.string("password");
                    table.remember_token();
                    table.timestamps();
                })
                .await?;

            create!(User {
                name: "Taylor",
                email: "taylor@laravel.com",
                password: "secret-password",
            })
            .await
        })
        .await?;

    Ok((app, taylor))
}

async fn log_in(app: &Application, password: &str, remember: bool) -> TestResponse {
    app.post("/login")
        .form(json!({ "email": "taylor@laravel.com", "password": password, "remember": remember }))
        .await
}

async fn stored_taylor(app: &Application) -> laravel::Result<User> {
    app.scope(async || User::find_or_fail(1).await).await
}

async fn updates(app: &Application) -> Vec<Vec<&'static str>> {
    app.scope(async || laravel::resolve::<Updates>().await.unwrap().0.lock().unwrap().clone())
        .await
}

#[tokio::test]
async fn users_log_in_by_email_and_the_session_finds_them_by_key() -> laravel::Result<()> {
    let (app, _) = with_taylor().await?;

    log_in(&app, "wrong-password", false).await.assert_invalid(&["email"]);
    app.post("/login")
        .form(json!({ "email": "abigail@laravel.com", "password": "secret-password" }))
        .await
        .assert_invalid(&["email"]);

    let session = log_in(&app, "secret-password", false).await;
    session.assert_redirect_to("/dashboard");
    app.get("/dashboard")
        .with_cookies_from(&session)
        .await
        .assert_ok()
        .assert_see("Hello, Taylor");
    app.get("/dashboard").await.assert_redirect_to("http://localhost/login");

    app.scope(async || {
        laravel::db::table("users").delete().await?;
        Ok::<_, laravel::Error>(())
    })
    .await?;
    app.get("/dashboard")
        .with_cookies_from(&session)
        .await
        .assert_redirect_to("http://localhost/login");

    Ok(())
}

#[tokio::test]
async fn remember_tokens_are_stored_without_touching_updated_at_or_dispatching_updated() -> laravel::Result<()> {
    let (app, _) = with_taylor().await?;
    app.travel_to("2026-11-03T10:00:00Z".parse::<Timestamp>().unwrap());

    let response = log_in(&app, "secret-password", true).await;
    let remember = response.cookie("remember_web").expect("a remember cookie");
    let taylor = stored_taylor(&app).await?;
    let token = taylor.remember_token.clone().expect("the token is stored");
    assert_eq!(token.as_str().len(), 60);
    assert_eq!(taylor.updated_at, "2026-11-03T09:00:00Z".parse::<Timestamp>().unwrap());
    assert_eq!(updates(&app).await, Vec::<Vec<&str>>::new());

    app.get("/dashboard")
        .cookie("remember_web", &remember)
        .await
        .assert_ok()
        .assert_see("Hello, Taylor");

    app.post("/logout")
        .cookie("remember_web", &remember)
        .await
        .assert_redirect_to("/");
    assert_ne!(
        stored_taylor(&app).await?.remember_token,
        Some(token),
        "logging out replaces the token"
    );
    app.get("/dashboard")
        .cookie("remember_web", &remember)
        .await
        .assert_redirect_to("http://localhost/login");

    Ok(())
}

#[tokio::test]
async fn a_new_password_updates_the_model_and_dispatches_updated() -> laravel::Result<()> {
    let (app, _) = with_taylor().await?;
    let session = log_in(&app, "secret-password", false).await;
    app.travel_to("2026-11-03T10:00:00Z".parse::<Timestamp>().unwrap());

    let changed = app
        .post("/password")
        .with_cookies_from(&session)
        .form(json!({ "password": "new-password" }))
        .await;
    changed.assert_redirect_to("/dashboard");

    let taylor = stored_taylor(&app).await?;
    assert!(laravel::hash::check("new-password", &taylor.password).await);
    assert_eq!(taylor.updated_at, "2026-11-03T10:00:00Z".parse::<Timestamp>().unwrap());
    assert_eq!(updates(&app).await, [["password", "updated_at"]]);

    app.get("/dashboard").with_cookies_from(&changed).await.assert_ok();
    log_in(&app, "secret-password", false).await.assert_invalid(&["email"]);
    log_in(&app, "new-password", false)
        .await
        .assert_redirect_to("/dashboard");

    Ok(())
}

#[tokio::test]
async fn opening_a_verification_link_marks_the_model_verified() -> laravel::Result<()> {
    let (app, _) = with_taylor().await?;
    let session = log_in(&app, "secret-password", false).await;
    let mail = app.scope(async || mail::fake()).await;
    app.travel_to("2026-11-03T10:00:00Z".parse::<Timestamp>().unwrap());

    app.post("/verify-email")
        .with_cookies_from(&session)
        .await
        .assert_redirect();
    let emails = mail.queued::<VerificationEmail>();
    let text = emails
        .first()
        .expect("a link is sent")
        .text()
        .expect("the email has text");
    let start = text
        .find("http://localhost/verify-email/")
        .expect("the email has the link");
    let link = text[start..]
        .split_whitespace()
        .next()
        .unwrap()
        .trim_start_matches("http://localhost");

    app.get(link)
        .with_cookies_from(&session)
        .await
        .assert_ok()
        .assert_see("Verified true");

    let taylor = stored_taylor(&app).await?;
    assert_eq!(taylor.email_verified_at, Some("2026-11-03T10:00:00Z".parse().unwrap()));
    assert_eq!(updates(&app).await, [["email_verified_at", "updated_at"]]);

    Ok(())
}

#[model(table = "members")]
#[derive(Authenticatable)]
pub struct Member {
    pub id: i64,
    #[auth(username)]
    #[column("user_name")]
    pub username: String,
    pub email: String,
    #[serde(skip)]
    pub password: PasswordHash,
    #[serde(skip)]
    pub remember_token: Option<RememberToken>,
}

#[derive(Deserialize, Validate)]
#[validate(anyone)]
struct MemberLogin {
    #[validate(required)]
    username: String,
    #[validate(required)]
    password: Password,
}

async fn member_login(auth: Auth<Member>, Valid(form): Valid<MemberLogin>) -> laravel::Result<String> {
    let member = auth
        .attempt(&form.username, &form.password)
        .throttle(Limit::per_minute(1))
        .await?;

    Ok(member.email)
}

async fn seed_member(app: &Application) -> laravel::Result<()> {
    app.scope(async || {
        laravel::db::default_connection()?
            .schema()
            .create("members", |table| {
                table.id();
                table.string("user_name");
                table.string("email");
                table.string("password");
                table.remember_token();
            })
            .await?;
        create!(Member {
            username: "taylor",
            email: "taylor@laravel.com",
            password: "secret-password",
        })
        .await?;
        Ok(())
    })
    .await
}

#[tokio::test]
async fn the_field_marked_username_finds_users_by_its_column() -> laravel::Result<()> {
    let app = sqlite_app()
        .with_auth(|auth, _| {
            auth.session::<model::Users<Member>>();
        })
        .with_routing(|routing, _| {
            routing.web(|route| {
                route.post("/login", member_login);
            });
        })
        .create();
    seed_member(&app).await?;

    app.post("/login")
        .form(json!({ "username": "taylor", "password": "secret-password" }))
        .await
        .assert_ok()
        .assert_see("taylor@laravel.com");

    app.freeze_time();
    app.post("/login")
        .form(json!({ "username": "taylor@laravel.com", "password": "secret-password" }))
        .await
        .assert_invalid_messages(&[("username", "These credentials do not match our records.")]);
    app.post("/login")
        .form(json!({ "username": "taylor@laravel.com", "password": "secret-password" }))
        .await
        .assert_invalid_messages(&[("username", "Too many login attempts. Please try again in 60 seconds.")]);

    Ok(())
}

#[tokio::test]
async fn password_resets_find_username_models_by_email() -> laravel::Result<()> {
    #[derive(Deserialize, Validate)]
    #[validate(anyone)]
    struct Forgot {
        #[validate(required)]
        email: String,
    }

    #[derive(Deserialize, Validate)]
    #[validate(anyone)]
    struct Reset {
        #[validate(required)]
        email: String,
        #[validate(required)]
        token: String,
        #[validate(required)]
        password: Password,
    }

    let token_slot = std::sync::Arc::new(Mutex::new(String::new()));
    let captured = std::sync::Arc::clone(&token_slot);
    let app = sqlite_app()
        .with_auth(|auth, _| {
            auth.session::<model::Users<Member>>();
        })
        .with_routing(move |routing, _| {
            let captured = std::sync::Arc::clone(&captured);
            routing.web(move |route| {
                route.post("/login", member_login);
                route.post(
                    "/forgot",
                    move |passwords: Passwords<Member>, Valid(form): Valid<Forgot>| {
                        let captured = std::sync::Arc::clone(&captured);
                        async move {
                            passwords
                                .send_reset_link_with(&form.email, async |_, token| {
                                    *captured.lock().unwrap() = token;
                                    Ok(())
                                })
                                .await?;
                            Ok::<_, laravel::Error>("sent")
                        }
                    },
                );
                route.post(
                    "/reset",
                    |passwords: Passwords<Member>, Valid(form): Valid<Reset>| async move {
                        let member = passwords.reset(&form.email, &form.token, &form.password).await?;
                        Ok::<_, laravel::Error>(member.username)
                    },
                );
            });
        })
        .create();
    seed_member(&app).await?;

    app.post("/forgot")
        .form(json!({ "email": "taylor@laravel.com" }))
        .await
        .assert_ok();
    let token = token_slot.lock().unwrap().clone();
    assert!(!token.is_empty());

    app.post("/reset")
        .form(json!({
            "email": "taylor@laravel.com",
            "token": token,
            "password": "new-secret-password",
        }))
        .await
        .assert_ok()
        .assert_see("taylor");

    app.post("/login")
        .form(json!({ "username": "taylor", "password": "new-secret-password" }))
        .await
        .assert_ok()
        .assert_see("taylor@laravel.com");

    Ok(())
}

#[tokio::test]
async fn custom_username_provider_without_find_by_email_fails_loudly() -> laravel::Result<()> {
    let app = sqlite_app()
        .with_services(|app| {
            app.instance(Members);
        })
        .with_auth(|auth, _| {
            auth.session::<Members>();
        })
        .with_routing(|routing, _| {
            routing.web(|route| {
                route.post("/forgot", |passwords: Passwords<Member>| async move {
                    passwords
                        .send_reset_link_with("taylor@laravel.com", async |_, _| Ok(()))
                        .await?;
                    Ok::<_, laravel::Error>("sent")
                });
            });
        })
        .create();
    seed_member(&app).await?;

    app.post("/forgot").await.assert_server_error();

    Ok(())
}

/// Stores remember tokens with `update!`, as the authentication guide's own provider does.
struct Members;

impl UserProvider for Members {
    type User = Member;

    async fn find(&self, id: &i64) -> laravel::Result<Option<Member>> {
        Member::find(*id).await
    }

    async fn find_for_login(&self, username: &str) -> laravel::Result<Option<Member>> {
        Member::first_where(Member::username.eq(username)).await
    }

    async fn update_password(&self, member: &Member, password: &PasswordHash) -> laravel::Result<()> {
        let mut member = member.clone();

        update!(member { password }).await
    }

    async fn update_remember_token(&self, member: &Member, token: &str) -> laravel::Result<()> {
        let mut member = member.clone();

        update!(member { remember_token: token }).quietly().await
    }
}

async fn remember_member(auth: Auth<Member>, Valid(form): Valid<MemberLogin>) -> laravel::Result<Redirect> {
    auth.attempt(&form.username, &form.password).remember(true).await?;

    Ok(Redirect::to("/me"))
}

async fn me(member: Authenticated<Member>) -> String {
    member.username.clone()
}

#[tokio::test]
async fn remember_tokens_stored_with_update_log_users_back_in() -> laravel::Result<()> {
    let app = sqlite_app()
        .with_services(|app| {
            app.instance(Members);
        })
        .with_auth(|auth, _| {
            auth.session::<Members>();
        })
        .with_routing(|routing, _| {
            routing.web(|route| {
                route.post("/login", remember_member);
                route.middleware(Authenticate).group(|route| {
                    route.get("/me", me);
                });
            });
        })
        .create();
    seed_member(&app).await?;

    let response = app
        .post("/login")
        .form(json!({ "username": "taylor", "password": "secret-password" }))
        .await;
    response.assert_redirect_to("/me");
    let remember = response.cookie("remember_web").expect("a remember cookie");

    let member = app.scope(async || Member::find_or_fail(1).await).await?;
    let token = member
        .remember_token
        .as_ref()
        .map(RememberToken::as_str)
        .expect("the token is stored");
    assert_eq!(token.len(), 60);
    assert!(!format!("{member:?}").contains(token));

    app.get("/me")
        .cookie("remember_web", &remember)
        .await
        .assert_ok()
        .assert_see("taylor");
    app.get("/me").await.assert_unauthorized();

    Ok(())
}

#[model(table = "accounts")]
#[derive(Authenticatable)]
pub struct Account {
    #[column("account_id")]
    pub id: i64,
    pub email: String,
    #[serde(skip)]
    pub password: PasswordHash,
    #[serde(skip)]
    pub remember_token: Option<RememberToken>,
}

#[derive(Deserialize, Validate)]
#[validate(anyone)]
struct AccountEmail {
    #[validate(required, unique("accounts", "email", ignore = user))]
    email: String,
}

async fn account_login(auth: Auth<Account>, Valid(form): Valid<Login>) -> laravel::Result<&'static str> {
    auth.attempt(&form.email, &form.password).await?;

    Ok("Logged in")
}

#[tokio::test]
async fn unique_skips_the_users_row_by_the_models_key_column() -> laravel::Result<()> {
    let app = sqlite_app()
        .with_auth(|auth, _| {
            auth.session::<model::Users<Account>>();
        })
        .with_routing(|routing, _| {
            routing.web(|route| {
                route.post("/login", account_login);
                route.put("/email", |Valid(form): Valid<AccountEmail>| async move { form.email });
            });
        })
        .create();
    let taylor = app
        .scope(async || {
            laravel::db::default_connection()?
                .schema()
                .create("accounts", |table| {
                    table.big_increments("account_id");
                    table.string("email").unique();
                    table.string("password");
                    table.remember_token();
                })
                .await?;
            create!(Account {
                email: "jess@laravel.com",
                password: "secret-password",
            })
            .await?;

            create!(Account {
                email: "taylor@laravel.com",
                password: "secret-password",
            })
            .await
        })
        .await?;

    let session = app
        .post("/login")
        .form(json!({ "email": "taylor@laravel.com", "password": "secret-password" }))
        .await;
    session.assert_ok();
    app.put("/email")
        .with_cookies_from(&session)
        .json(json!({ "email": "taylor@laravel.com" }))
        .await
        .assert_ok()
        .assert_see("taylor@laravel.com");
    app.put("/email")
        .with_cookies_from(&session)
        .json(json!({ "email": "jess@laravel.com" }))
        .await
        .assert_invalid_messages(&[("email", "The email has already been taken.")]);

    app.put("/email")
        .acting_as(&taylor)
        .json(json!({ "email": "taylor@laravel.com" }))
        .await
        .assert_ok();

    Ok(())
}
