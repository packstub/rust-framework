//! Two-factor authentication through `model::Users`, with the credentials in an encrypted column.
//! A test binary of its own, because the challenge page it marks is discovered per crate.

use std::sync::LazyLock;

use laravel::auth::{
    self, Auth, Authenticatable, Authenticate, Authenticated, RememberToken, TwoFactor, TwoFactorCredentials, events,
};
use laravel::config::database::ConnectionConfig;
use laravel::crypt::Encrypted;
use laravel::event;
use laravel::hash::{Password, PasswordHash};
use laravel::http::Json;
use laravel::model::{self, create, model, update};
use laravel::testing::TestResponse;
use laravel::testing::prelude::*;
use laravel::time::Timestamp;
use laravel::validation::Valid;
use serde_json::{Value, json};

#[model]
#[derive(Authenticatable)]
pub struct User {
    pub id: i64,
    pub name: String,
    pub email: String,
    #[serde(skip)]
    pub password: PasswordHash,
    #[serde(skip)]
    pub remember_token: Option<RememberToken>,
    #[serde(skip)]
    pub two_factor: Option<Encrypted<TwoFactorCredentials>>,
}

#[laravel::input]
#[validate(anyone)]
struct Login {
    #[validate(required)]
    email: String,
    #[validate(required)]
    password: Password,
    #[serde(default)]
    remember: bool,
}

#[laravel::input]
#[validate(anyone)]
struct Code {
    #[validate(required)]
    code: Password,
}

#[laravel::input]
#[validate(anyone)]
struct ApiLogin {
    #[validate(required)]
    email: String,
    #[validate(required)]
    password: Password,
    code: Option<Password>,
}

async fn issue_token(
    auth: Auth<User>,
    two_factor: TwoFactor<User>,
    Valid(form): Valid<ApiLogin>,
) -> laravel::Result<Json<Value>> {
    let Some(user) = auth.validate(&form.email, &form.password).await? else {
        laravel::validation::invalid!(email => "These credentials do not match our records.");
    };

    if user.has_two_factor() {
        let Some(code) = &form.code else {
            return Ok(Json(json!({ "two_factor": true })));
        };

        two_factor.verify(&user, code).await?;
    }

    Ok(Json(json!({ "user_id": user.id })))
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

async fn login_without_password(auth: Auth<User>) -> laravel::Result<Redirect> {
    let taylor = User::find_or_fail(1).await?;
    auth.login(&taylor).await?;

    Ok(Redirect::to("/dashboard"))
}

#[auth::page(two_factor_challenge)]
async fn show_challenge(two_factor: TwoFactor<User>) -> laravel::Result<Response> {
    Ok(match two_factor.challenged_user().await? {
        Some(user) => format!("Enter a code, {}", user.name).into_response(),
        None => Redirect::to("/login").into_response(),
    })
}

async fn challenge(two_factor: TwoFactor<User>, Valid(form): Valid<Code>) -> laravel::Result<Redirect> {
    two_factor.challenge(&form.code).await?;

    Ok(Redirect::to("/dashboard"))
}

async fn dashboard(user: Authenticated<User>) -> String {
    format!("Hello, {}", user.name)
}

async fn show_settings(user: Authenticated<User>, two_factor: TwoFactor<User>) -> laravel::Result<Json<Value>> {
    let pending = two_factor.pending()?;

    Ok(Json(json!({
        "enabled": user.has_two_factor(),
        "secret": pending.as_ref().map(|pending| pending.secret().to_owned()),
        "otpauth_url": pending.as_ref().map(|pending| pending.otpauth_url()),
        "recovery_codes": user.two_factor.as_ref().map(|two_factor| two_factor.recovery_codes().to_vec()),
    })))
}

async fn enable(two_factor: TwoFactor<User>) -> laravel::Result<Redirect> {
    two_factor.enable().await?;

    Ok(Redirect::back())
}

async fn confirm(two_factor: TwoFactor<User>, Valid(form): Valid<Code>) -> laravel::Result<Redirect> {
    two_factor.confirm(&form.code).await?;

    Ok(Redirect::back())
}

async fn regenerate_recovery_codes(two_factor: TwoFactor<User>) -> laravel::Result<Redirect> {
    two_factor.regenerate_recovery_codes().await?;

    Ok(Redirect::back())
}

async fn disable(two_factor: TwoFactor<User>) -> laravel::Result<Redirect> {
    two_factor.disable().await?;

    Ok(Redirect::back())
}

fn configure() -> laravel::foundation::ApplicationBuilder {
    Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_config(|config, _| {
            let mut connection = ConnectionConfig::new("sqlite::memory:");
            connection.max_connections = 1;
            config.database.default = "app".into();
            config.database.add_connection("app", connection);
            config.app.name = "Acme".into();
        })
        .with_auth(|auth, _| {
            auth.session::<model::Users<User>>().discover(env!("CARGO_CRATE_NAME"));
        })
}

fn app() -> Application {
    configure()
        .with_routing(|routing, _| {
            routing.web(|route| {
                route.get("/login", show_login);
                route.post("/login", login);
                route.post("/logout", |auth: Auth<User>| async move { auth.logout().await });
                route.post("/validate", |auth: Auth<User>, form: Valid<Login>| async move {
                    let user = auth.validate(&form.email, &form.password).await?;
                    Ok::<_, laravel::Error>(Json(user.map(|user| user.id)))
                });
                route.post("/login-without-password", login_without_password);
                route.post("/social/callback", |auth: Auth<User>| async move {
                    let user = User::find_or_fail(1).await?;
                    auth.login(&user).with_two_factor().remember(true).await?;

                    Ok::<_, laravel::Error>(Redirect::to("/dashboard"))
                });
                route.get("/two-factor-challenge", show_challenge);
                route.post("/two-factor-challenge", challenge);
                route.middleware(Authenticate).group(|route| {
                    route.get("/dashboard", dashboard);
                    route.get("/settings/two-factor", show_settings);
                    route.post("/settings/two-factor", enable);
                    route.post("/settings/two-factor/confirm", confirm);
                    route.post("/settings/two-factor/recovery-codes", regenerate_recovery_codes);
                    route.delete("/settings/two-factor", disable);
                });
            });
            routing.api(|route| {
                route.post("/tokens", issue_token);
            });
        })
        .create()
}

static TAYLOR: LazyLock<Account> = LazyLock::new(Account::new);

struct Account {
    name: String,
    email: String,
    password: String,
}

impl Account {
    fn new() -> Self {
        let name = laravel::str::random(12);
        Self {
            email: format!("{name}@example.com"),
            name,
            password: laravel::str::password(24),
        }
    }

    async fn create(&self, two_factor: Option<&TwoFactorCredentials>) -> laravel::Result<User> {
        create!(User {
            name: &self.name,
            email: &self.email,
            password: &self.password,
            two_factor: two_factor.cloned()
        })
        .await
    }

    fn credentials(&self) -> Value {
        json!({ "email": self.email, "password": self.password })
    }

    fn with_code(&self, code: &str) -> Value {
        let mut credentials = self.credentials();
        credentials["code"] = json!(code);
        credentials
    }
}

async fn with_taylor(two_factor: Option<&TwoFactorCredentials>) -> laravel::Result<Application> {
    let app = app();
    app.travel_to("2026-11-15T09:00:00Z".parse::<Timestamp>().unwrap());
    app.scope(async || {
        laravel::db::default_connection()?
            .schema()
            .create("users", |table| {
                table.id();
                table.string("name");
                table.string("email").unique();
                table.string("password");
                table.remember_token();
                table.text("two_factor").nullable();
            })
            .await?;

        TAYLOR.create(two_factor).await
    })
    .await?;

    Ok(app)
}

/// Credentials made at the application's frozen time.
async fn credentials(app: &Application) -> TwoFactorCredentials {
    app.scope(async || TwoFactorCredentials::generate()).await.unwrap()
}

/// The code Taylor's authenticator app shows at the application's time.
async fn code(app: &Application, two_factor: &TwoFactorCredentials) -> String {
    app.scope(async || two_factor.current_code()).await
}

/// The code an authenticator app shows now for a Base32 secret, as RFC 6238 computes it.
fn authenticator_app(secret: &str) -> String {
    use hmac::{Hmac, KeyInit, Mac};

    const ALPHABET: &str = "ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
    let mut key = Vec::new();
    let (mut buffer, mut bits) = (0u32, 0);
    for character in secret.chars() {
        let value = u32::try_from(ALPHABET.find(character).expect("a Base32 character")).unwrap();
        buffer = ((buffer << 5) | value) & 0xffff;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            key.push(u8::try_from((buffer >> bits) & 0xff).unwrap());
        }
    }

    let step = laravel::now().timestamp().as_second() / 30;
    let mut mac = Hmac::<sha1::Sha1>::new_from_slice(&key).unwrap();
    mac.update(&step.to_be_bytes());
    let hash = mac.finalize().into_bytes();
    let offset = usize::from(hash[19] & 0x0f);
    let number = u32::from_be_bytes(hash[offset..offset + 4].try_into().unwrap()) & 0x7fff_ffff;

    format!("{:06}", number % 1_000_000)
}

async fn log_in(app: &Application, remember: bool) -> TestResponse {
    let mut form = TAYLOR.credentials();
    form["remember"] = json!(remember);
    app.post("/login").form(form).await
}

async fn enter(app: &Application, session: &TestResponse, code: &str) -> TestResponse {
    app.post("/two-factor-challenge")
        .with_cookies_from(session)
        .header("referer", "http://localhost/two-factor-challenge")
        .form(json!({ "code": code }))
        .await
}

async fn stored_taylor(app: &Application) -> User {
    app.scope(async || User::find_or_fail(1).await).await.unwrap()
}

#[tokio::test]
async fn users_with_two_factor_enter_a_code_after_their_password() -> laravel::Result<()> {
    let app = app();
    let two_factor = credentials(&app).await;
    let app = with_taylor(Some(&two_factor)).await?;

    app.scope(async || {
        let events = event::fake()
            .only::<events::LoggedIn<User>>()
            .only::<events::TwoFactorChallenged<User>>();

        let challenged = log_in(&app, false).await;
        challenged
            .assert_redirect_to("http://localhost/two-factor-challenge")
            .assert_guest()
            .assert_nothing_reported();
        events.assert_dispatched_times::<events::TwoFactorChallenged<User>>(1);
        events.assert_not_dispatched::<events::LoggedIn<User>>();

        // Between the two steps, the user is a guest...
        app.get("/dashboard")
            .with_cookies_from(&challenged)
            .await
            .assert_redirect_to("http://localhost/login");
        app.get("/two-factor-challenge")
            .with_cookies_from(&challenged)
            .await
            .assert_ok()
            .assert_see(&format!("Enter a code, {}", TAYLOR.name));
        app.get("/two-factor-challenge").await.assert_redirect_to("/login");

        let logged_in = enter(&app, &challenged, &code(&app, &two_factor).await).await;
        logged_in.assert_redirect_to("/dashboard");
        app.get("/dashboard")
            .with_cookies_from(&logged_in)
            .await
            .assert_ok()
            .assert_see(&format!("Hello, {}", TAYLOR.name));
        events.assert_dispatched_where::<events::LoggedIn<User>>(|event| event.user.id == 1 && !event.remember);
        events.assert_dispatched_times::<events::LoggedIn<User>>(1);

        // The challenge ends with the login...
        app.get("/two-factor-challenge")
            .with_cookies_from(&logged_in)
            .await
            .assert_redirect_to("/login");
    })
    .await;

    Ok(())
}

#[tokio::test]
async fn login_signs_in_an_enrolled_user_and_clears_any_pending_challenge() -> laravel::Result<()> {
    let two_factor = TwoFactorCredentials::generate()?;
    let app = with_taylor(Some(&two_factor)).await?;
    let pending = log_in(&app, false).await;
    pending.assert_redirect_to("http://localhost/two-factor-challenge");

    let logged_in = app.post("/login-without-password").with_cookies_from(&pending).await;
    logged_in.assert_redirect_to("/dashboard");
    app.get("/dashboard")
        .with_cookies_from(&logged_in)
        .await
        .assert_ok()
        .assert_see(&format!("Hello, {}", TAYLOR.name));
    app.get("/two-factor-challenge")
        .with_cookies_from(&logged_in)
        .await
        .assert_redirect_to("/login");

    Ok(())
}

#[tokio::test]
async fn custom_logins_can_require_a_second_factor_before_remembering_the_user() -> laravel::Result<()> {
    let two_factor = TwoFactorCredentials::generate()?;
    let app = with_taylor(Some(&two_factor)).await?;

    let challenged = app.post("/social/callback").await;
    challenged.assert_redirect_to("/two-factor-challenge").assert_guest();
    assert!(challenged.cookie("remember_web").is_none());

    let logged_in = enter(&app, &challenged, &code(&app, &two_factor).await).await;
    logged_in.assert_redirect_to("/dashboard");
    assert!(logged_in.cookie("remember_web").is_some());

    Ok(())
}

#[tokio::test]
async fn json_clients_are_told_to_send_a_code() -> laravel::Result<()> {
    let app = app();
    let two_factor = credentials(&app).await;
    let app = with_taylor(Some(&two_factor)).await?;

    let challenged = app.post("/login").json(TAYLOR.credentials()).await;
    challenged.assert_ok().assert_json(json!({ "two_factor": true }));

    // The response's session holds the challenge, so the client sends the code next...
    let logged_in = app
        .post("/two-factor-challenge")
        .with_cookies_from(&challenged)
        .json(json!({ "code": code(&app, &two_factor).await }))
        .await;
    app.get("/dashboard")
        .with_cookies_from(&logged_in)
        .await
        .assert_ok()
        .assert_see(&format!("Hello, {}", TAYLOR.name));

    Ok(())
}

#[tokio::test]
async fn validate_returns_the_enrolled_user_without_starting_a_challenge() -> laravel::Result<()> {
    let credentials = TwoFactorCredentials::generate()?;
    let app = with_taylor(Some(&credentials)).await?;

    let response = app.post("/validate").json(TAYLOR.credentials()).await;
    response.assert_ok().assert_exact_json(json!(1)).assert_guest();
    app.get("/two-factor-challenge")
        .with_cookies_from(&response)
        .await
        .assert_redirect_to("/login");

    Ok(())
}

#[tokio::test]
async fn users_without_two_factor_sign_in_immediately_through_either_flow() -> laravel::Result<()> {
    let app = with_taylor(None).await?;

    log_in(&app, false).await.assert_redirect_to("/dashboard");
    app.post("/social/callback").await.assert_redirect_to("/dashboard");

    Ok(())
}

#[tokio::test]
async fn the_challenge_keeps_remember_me_as_the_login_form_chose_it() -> laravel::Result<()> {
    let app = app();
    let two_factor = credentials(&app).await;
    let app = with_taylor(Some(&two_factor)).await?;

    let challenged = log_in(&app, true).await;
    assert!(
        challenged.cookie("remember_web").is_none(),
        "no remember cookie before the code"
    );

    let logged_in = enter(&app, &challenged, &code(&app, &two_factor).await).await;
    let remember = logged_in.cookie("remember_web").expect("a remember cookie");
    app.get("/dashboard")
        .cookie("remember_web", &remember)
        .await
        .assert_ok();

    Ok(())
}

#[tokio::test]
async fn each_code_works_once() -> laravel::Result<()> {
    let app = app();
    let two_factor = credentials(&app).await;
    let app = with_taylor(Some(&two_factor)).await?;
    let used = code(&app, &two_factor).await;

    enter(&app, &log_in(&app, false).await, &used)
        .await
        .assert_redirect_to("/dashboard");

    let second = log_in(&app, false).await;
    enter(&app, &second, &used)
        .await
        .assert_redirect_to("http://localhost/two-factor-challenge")
        .assert_invalid_messages(&[("code", "The provided two-factor authentication code was invalid.")]);

    app.travel(30.seconds());
    enter(&app, &second, &code(&app, &two_factor).await)
        .await
        .assert_redirect_to("/dashboard");

    Ok(())
}

#[tokio::test]
async fn recovery_codes_log_in_once_and_are_removed() -> laravel::Result<()> {
    let app = app();
    let two_factor = credentials(&app).await;
    let app = with_taylor(Some(&two_factor)).await?;
    let recovery = two_factor.recovery_codes()[3].clone();

    app.scope(async || {
        let events = event::fake().only::<events::RecoveryCodeUsed<User>>();

        // Case and surrounding whitespace don't matter...
        enter(
            &app,
            &log_in(&app, false).await,
            &format!("  {}  ", recovery.to_uppercase()),
        )
        .await
        .assert_redirect_to("/dashboard");

        events.assert_dispatched_where::<events::RecoveryCodeUsed<User>>(|event| event.remaining == 7);
    })
    .await;

    let stored = stored_taylor(&app).await;
    let remaining = stored.two_factor.as_ref().expect("still on").recovery_codes();
    assert_eq!(remaining.len(), 7);
    assert!(!remaining.contains(&recovery));
    assert_eq!(remaining[3], two_factor.recovery_codes()[4]);

    enter(&app, &log_in(&app, false).await, &recovery)
        .await
        .assert_invalid(&["code"]);

    Ok(())
}

#[tokio::test]
async fn two_sessions_cannot_redeem_the_same_recovery_code() -> laravel::Result<()> {
    let credentials = TwoFactorCredentials::generate()?;
    let app = with_taylor(Some(&credentials)).await?;
    let first = log_in(&app, false).await;
    let second = log_in(&app, false).await;
    let code = &credentials.recovery_codes()[0];
    let events = app
        .scope(async || event::fake().only::<events::TwoFactorFailed<User>>())
        .await;

    let (a, b) = tokio::join!(enter(&app, &first, code), enter(&app, &second, code));
    let (accepted, rejected) = if a.header("location") == Some("/dashboard") {
        (a, b)
    } else {
        (b, a)
    };

    accepted.assert_authenticated().assert_redirect_to("/dashboard");
    rejected.assert_guest().assert_invalid(&["code"]);
    events.assert_dispatched_times::<events::TwoFactorFailed<User>>(1);

    Ok(())
}

#[tokio::test]
async fn five_wrong_codes_a_minute_lock_the_challenge() -> laravel::Result<()> {
    let app = app();
    let two_factor = credentials(&app).await;
    let app = with_taylor(Some(&two_factor)).await?;
    let challenged = log_in(&app, false).await;

    let events = app.scope(async || event::fake()).await;
    for wrong in ["00000", "00000-00000", "11111", "22222", "33333"] {
        enter(&app, &challenged, wrong)
            .await
            .assert_invalid_messages(&[("code", "The provided two-factor authentication code was invalid.")]);
    }
    events.assert_not_dispatched::<events::TwoFactorThrottled<User>>();

    // Over the limit, even the right code is refused, and a new login doesn't reset it...
    let again = log_in(&app, false).await;
    enter(&app, &again, &code(&app, &two_factor).await)
        .await
        .assert_redirect_to("http://localhost/two-factor-challenge")
        .assert_session_missing("_old_input.code")
        .assert_invalid_messages(&[("code", "Too many attempts. Please try again in 12 seconds.")]);
    app.post("/two-factor-challenge")
        .with_cookies_from(&again)
        .json(json!({ "code": "000000" }))
        .await
        .assert_status(429);

    events
        .assert_dispatched_times::<events::TwoFactorFailed<User>>(5)
        .assert_dispatched_times::<events::TwoFactorThrottled<User>>(2);
    let throttled = &events.dispatched::<events::TwoFactorThrottled<User>>()[0];
    assert_eq!(throttled.user.id, 1);
    assert_eq!(throttled.retry_after, 12.seconds());

    app.travel(12.seconds());
    enter(&app, &again, &code(&app, &two_factor).await)
        .await
        .assert_redirect_to("/dashboard");

    Ok(())
}

#[tokio::test]
async fn challenges_end_after_ten_minutes_or_a_password_change() -> laravel::Result<()> {
    let app = app();
    let two_factor = credentials(&app).await;
    let app = with_taylor(Some(&two_factor)).await?;

    let expired = log_in(&app, false).await;
    app.travel(10.minutes());
    enter(&app, &expired, &code(&app, &two_factor).await)
        .await
        .assert_redirect_to("http://localhost/login")
        .assert_session_has("status", "Your login has expired. Please log in again.");

    let reset = log_in(&app, false).await;
    app.scope(async || {
        let mut taylor = User::find_or_fail(1).await?;
        update!(taylor {
            password: laravel::str::password(24)
        })
        .await
    })
    .await?;
    app.get("/two-factor-challenge")
        .with_cookies_from(&reset)
        .await
        .assert_redirect_to("/login");

    Ok(())
}

#[tokio::test]
async fn setup_reports_throttled_codes_without_reporting_a_failed_login() -> laravel::Result<()> {
    let app = with_taylor(None).await?;
    let login = log_in(&app, false).await;
    let setup = app.post("/settings/two-factor").with_cookies_from(&login).await;
    let events = app.scope(async || event::fake()).await;

    for status in [422, 422, 422, 422, 422, 429] {
        app.post("/settings/two-factor/confirm")
            .with_cookies_from(&setup)
            .json(json!({ "code": "00000" }))
            .await
            .assert_status(status)
            .assert_invalid(&["code"]);
    }

    events
        .assert_dispatched_times::<events::TwoFactorThrottled<User>>(1)
        .assert_not_dispatched::<events::TwoFactorFailed<User>>();

    Ok(())
}

#[tokio::test]
#[should_panic(expected = "no pending two-factor setup")]
async fn a_setup_code_needs_a_response_with_pending_setup() {
    let app = with_taylor(None).await.unwrap();
    let login = log_in(&app, false).await;
    let _ = login.two_factor_code();
}

#[tokio::test]
async fn users_turn_on_two_factor_with_a_code_from_the_secret_they_scanned() -> laravel::Result<()> {
    let app = with_taylor(None).await?;
    let laptop = log_in(&app, false).await;
    let phone = log_in(&app, true).await;
    let tablet = log_in(&app, false).await;
    let phone_remember = phone.cookie("remember_web").expect("a remember cookie");

    let enabled = app.post("/settings/two-factor").with_cookies_from(&laptop).await;
    enabled.assert_redirect();
    let settings = app.get("/settings/two-factor").with_cookies_from(&enabled).await;
    let secret = settings.json()["secret"].as_str().expect("a pending secret").to_owned();
    assert_eq!(secret.len(), 32);
    assert_eq!(
        settings.json()["otpauth_url"],
        format!(
            "otpauth://totp/Acme:{}%40example.com?secret={secret}&issuer=Acme",
            TAYLOR.name
        )
    );
    assert_eq!(settings.json()["enabled"], false);

    // Enabling again keeps the secret the user may have scanned already...
    let again = app.post("/settings/two-factor").with_cookies_from(&enabled).await;
    let settings = app.get("/settings/two-factor").with_cookies_from(&again).await;
    assert_eq!(settings.json()["secret"], secret.as_str());

    // Nothing is stored until the user confirms, so they log in with their password alone...
    assert!(stored_taylor(&app).await.two_factor.is_none());
    app.post("/settings/two-factor/confirm")
        .with_cookies_from(&again)
        .header("referer", "http://localhost/settings/two-factor")
        .form(json!({ "code": "00000" }))
        .await
        .assert_invalid(&["code"]);

    app.travel(60.seconds());
    let setup_code = enabled.two_factor_code();
    assert_eq!(setup_code, app.scope(async || authenticator_app(&secret)).await);

    let confirmed = app
        .scope(async || {
            let events = event::fake()
                .only::<events::TwoFactorEnabled<User>>()
                .only::<events::RecoveryCodesGenerated<User>>();
            let confirmed = app
                .post("/settings/two-factor/confirm")
                .with_cookies_from(&again)
                .form([("code", setup_code.as_str())])
                .await;
            events.assert_dispatched_times::<events::TwoFactorEnabled<User>>(1);
            events.assert_dispatched_times::<events::RecoveryCodesGenerated<User>>(1);
            confirmed
        })
        .await;
    confirmed.assert_redirect().assert_session_missing("errors");

    let stored = stored_taylor(&app).await;
    let stored = stored.two_factor.as_ref().expect("two-factor authentication is on");
    assert_eq!(stored.recovery_codes().len(), 8);
    assert_eq!(code(&app, stored).await, setup_code);
    let settings = app.get("/settings/two-factor").with_cookies_from(&confirmed).await;
    assert_eq!(settings.json()["enabled"], true);
    assert_eq!(settings.json()["secret"], Value::Null);

    // Turning it on logs out the other devices, and keeps this one...
    app.get("/dashboard")
        .with_cookies_from(&phone)
        .await
        .assert_redirect_to("http://localhost/login");
    app.get("/dashboard")
        .cookie("remember_web", &phone_remember)
        .await
        .assert_redirect_to("http://localhost/login");
    let challenge = log_in(&app, false).await;
    challenge.assert_redirect_to("http://localhost/two-factor-challenge");
    enter(&app, &challenge, &setup_code)
        .await
        .assert_guest()
        .assert_invalid(&["code"]);

    let before_disable = stored_taylor(&app).await;
    let disabled = app.delete("/settings/two-factor").with_cookies_from(&confirmed).await;
    disabled.assert_redirect();

    // A logout that loaded its user before removal must not undo the change of sessions...
    app.post("/logout").acting_as(&before_disable).await.assert_ok();
    app.get("/dashboard").with_cookies_from(&disabled).await.assert_ok();
    app.get("/dashboard")
        .with_cookies_from(&tablet)
        .await
        .assert_redirect_to("http://localhost/login");
    app.get("/dashboard")
        .cookie("remember_web", &phone_remember)
        .await
        .assert_redirect_to("http://localhost/login");

    Ok(())
}

#[tokio::test]
async fn logging_in_as_someone_else_forgets_a_pending_setup() -> laravel::Result<()> {
    let app = with_taylor(None).await?;
    let other = Account::new();
    app.scope(async || other.create(None).await).await?;

    let taylor = log_in(&app, false).await;
    let enabled = app.post("/settings/two-factor").with_cookies_from(&taylor).await;
    let jess = app
        .post("/login")
        .with_cookies_from(&enabled)
        .form(other.credentials())
        .await;
    jess.assert_redirect_to("/dashboard");

    let settings = app.get("/settings/two-factor").with_cookies_from(&jess).await;
    assert_eq!(settings.json()["secret"], Value::Null);

    Ok(())
}

#[tokio::test]
async fn users_turn_off_two_factor_and_make_new_recovery_codes() -> laravel::Result<()> {
    let app = app();
    let two_factor = credentials(&app).await;
    let app = with_taylor(Some(&two_factor)).await?;
    let laptop = enter(&app, &log_in(&app, false).await, &code(&app, &two_factor).await).await;
    app.travel(30.seconds());
    let phone = enter(&app, &log_in(&app, true).await, &code(&app, &two_factor).await).await;
    let phone_remember = phone.cookie("remember_web").expect("a remember cookie");
    app.get("/dashboard").with_cookies_from(&phone).await.assert_ok();

    // Setting up again first needs turning it off...
    let enabled = app.post("/settings/two-factor").with_cookies_from(&laptop).await;
    let settings = app.get("/settings/two-factor").with_cookies_from(&enabled).await;
    assert_eq!(settings.json()["secret"], Value::Null);

    let regenerated = app
        .post("/settings/two-factor/recovery-codes")
        .with_cookies_from(&laptop)
        .await;
    regenerated.assert_redirect();
    let codes = stored_taylor(&app)
        .await
        .two_factor
        .expect("still on")
        .recovery_codes()
        .to_vec();
    assert_eq!(codes.len(), 8);
    assert!(codes.iter().all(|code| !two_factor.recovery_codes().contains(code)));
    // New recovery codes don't log anyone out...
    app.get("/dashboard").with_cookies_from(&phone).await.assert_ok();

    let disabled = app
        .scope(async || {
            let events = event::fake().only::<events::TwoFactorDisabled<User>>();
            let disabled = app.delete("/settings/two-factor").with_cookies_from(&regenerated).await;
            events.assert_dispatched_times::<events::TwoFactorDisabled<User>>(1);
            disabled
        })
        .await;
    disabled.assert_redirect();
    assert!(stored_taylor(&app).await.two_factor.is_none());

    app.get("/dashboard").with_cookies_from(&disabled).await.assert_ok();
    app.get("/dashboard")
        .with_cookies_from(&phone)
        .await
        .assert_redirect_to("http://localhost/login");
    app.get("/dashboard")
        .cookie("remember_web", &phone_remember)
        .await
        .assert_redirect_to("http://localhost/login");
    log_in(&app, false).await.assert_redirect_to("/dashboard");

    Ok(())
}

#[tokio::test]
async fn stateless_api_routes_can_verify_two_factor_codes() -> laravel::Result<()> {
    let app = app();
    let two_factor = credentials(&app).await;
    let app = with_taylor(Some(&two_factor)).await?;

    let first = app.post("/api/tokens").json(TAYLOR.credentials()).await;
    first.assert_ok();
    assert_eq!(first.json(), json!({ "two_factor": true }));

    let wrong = app
        .scope(async || {
            let events = event::fake().only::<events::TwoFactorFailed<User>>();
            let response = app.post("/api/tokens").json(TAYLOR.with_code("00000")).await;
            events.assert_dispatched_times::<events::TwoFactorFailed<User>>(1);
            response
        })
        .await;
    wrong.assert_status(422).assert_invalid(&["code"]);

    let totp = code(&app, &two_factor).await;
    let issued = app.post("/api/tokens").json(TAYLOR.with_code(&totp)).await;
    issued.assert_ok();
    assert_eq!(issued.json(), json!({ "user_id": 1 }));

    app.post("/api/tokens")
        .json(TAYLOR.with_code(&totp))
        .await
        .assert_status(422)
        .assert_invalid(&["code"]);

    let recovery = two_factor.recovery_codes()[0].clone();
    let recovered = app
        .scope(async || {
            let events = event::fake().only::<events::RecoveryCodeUsed<User>>();
            let response = app.post("/api/tokens").json(TAYLOR.with_code(&recovery)).await;
            events.assert_dispatched_times::<events::RecoveryCodeUsed<User>>(1);
            response
        })
        .await;
    recovered.assert_ok();
    assert_eq!(recovered.json(), json!({ "user_id": 1 }));
    assert_eq!(stored_taylor(&app).await.two_factor.unwrap().recovery_codes().len(), 7);

    for _ in 0..5 {
        app.post("/api/tokens")
            .json(TAYLOR.with_code(&recovery))
            .await
            .assert_status(422)
            .assert_invalid(&["code"]);
    }

    let events = app.scope(async || event::fake()).await;
    app.post("/api/tokens")
        .json(TAYLOR.with_code(&recovery))
        .await
        .assert_status(429)
        .assert_invalid(&["code"]);
    events.assert_dispatched_times::<events::TwoFactorThrottled<User>>(1);

    Ok(())
}

#[tokio::test]
async fn the_derive_needs_a_challenge_page_to_serve_requests() {
    let app = Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_auth(|auth, _| {
            auth.session::<model::Users<User>>();
        })
        .with_routing(|routing, _| {
            routing.web(|route| {
                route.get("/login", show_login);
            });
        })
        .create();

    let served = tokio::spawn(async move {
        app.get("/login").await;
    })
    .await;
    let problems = *served.unwrap_err().into_panic().downcast::<String>().unwrap();

    assert!(
        problems.contains("#[laravel::auth::page(two_factor_challenge)]"),
        "{problems}"
    );
}
