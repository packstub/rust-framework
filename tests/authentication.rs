use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use laravel::OrAbort;
use laravel::auth::{
    self, Auth, Authenticatable, Authenticate, Authenticated, EmailVerification, MustVerifyEmail, Passwords,
    RedirectIfAuthenticated, RememberToken, RequestGuard, RequirePassword, RequireVerifiedEmail, ResetPasswordEmail,
    UserProvider, VerificationEmail, events,
};
use laravel::axum::extract::FromRequestParts;
use laravel::axum::http::request::Parts;
use laravel::cache::{CacheManager, MemoryStore};
use laravel::container::Inject;
use laravel::crypt::{Cipher, Encrypter};
use laravel::event::Event;
use laravel::foundation::ApplicationBuilder;
use laravel::hash::{self, Password, PasswordHash};
use laravel::http::NoContent;
use laravel::mail::{self, Address};
use laravel::rate_limit::Limit;
use laravel::testing::TestResponse;
use laravel::testing::prelude::*;
use laravel::time::Timestamp;
use laravel::validation::{Rule, Rules, Valid, ValidRequest, Validate, ValidatesRequest};
use rstest::rstest;
use serde::Deserialize;
use serde_json::json;

use self::login_page::show_login;
use crate::support::failure;

#[derive(Clone, Debug, Authenticatable, MustVerifyEmail)]
struct User {
    id: u64,
    email: String,
    email_verified_at: Option<Timestamp>,
    password: Option<PasswordHash>,
    remember_token: Option<RememberToken>,
}

impl From<&User> for Address {
    fn from(user: &User) -> Self {
        Self::new(&user.email)
    }
}

#[derive(Default)]
struct Users {
    users: Mutex<Vec<User>>,
    finds: AtomicUsize,
}

impl Users {
    fn add(&self, email: &str, password: Option<PasswordHash>) {
        let mut users = self.users.lock().unwrap_or_else(PoisonError::into_inner);
        let id = users.len() as u64 + 1;
        users.push(User {
            id,
            email: email.to_owned(),
            email_verified_at: None,
            password,
            remember_token: None,
        });
    }

    fn get(&self, email: &str) -> User {
        self.users
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .find(|user| user.email == email)
            .cloned()
            .expect("the user exists")
    }

    fn update(&self, id: u64, update: impl FnOnce(&mut User)) {
        let mut users = self.users.lock().unwrap_or_else(PoisonError::into_inner);
        update(users.iter_mut().find(|user| user.id == id).expect("the user exists"));
    }
}

impl UserProvider for Users {
    type User = User;

    async fn find(&self, id: &u64) -> laravel::Result<Option<User>> {
        self.finds.fetch_add(1, Ordering::SeqCst);
        let users = self.users.lock().unwrap_or_else(PoisonError::into_inner);
        Ok(users.iter().find(|user| user.id == *id).cloned())
    }

    async fn find_for_login(&self, email: &str) -> laravel::Result<Option<User>> {
        let users = self.users.lock().unwrap_or_else(PoisonError::into_inner);
        Ok(users.iter().find(|user| user.email == email).cloned())
    }

    async fn update_password(&self, user: &User, password: &PasswordHash) -> laravel::Result<()> {
        self.update(user.id, |user| user.password = Some(password.clone()));
        Ok(())
    }

    async fn update_remember_token(&self, user: &User, token: &str) -> laravel::Result<()> {
        self.update(user.id, |user| user.remember_token = Some(token.into()));
        Ok(())
    }

    async fn mark_email_as_verified(&self, user: &User) -> laravel::Result<()> {
        self.update(user.id, |user| {
            user.email_verified_at = Some(laravel::now().timestamp())
        });
        Ok(())
    }
}

#[derive(Deserialize, Validate)]
#[validate(anyone)]
struct Login {
    #[validate(required, email)]
    email: String,
    #[validate(required)]
    password: Password,
    #[serde(default)]
    remember: bool,
}

#[derive(Deserialize, Validate)]
#[validate(anyone)]
struct UpdatePassword {
    #[validate(required, current_password)]
    current_password: Password,
    #[validate(required, min_length(8))]
    password: Password,
}

#[derive(Deserialize, Validate)]
#[validate(anyone)]
struct ForgotPassword {
    #[validate(required, email)]
    email: String,
}

#[derive(Deserialize, Validate)]
#[validate(anyone)]
struct ResetPassword {
    #[validate(required)]
    token: String,
    #[validate(required, email)]
    email: String,
    #[validate(required, min_length(8))]
    password: Password,
}

async fn send_reset_link(passwords: Passwords<User>, Valid(form): Valid<ForgotPassword>) -> laravel::Result<Redirect> {
    passwords.send_reset_link(&form.email).await?;

    Ok(Redirect::back().with("status", "If that email has an account, we've sent it a reset link."))
}

async fn send_reset_link_while_mail_is_down(
    passwords: Passwords<User>,
    Valid(form): Valid<ForgotPassword>,
) -> laravel::Result<Redirect> {
    passwords
        .send_reset_link_with(&form.email, async |_, _| {
            Err(laravel::abort_with(503, "The mail server is down."))
        })
        .await?;

    Ok(Redirect::back())
}

/// Shows the token and the email from a reset link, as a reset form would fill them in.
#[auth::page(reset_password)]
async fn show_reset_password(Params(token): Params<String>, request: Request) -> String {
    #[laravel::query]
    struct Email {
        #[default]
        email: String,
    }
    format!(
        "{token} {}",
        request
            .query::<Email>()
            .await
            .map(|query| query.email)
            .unwrap_or_default()
    )
}

async fn reset_password(passwords: Passwords<User>, Valid(form): Valid<ResetPassword>) -> laravel::Result<Redirect> {
    passwords.reset(&form.email, &form.token, &form.password).await?;

    Ok(Redirect::route(show_login, ()))
}

async fn reset_password_and_log_in(
    passwords: Passwords<User>,
    auth: Auth<User>,
    Valid(form): Valid<ResetPassword>,
) -> laravel::Result<Redirect> {
    let user = passwords.reset(&form.email, &form.token, &form.password).await?;
    auth.login(&user).await?;

    Ok(Redirect::route(dashboard, ()))
}

/// The login page beside a middleware named `auth`, which is a unit struct that a pattern named
/// `auth` in the page's generated registration would match.
mod login_page {
    use laravel::http::{Next, Request, Response};

    #[laravel::http::middleware]
    pub(super) async fn auth(request: Request, next: Next) -> Response {
        next.run(request).await
    }

    #[laravel::auth::page(login)]
    pub(super) async fn show_login() -> &'static str {
        "Log in"
    }
}

async fn login(auth: Auth<User>, Valid(form): Valid<Login>) -> laravel::Result<Redirect> {
    auth.attempt(&form.email, &form.password)
        .remember(form.remember)
        .await?;

    Ok(Redirect::intended(dashboard, ()))
}

async fn throttled_login(auth: Auth<User>, form: Valid<Login>) -> laravel::Result<Redirect> {
    auth.attempt(&form.email, &form.password)
        .remember(form.remember)
        .throttle(Limit::per_minute(2))
        .await?;

    Ok(Redirect::intended(dashboard, ()))
}

#[auth::page(home)]
async fn dashboard(user: Authenticated<User>) -> String {
    format!("Hello, {}", user.email)
}

async fn billing(user: Authenticated<User>) -> String {
    format!("Billing for {}", user.email)
}

async fn settings(user: Authenticated<User>) -> String {
    format!("Settings for {}", user.email)
}

#[auth::page(verification_notice)]
async fn verification_notice(user: Authenticated<User>) -> String {
    format!("Check {} for a verification link", user.email)
}

async fn resend_verification(
    user: Authenticated<User>,
    verification: EmailVerification<User>,
) -> laravel::Result<Redirect> {
    verification.send_link(&user).await?;

    Ok(Redirect::back())
}

#[auth::page(verify_email)]
async fn verify_email(verification: EmailVerification<User>) -> laravel::Result<Redirect> {
    verification.verify().await?;

    Ok(Redirect::intended(dashboard, ()))
}

async fn me(user: Authenticated<User>) -> String {
    format!("Hello, {}", user.email)
}

async fn greeting(user: Option<Authenticated<User>>) -> String {
    match user {
        Some(user) => format!("Hello, {}", user.email),
        None => "Hello, guest".to_owned(),
    }
}

async fn logged_in(request: Request) -> laravel::Result<String> {
    Ok(request.authenticated().await?.to_string())
}

/// Asks for the user three ways, which share one lookup.
async fn whoami(
    auth: Auth<User>,
    Authenticated(user): Authenticated<User>,
    request: Request,
) -> laravel::Result<String> {
    let from_request = request.user::<User>().await?.or_abort(401)?;
    let from_auth = auth.user().await?.or_abort(401)?;

    Ok(format!("{} {} {}", from_request.email, from_auth.email, user.email))
}

/// Logs out, then asks for the user again.
async fn logout_and_ask(auth: Auth<User>, request: Request) -> laravel::Result<String> {
    let before = request.user::<User>().await?.map(|user| user.email);
    auth.logout().await?;
    let after = request.user::<User>().await?.map(|user| user.email);

    Ok(format!(
        "{before:?} {after:?} {:?}",
        auth.user().await?.map(|user| user.email)
    ))
}

async fn api_logout(auth: Auth<User>) -> laravel::Result<NoContent> {
    auth.logout().await?;

    Ok(NoContent)
}

/// Logs the route's user in without a password, as a social login does.
async fn log_in_by_email(auth: Auth<User>, users: Inject<Users>, request: Request) -> laravel::Result<Redirect> {
    let user = users.get(request.route("email").or_abort(404)?);
    auth.login(&user).await?;

    Ok(Redirect::to("/dashboard"))
}

async fn logout(auth: Auth<User>) -> laravel::Result<Redirect> {
    auth.logout().await?;

    Ok(Redirect::to("/"))
}

async fn logout_current_device(auth: Auth<User>) -> laravel::Result<Redirect> {
    auth.logout_current_device().await?;

    Ok(Redirect::to("/"))
}

/// Renames a team. Only Taylor may, and the name can't be the team's slug.
#[derive(Deserialize, Validate)]
struct RenameTeam {
    #[validate(required)]
    name: String,
}

impl ValidatesRequest for RenameTeam {
    async fn authorize(request: &Request) -> laravel::Result<bool> {
        let user: Option<User> = request.user().await?;

        Ok(user.is_some_and(|user| user.email == "taylor@example.com"))
    }

    async fn rules(&self, request: &Request, rules: Rules) -> laravel::Result<Rules> {
        let slug = request.route("team").unwrap_or_default().to_owned();

        Ok(rules.field("name", [Rule::not_one_of([slug])]))
    }
}

async fn rename_team(team: ValidRequest<RenameTeam>) -> String {
    format!(
        "{} is now {}",
        team.request().route("team").unwrap_or_default(),
        team.name
    )
}

async fn update_password(auth: Auth<User>, Valid(form): Valid<UpdatePassword>) -> laravel::Result<Redirect> {
    auth.update_password(&form.password).await?;

    Ok(Redirect::back())
}

#[laravel::input]
#[validate(authenticated)]
struct ConfirmPassword {
    #[validate(required)]
    password: Password,
}

#[auth::page(confirm_password)]
async fn show_confirm_password() -> &'static str {
    "Confirm your password"
}

async fn confirm_password(auth: Auth<User>, form: Valid<ConfirmPassword>) -> laravel::Result<Redirect> {
    auth.confirm_password(&form.password).await?;
    Ok(Redirect::intended(dashboard, ()))
}

async fn logout_other_devices(auth: Auth<User>, form: Valid<ConfirmPassword>) -> laravel::Result<Redirect> {
    auth.logout_other_devices(&form.password).await?;
    Ok(Redirect::back())
}

async fn security(user: Authenticated<User>) -> String {
    format!("Security for {}", user.email)
}

async fn reset_to_a_default_password(auth: Auth<User>) -> laravel::Result<Redirect> {
    auth.update_password(&"default-password".into()).await?;

    Ok(Redirect::back())
}

/// Projects by ID, with the ID of the user who owns each.
const PROJECTS: [(u64, u64); 2] = [(1, 1), (2, 2)];

/// The project in the route's `{project}` parameter, when the logged-in user owns it.
struct OwnedProject(u64);

impl<S: Send + Sync> FromRequestParts<S> for OwnedProject {
    type Rejection = laravel::Error;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> laravel::Result<Self> {
        let user = Authenticated::<User>::from_request_parts(parts, state).await?;
        let Params(project) = Params::<u64>::from_request_parts(parts, state).await?;
        let (_, owner) = PROJECTS.into_iter().find(|(id, _)| *id == project).or_abort(404)?;
        laravel::abort_unless(owner == user.id, 403)?;

        Ok(Self(project))
    }
}

async fn edit_project(OwnedProject(project): OwnedProject) -> String {
    format!("Editing project {project}")
}

/// Asks for the user before a later middleware authenticates the request.
struct AskForTheUser;

impl laravel::http::Middleware for AskForTheUser {
    async fn handle(&self, request: Request, next: laravel::http::Next) -> laravel::Result<laravel::http::Response> {
        assert!(request.user::<User>().await?.is_none(), "the session has no user");

        Ok(next.run(request).await)
    }
}

/// Shares the logged-in user's email with every page.
#[cfg(feature = "inertia")]
struct ShareUser;

#[cfg(feature = "inertia")]
impl laravel::inertia::Middleware for ShareUser {
    async fn share(&self, request: &Request) -> laravel::Result<laravel::inertia::Props> {
        let user: Option<User> = request.user().await?;

        Ok(laravel::inertia::props! { "email" => user.map(|user| user.email) })
    }
}

/// Authenticates a request whose bearer token is a user's email address.
struct EmailTokens {
    users: Arc<Users>,
}

impl RequestGuard for EmailTokens {
    type User = User;

    async fn user(&self, request: &mut Request) -> laravel::Result<Option<User>> {
        let Some(token) = request.bearer_token() else {
            return Ok(None);
        };

        self.users.find_for_login(token).await
    }
}

fn app(users: &Arc<Users>) -> Application {
    configure(users).create()
}

fn configure(users: &Arc<Users>) -> ApplicationBuilder {
    let users = Arc::clone(users);

    Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_services(move |app| {
            app.instance_as(users);
            app.singleton(|app| async move {
                Ok(EmailTokens {
                    users: app.resolve::<Users>().await?,
                })
            });
        })
        .with_auth(|auth, _| {
            auth.session::<Users>().discover(env!("CARGO_CRATE_NAME"));
        })
        .with_middleware(|middleware, _| {
            #[cfg(feature = "inertia")]
            middleware.web(|web| {
                web.append(laravel::inertia::middleware(ShareUser));
            });
            let _ = middleware;
        })
        .with_routing(|routing, _| {
            routing.web(|route| {
                #[cfg(feature = "inertia")]
                route.inertia("/home", "Home");
                route
                    .get("/login", show_login)
                    .middleware(RedirectIfAuthenticated)
                    .middleware(login_page::auth);
                route.post("/login", login);
                route.post("/throttled-login", throttled_login);
                route.get("/confirm-password", show_confirm_password);
                route.post("/confirm-password", confirm_password);
                route.post("/logout-other-devices", logout_other_devices);
                route.get("/security", security).middleware(RequirePassword::default());
                route
                    .post("/security/update", security)
                    .middleware(RequirePassword::default());
                route
                    .get("/delete-account", security)
                    .middleware(RequirePassword::within(15.minutes()));
                route.get("/dashboard", dashboard).middleware(Authenticate);
                route.get("/billing", billing);
                route
                    .get("/settings", settings)
                    .middleware(Authenticate)
                    .middleware(RequireVerifiedEmail);
                route.middleware(Authenticate).group(|route| {
                    route.get("/verify-email", verification_notice);
                    route.post("/verify-email", resend_verification);
                });
                route.get("/verify-email/{id}/{hash}", verify_email);
                route.get("/whoami", whoami);
                route.get("/logged-in", logged_in);
                route.get("/greeting", greeting);
                route.post("/logout-and-ask", logout_and_ask);
                route
                    .middleware(AskForTheUser)
                    .middleware(Authenticate::via::<EmailTokens>())
                    .group(|route| {
                        route.get("/keyed", me);
                    });
                route.post("/logout", logout);
                route.post("/logout-current-device", logout_current_device);
                route.post("/sessions/{email}", log_in_by_email);
                route.post("/password", update_password).middleware(Authenticate);
                route.post("/password/default", reset_to_a_default_password);
                route.put("/teams/{team}", rename_team);
                route.get("/projects/{project}/edit", edit_project);
                route.middleware(RedirectIfAuthenticated).group(|route| {
                    route.post("/forgot-password", send_reset_link);
                    route.post(
                        "/forgot-password-while-mail-is-down",
                        send_reset_link_while_mail_is_down,
                    );
                    route.get("/reset-password/{token}", show_reset_password);
                    route.post("/reset-password", reset_password);
                    route.post("/reset-password-and-log-in", reset_password_and_log_in);
                });
            });
            routing.api(|route| {
                route.middleware(Authenticate::via::<EmailTokens>()).group(|route| {
                    route.get("/me", me);
                    route.post("/logout", api_logout);
                    route.post("/logout-current-device", logout_current_device);
                    route.get("/logged-in", logged_in);
                });
            });
            routing.routes(|route| {
                route
                    .get("/status", me)
                    .middleware(Authenticate::via::<EmailTokens>())
                    .middleware(RequireVerifiedEmail);
            });
        })
}

/// An application with Taylor's account, whose password is `secret-password`.
async fn with_taylor() -> (Application, Arc<Users>) {
    let users = Arc::new(Users::default());
    let app = app(&users);
    let password = app.scope(async || hash::make("secret-password").await).await.unwrap();
    users.add("taylor@example.com", Some(password));

    (app, users)
}

async fn log_in(app: &Application, password: &str, remember: bool) -> TestResponse {
    app.post("/login")
        .form(json!({ "email": "taylor@example.com", "password": password, "remember": remember }))
        .await
}

#[cfg(feature = "database")]
#[tokio::test]
async fn a_route_that_accepts_only_tokens_challenges_guests_instead_of_opening_the_login_page() {
    let app = configure(&Arc::default())
        .with_auth(|auth, _| {
            auth.tokens();
        })
        .with_routing(|routing, _| {
            routing.routes(|route| {
                route.get("/events", || async { "events" }).middleware(Authenticate);
            });
        })
        .create();

    app.get("/events")
        .header("accept", "text/event-stream")
        .await
        .assert_unauthorized()
        .assert_header("www-authenticate", "Bearer");
}

#[tokio::test]
async fn responses_assert_who_the_session_logged_in() {
    let (app, users) = with_taylor().await;
    users.add("abigail@example.com", None);
    let taylor = users.get("taylor@example.com");
    let abigail = users.get("abigail@example.com");

    let logged_in = app.post("/sessions/taylor@example.com").await;
    logged_in.assert_authenticated().assert_authenticated_as(&taylor);
    let someone_else = failure(|| {
        logged_in.assert_authenticated_as(&abigail);
    });
    let not_a_guest = failure(|| {
        logged_in.assert_guest();
    });

    let logged_out = app.post("/logout").with_cookies_from(&logged_in).await;
    logged_out.assert_guest();
    let no_one = failure(|| {
        logged_out.assert_authenticated();
    });

    app.get("/login").await.assert_guest();
    // Acting as a user doesn't log them in to the session...
    app.get("/billing").acting_as(&taylor).await.assert_ok().assert_guest();

    assert!(
        someone_else.contains("expected the user with ID 2 to be logged in, but the user with ID 1 is"),
        "{someone_else}"
    );
    assert!(not_a_guest.contains("but the user with ID 1 is"), "{not_a_guest}");
    assert!(
        no_one.contains("expected a user to be logged in, but the session has none"),
        "{no_one}"
    );
}

#[tokio::test]
async fn attempts_log_users_in_and_the_session_keeps_them_logged_in() {
    let (app, _) = with_taylor().await;

    let response = log_in(&app, "secret-password", false).await;
    response.assert_redirect_to("http://localhost/dashboard");

    app.get("/dashboard")
        .with_cookies_from(&response)
        .await
        .assert_ok()
        .assert_see("Hello, taylor@example.com");
    app.get("/dashboard").await.assert_redirect_to("http://localhost/login");
}

#[tokio::test]
async fn failed_attempts_go_back_with_an_error_on_the_email_field() {
    let (app, _) = with_taylor().await;

    for (email, password) in [
        ("taylor@example.com", "wrong-password"),
        ("nobody@example.com", "secret-password"),
    ] {
        let response = app
            .post("/login")
            .header("referer", "http://localhost/login")
            .form(json!({ "email": email, "password": password }))
            .await;

        response
            .assert_redirect_to("http://localhost/login")
            .assert_invalid(&["email"]);
        app.get("/dashboard")
            .with_cookies_from(&response)
            .await
            .assert_redirect_to("http://localhost/login");
    }

    app.post("/login")
        .json(json!({ "email": "nobody@example.com", "password": "secret-password" }))
        .await
        .assert_invalid_messages(&[("email", "These credentials do not match our records.")]);
}

#[tokio::test]
async fn login_attempts_are_throttled_per_login_and_ip_until_the_user_signs_in() {
    let (app, _) = with_taylor().await;
    app.freeze_time();
    let credentials = json!({ "email": "taylor@example.com", "password": "secret-password", "remember": true });

    // The provider matches case exactly, even though the limit ignores it...
    for (email, password) in [
        ("TAYLOR@example.com", "secret-password"),
        ("taylor@example.com", "wrong-password"),
    ] {
        app.post("/throttled-login")
            .json(json!({ "email": email, "password": password }))
            .await
            .assert_invalid_messages(&[("email", "These credentials do not match our records.")]);
    }

    app.travel(5_500.milliseconds());
    app.post("/throttled-login")
        .header("x-forwarded-for", "203.0.113.9")
        .json(&credentials)
        .await
        .assert_status(429)
        .assert_invalid_messages(&[("email", "Too many login attempts. Please try again in 25 seconds.")])
        .assert_guest()
        .assert_cookie_missing("remember_web");

    app.post("/throttled-login")
        .json(json!({ "email": "other@example.com", "password": "secret-password" }))
        .await
        .assert_invalid_messages(&[("email", "These credentials do not match our records.")]);
    app.post("/throttled-login")
        .with_ip([203, 0, 113, 9])
        .json(&credentials)
        .await
        .assert_authenticated();
    log_in(&app, "secret-password", false).await.assert_authenticated();

    app.travel(24.seconds());
    app.post("/throttled-login")
        .header("referer", "http://localhost/login")
        .form(&credentials)
        .await
        .assert_redirect_to("http://localhost/login")
        .assert_invalid_messages(&[("email", "Too many login attempts. Please try again in 1 second.")]);

    app.travel(500.milliseconds());
    app.post("/throttled-login")
        .json(&credentials)
        .await
        .assert_authenticated()
        .assert_cookie_present("remember_web");
    app.post("/throttled-login")
        .json(&credentials)
        .await
        .assert_authenticated();
}

#[tokio::test]
async fn the_login_throttle_ignores_accents() {
    let (app, _) = with_taylor().await;
    app.freeze_time();

    for email in ["tàylor@example.com", "TAYLÖR@example.com"] {
        app.post("/throttled-login")
            .json(json!({ "email": email, "password": "wrong-password" }))
            .await
            .assert_invalid_messages(&[("email", "These credentials do not match our records.")]);
    }

    app.post("/throttled-login")
        .json(json!({ "email": "taylor@example.com", "password": "secret-password" }))
        .await
        .assert_status(429)
        .assert_invalid_messages(&[("email", "Too many login attempts. Please try again in 30 seconds.")])
        .assert_guest();
}

#[tokio::test]
async fn guests_log_in_and_arrive_at_the_page_they_wanted() {
    let (app, _) = with_taylor().await;

    let guest = app.get("/dashboard?tab=billing").await;
    guest.assert_redirect_to("http://localhost/login");

    let response = app
        .post("/login")
        .with_cookies_from(&guest)
        .form(json!({ "email": "taylor@example.com", "password": "secret-password" }))
        .await;
    response.assert_redirect_to("http://localhost/dashboard?tab=billing");

    app.get("/dashboard")
        .header("accept", "application/json")
        .await
        .assert_unauthorized();
}

#[tokio::test]
async fn the_request_auth_and_authenticated_share_one_user_lookup() {
    let (app, users) = with_taylor().await;
    let response = log_in(&app, "secret-password", true).await;
    let finds = users.finds.load(Ordering::SeqCst);

    app.get("/whoami")
        .with_cookies_from(&response)
        .await
        .assert_ok()
        .assert_see("taylor@example.com taylor@example.com taylor@example.com");
    assert_eq!(users.finds.load(Ordering::SeqCst), finds + 1);
}

#[tokio::test]
async fn optional_users_are_none_for_guests() {
    let (app, _users) = with_taylor().await;
    app.get("/greeting").await.assert_ok().assert_see("Hello, guest");

    let response = log_in(&app, "secret-password", false).await;
    app.get("/greeting")
        .with_cookies_from(&response)
        .await
        .assert_ok()
        .assert_see("Hello, taylor@example.com");
}

#[cfg(feature = "inertia")]
#[tokio::test]
async fn inertia_shares_the_user_from_the_request() {
    let (app, _) = with_taylor().await;
    let response = log_in(&app, "secret-password", false).await;

    for (cookies, email) in [(Some(&response), json!("taylor@example.com")), (None, json!(null))] {
        let mut request = app.get("/home").header("x-inertia", "true");
        if let Some(cookies) = cookies {
            request = request.with_cookies_from(cookies);
        }
        request.await.assert_inertia().component("Home").equals("email", email);
    }
}

#[cfg(feature = "inertia")]
#[tokio::test]
async fn inertia_pages_reload_as_the_same_user() {
    let (app, users) = with_taylor().await;

    app.get("/home")
        .header("x-inertia", "true")
        .acting_as(&users.get("taylor@example.com"))
        .await
        .assert_inertia()
        .reload()
        .await
        .equals("email", "taylor@example.com");
}

#[tokio::test]
async fn the_request_has_no_user_after_logging_out() {
    let (app, _) = with_taylor().await;
    let response = log_in(&app, "secret-password", true).await;

    app.post("/logout-and-ask")
        .with_cookies_from(&response)
        .await
        .assert_ok()
        .assert_see(r#"Some("taylor@example.com") None None"#);
}

#[tokio::test]
async fn logged_in_users_skip_pages_for_guests() {
    let (app, _) = with_taylor().await;
    let response = log_in(&app, "secret-password", false).await;

    app.get("/login")
        .with_cookies_from(&response)
        .await
        .assert_redirect_to("http://localhost/dashboard");
    app.get("/login").await.assert_ok().assert_see("Log in");
}

#[tokio::test]
async fn remember_cookies_log_users_in_until_they_log_out() {
    let (app, users) = with_taylor().await;
    let response = log_in(&app, "secret-password", true).await;
    let remember = response.cookie("remember_web").expect("a remember cookie");
    assert!(users.get("taylor@example.com").remember_token.is_some());

    let remembered = app.get("/dashboard").cookie("remember_web", &remember).await;
    remembered.assert_ok().assert_see("Hello, taylor@example.com");

    app.get("/dashboard")
        .with_cookies_from(&remembered)
        .cookie("remember_web", "{}")
        .await
        .assert_ok()
        .assert_cookie_expired("remember_web");

    let logged_out = app.post("/logout").cookie("remember_web", &remember).await;
    logged_out.assert_redirect_to("/").assert_cookie_expired("remember_web");

    app.get("/dashboard")
        .cookie("remember_web", &remember)
        .await
        .assert_redirect_to("http://localhost/login");
}

#[tokio::test]
async fn via_remember_reports_whether_the_remember_cookie_authenticated_this_request() {
    async fn status(auth: Auth<User>) -> laravel::Result<String> {
        let via_remember = auth.via_remember().await?;
        let email = auth.user().await?.map_or_else(|| "guest".to_owned(), |user| user.email);

        Ok(format!("{via_remember}:{email}"))
    }

    async fn log_in_and_check(auth: Auth<User>, form: Valid<Login>) -> laravel::Result<String> {
        let before = auth.via_remember().await?;
        auth.attempt(&form.email, &form.password)
            .remember(form.remember)
            .await?;
        let after = auth.via_remember().await?;

        Ok(format!("{before}->{after}"))
    }

    async fn log_out_and_check(auth: Auth<User>) -> laravel::Result<String> {
        let before = auth.via_remember().await?;
        auth.logout_current_device().await?;
        let after = auth.via_remember().await?;

        Ok(format!("{before}->{after}"))
    }

    let users = Arc::new(Users::default());
    let app = configure(&users)
        .with_routing(|routing, _| {
            routing.web(|route| {
                // Otherwise ShareUser loads the user before `via_remember` runs...
                let status_route = route.get("/via-remember", status);
                #[cfg(feature = "inertia")]
                status_route.without_middleware::<ShareUser>();
                let _ = status_route;

                route.post("/via-remember/login", log_in_and_check);
                route.post("/via-remember/logout", log_out_and_check);
            });
            routing.api(|route| {
                route
                    .get("/via-remember", status)
                    .middleware(Authenticate::via::<EmailTokens>());
            });
        })
        .create();
    let password = app.scope(async || hash::make("secret-password").await).await.unwrap();
    users.add("taylor@example.com", Some(password));
    let taylor = users.get("taylor@example.com");

    app.get("/via-remember").await.assert_ok().assert_see("false:guest");
    app.get("/via-remember")
        .acting_as(&taylor)
        .await
        .assert_ok()
        .assert_see("false:taylor@example.com");
    app.get("/api/via-remember")
        .header("authorization", "Bearer taylor@example.com")
        .await
        .assert_ok()
        .assert_see("false:taylor@example.com");

    let logged_in = app
        .post("/via-remember/login")
        .form(json!({ "email": "taylor@example.com", "password": "secret-password", "remember": true }))
        .await;
    logged_in.assert_ok().assert_see("false->false");
    let remember = logged_in.cookie("remember_web").expect("a remember cookie");

    // The session takes precedence when the browser sends both cookies...
    app.get("/via-remember")
        .with_cookies_from(&logged_in)
        .await
        .assert_ok()
        .assert_see("false:taylor@example.com");

    let remembered = app.get("/via-remember").cookie("remember_web", &remember).await;
    remembered.assert_ok().assert_see("true:taylor@example.com");

    app.get("/via-remember")
        .with_cookies_from(&remembered)
        .cookie("remember_web", &remember)
        .await
        .assert_ok()
        .assert_see("false:taylor@example.com");

    app.post("/via-remember/login")
        .cookie("remember_web", &remember)
        .form(json!({ "email": "taylor@example.com", "password": "secret-password", "remember": true }))
        .await
        .assert_ok()
        .assert_see("true->false");

    app.post("/via-remember/logout")
        .cookie("remember_web", &remember)
        .await
        .assert_ok()
        .assert_see("true->false");
}

#[tokio::test]
async fn users_are_guests_once_their_session_and_remember_cookies_expire() {
    let (app, _) = with_taylor().await;
    app.freeze_time();
    let forgotten = log_in(&app, "secret-password", false).await;
    let remembered = log_in(&app, "secret-password", true).await;

    app.travel(3.hours());
    app.get("/dashboard")
        .with_cookies_from(&forgotten)
        .await
        .assert_redirect_to("http://localhost/login");
    app.get("/dashboard").with_cookies_from(&remembered).await.assert_ok();

    app.travel(400.days());
    app.get("/dashboard")
        .with_cookies_from(&remembered)
        .await
        .assert_redirect_to("http://localhost/login");
}

#[tokio::test]
async fn remember_cookies_without_an_expiry_are_forgotten() {
    let (app, _) = with_taylor().await;
    let remembered = log_in(&app, "secret-password", true).await;
    let mut value: serde_json::Value =
        serde_json::from_str(&remembered.cookie("remember_web").expect("a remember cookie")).unwrap();
    value.as_object_mut().unwrap().remove("expires");
    let unreadable = value.to_string();

    app.get("/dashboard")
        .cookie("remember_web", &unreadable)
        .await
        .assert_redirect_to("http://localhost/login")
        .assert_cookie_expired("remember_web");

    let session = log_in(&app, "secret-password", false).await;
    app.post("/logout")
        .with_cookies_from(&session)
        .cookie("remember_web", &unreadable)
        .await
        .assert_redirect_to("/")
        .assert_cookie_expired("remember_web");

    let login = app
        .post("/login")
        .cookie("remember_web", &unreadable)
        .form(json!({ "email": "taylor@example.com", "password": "secret-password", "remember": true }))
        .await;
    let replacement = login.cookie("remember_web").expect("a new remember cookie");

    app.get("/dashboard")
        .cookie("remember_web", &replacement)
        .await
        .assert_ok()
        .assert_see("Hello, taylor@example.com");
}

#[tokio::test]
async fn the_guard_can_remember_users_for_less_than_400_days() {
    let users = Arc::new(Users::default());
    let app = configure(&users)
        .with_auth(|auth, _| {
            auth.remember_for(14.days());
        })
        .create();
    let password = app.scope(async || hash::make("secret-password").await).await.unwrap();
    users.add("taylor@example.com", Some(password));
    app.freeze_time();
    let remembered = log_in(&app, "secret-password", true).await;
    let raw_cookie = remembered.cookie("remember_web").expect("a remember cookie");

    app.travel(13.days());
    app.get("/dashboard").with_cookies_from(&remembered).await.assert_ok();
    app.get("/dashboard")
        .cookie("remember_web", &raw_cookie)
        .await
        .assert_ok();

    app.travel(2.days());
    app.get("/dashboard")
        .with_cookies_from(&remembered)
        .await
        .assert_redirect_to("http://localhost/login");
    // Even replaying the cookie directly stops working once its configured lifetime passes...
    app.get("/dashboard")
        .cookie("remember_web", &raw_cookie)
        .await
        .assert_redirect_to("http://localhost/login")
        .assert_cookie_expired("remember_web");

    // Updating a password while remembered keeps the configured 14-day lifetime...
    let fresh = log_in(&app, "secret-password", true).await;
    let changed = app
        .post("/password")
        .with_cookies_from(&fresh)
        .form(json!({ "current_password": "secret-password", "password": "new-password" }))
        .await;
    changed.assert_redirect().assert_session_missing("errors");
    let refreshed = changed.cookie("remember_web").expect("a refreshed remember cookie");

    app.travel(13.days());
    app.get("/dashboard")
        .cookie("remember_web", &refreshed)
        .await
        .assert_ok();

    app.travel(2.days());
    app.get("/dashboard")
        .cookie("remember_web", &refreshed)
        .await
        .assert_redirect_to("http://localhost/login")
        .assert_cookie_expired("remember_web");
}

#[test]
#[should_panic(expected = "the remember cookie's lifetime must be at least a second")]
fn remember_for_rejects_lifetimes_shorter_than_a_second() {
    let users = Arc::new(Users::default());
    let _ = configure(&users)
        .with_auth(|auth, _| {
            auth.remember_for(0.seconds());
        })
        .create();
}

#[tokio::test]
async fn logging_out_forgets_the_user_and_their_other_remember_cookies() {
    let (app, _) = with_taylor().await;
    let laptop = log_in(&app, "secret-password", true).await;
    let phone = log_in(&app, "secret-password", false).await;

    let response = app.post("/logout").with_cookies_from(&phone).await;
    response.assert_redirect_to("/");

    app.get("/dashboard")
        .with_cookies_from(&response)
        .await
        .assert_redirect_to("http://localhost/login");
    app.get("/dashboard")
        .cookie("remember_web", laptop.cookie("remember_web").unwrap())
        .await
        .assert_redirect_to("http://localhost/login");
}

#[tokio::test]
async fn logging_out_the_current_device_keeps_the_users_other_remember_cookies() {
    let (app, users) = with_taylor().await;
    let laptop = log_in(&app, "secret-password", true).await;
    let phone = log_in(&app, "secret-password", true).await;
    let token = users.get("taylor@example.com").remember_token;

    let response = app.post("/logout-current-device").with_cookies_from(&phone).await;
    response.assert_redirect_to("/").assert_cookie_expired("remember_web");
    assert_eq!(users.get("taylor@example.com").remember_token, token);

    app.get("/dashboard")
        .with_cookies_from(&response)
        .await
        .assert_redirect_to("http://localhost/login");
    app.get("/dashboard")
        .cookie("remember_web", laptop.cookie("remember_web").unwrap())
        .await
        .assert_ok()
        .assert_see("Hello, taylor@example.com");
}

#[tokio::test]
async fn changing_a_password_logs_out_every_other_session_and_remember_cookie() {
    let (app, _) = with_taylor().await;
    let laptop = log_in(&app, "secret-password", true).await;
    let phone = log_in(&app, "secret-password", false).await;

    let changed = app
        .post("/password")
        .with_cookies_from(&laptop)
        .form(json!({ "current_password": "secret-password", "password": "new-password" }))
        .await;
    changed.assert_redirect().assert_session_missing("errors");

    app.get("/dashboard").with_cookies_from(&changed).await.assert_ok();
    app.get("/dashboard")
        .cookie(
            "remember_web",
            changed.cookie("remember_web").expect("a new remember cookie"),
        )
        .await
        .assert_ok();
    app.get("/dashboard")
        .with_cookies_from(&phone)
        .await
        .assert_redirect_to("http://localhost/login");
    app.get("/dashboard")
        .cookie("remember_web", laptop.cookie("remember_web").unwrap())
        .await
        .assert_redirect_to("http://localhost/login");

    log_in(&app, "secret-password", false).await.assert_invalid(&["email"]);
    log_in(&app, "new-password", false)
        .await
        .assert_redirect_to("http://localhost/dashboard");
}

#[tokio::test]
async fn storing_the_same_password_again_logs_out_the_other_devices() {
    let (app, _) = with_taylor().await;
    let laptop = log_in(&app, "secret-password", false).await;
    let phone = log_in(&app, "secret-password", false).await;

    let response = app
        .post("/password")
        .with_cookies_from(&laptop)
        .form(json!({ "current_password": "secret-password", "password": "secret-password" }))
        .await;
    response.assert_redirect().assert_session_missing("errors");

    app.get("/dashboard").with_cookies_from(&response).await.assert_ok();
    app.get("/dashboard")
        .with_cookies_from(&phone)
        .await
        .assert_redirect_to("http://localhost/login");
}

#[tokio::test]
async fn a_password_changed_elsewhere_logs_the_session_out() {
    let (app, users) = with_taylor().await;
    let response = log_in(&app, "secret-password", false).await;

    let taylor = users.get("taylor@example.com");
    let rehashed = app.scope(async || hash::make("secret-password").await).await.unwrap();
    users.update(taylor.id, |user| user.password = Some(rehashed));

    app.get("/dashboard")
        .with_cookies_from(&response)
        .await
        .assert_redirect_to("http://localhost/login");
}

#[tokio::test]
async fn removing_a_password_logs_out_its_sessions_and_remember_cookies() {
    let (app, users) = with_taylor().await;
    let response = log_in(&app, "secret-password", true).await;

    let taylor = users.get("taylor@example.com");
    users.update(taylor.id, |user| user.password = None);

    app.get("/dashboard")
        .with_cookies_from(&response)
        .await
        .assert_redirect_to("http://localhost/login");
    app.get("/dashboard")
        .cookie("remember_web", response.cookie("remember_web").unwrap())
        .await
        .assert_redirect_to("http://localhost/login");
}

#[tokio::test]
async fn guests_that_a_request_guard_or_a_password_change_rejects_are_sent_to_log_in() {
    let (app, _) = with_taylor().await;

    app.post("/password/default")
        .header("sec-fetch-site", "same-origin")
        .await
        .assert_redirect_to("http://localhost/login");
    app.get("/keyed").await.assert_redirect_to("http://localhost/login");
    app.post("/password/default")
        .json(json!({}))
        .await
        .assert_unauthorized()
        .assert_json_path("message", "Unauthenticated.");
}

#[tokio::test]
async fn guests_and_unverified_users_on_a_route_without_a_session_are_redirected() {
    let (app, _) = with_taylor().await;

    app.get("/status").await.assert_redirect_to("http://localhost/login");
    app.get("/status")
        .header("authorization", "Bearer taylor@example.com")
        .await
        .assert_redirect_to("http://localhost/verify-email");
}

#[tokio::test]
async fn the_current_password_must_match_to_change_it() {
    let (app, users) = with_taylor().await;
    let response = log_in(&app, "secret-password", false).await;
    let before = users.get("taylor@example.com").password;

    app.post("/password")
        .with_cookies_from(&response)
        .form(json!({ "current_password": "wrong-password", "password": "new-password" }))
        .await
        .assert_invalid(&["current_password"]);
    app.post("/password")
        .acting_as(&users.get("taylor@example.com"))
        .json(json!({ "current_password": "wrong-password", "password": "new-password" }))
        .await
        .assert_status(422)
        .assert_invalid_messages(&[("current_password", "The password is incorrect.")])
        .assert_valid(&["password"]);

    assert_eq!(users.get("taylor@example.com").password, before);
}

#[tokio::test]
async fn form_types_authorize_the_request_and_add_rules_from_it() {
    let (app, users) = with_taylor().await;
    users.add("jess@example.com", None);
    let rename = |name: &str| json!({ "name": name });

    app.put("/teams/laravel")
        .json(rename(""))
        .await
        .assert_forbidden()
        .assert_json_path("message", "This action is unauthorized.");
    app.put("/teams/laravel")
        .acting_as(&users.get("jess@example.com"))
        .json(rename("Laravel Labs"))
        .await
        .assert_forbidden();

    let taylor = users.get("taylor@example.com");
    app.put("/teams/laravel")
        .acting_as(&taylor)
        .json(rename("laravel"))
        .await
        .assert_status(422)
        .assert_invalid_messages(&[("name", "The selected name is invalid.")]);
    app.put("/teams/laravel")
        .acting_as(&taylor)
        .json(rename(""))
        .await
        .assert_status(422)
        .assert_invalid_messages(&[("name", "The name field is required.")]);
    app.put("/teams/laravel")
        .acting_as(&taylor)
        .json(rename("Laravel Labs"))
        .await
        .assert_ok()
        .assert_see("laravel is now Laravel Labs");
}

#[tokio::test]
async fn hashes_with_other_rounds_are_upgraded_when_users_log_in() {
    let users = Arc::new(Users::default());
    let app = app(&users);
    let older = Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_env("BCRYPT_ROUNDS", "5")
        .create();
    let password = older.scope(async || hash::make("secret-password").await).await.unwrap();
    users.add("taylor@example.com", Some(password));

    let response = log_in(&app, "secret-password", false).await;
    response.assert_redirect_to("http://localhost/dashboard");

    let upgraded = users.get("taylor@example.com").password.unwrap();
    assert!(
        upgraded.as_str().starts_with("$2y$04$"),
        "the hash was upgraded to 4 rounds"
    );
    app.get("/dashboard").with_cookies_from(&response).await.assert_ok();
}

#[tokio::test]
async fn users_without_a_password_cant_log_in_with_one() {
    let users = Arc::new(Users::default());
    let app = app(&users);
    users.add("taylor@example.com", None);

    log_in(&app, "", false).await.assert_invalid(&["password"]);
    log_in(&app, "secret-password", false).await.assert_invalid(&["email"]);
}

#[rstest]
#[case::empty_hash(None)]
#[case::hash_with_fewer_rounds(Some("4"))]
#[tokio::test]
async fn failed_logins_take_as_long_whether_or_not_the_account_exists(#[case] stored_rounds: Option<&str>) {
    let users = Arc::new(Users::default());
    let app = configure(&users).with_env("BCRYPT_ROUNDS", "10").create();
    let stored = match stored_rounds {
        Some(rounds) => {
            let older = Application::configure()
                .for_testing(env!("CARGO_MANIFEST_DIR"))
                .with_env("BCRYPT_ROUNDS", rounds)
                .create();
            older.scope(async || hash::make("secret-password").await).await.unwrap()
        }
        None => PasswordHash::from(""),
    };
    users.add("taylor@example.com", Some(stored));
    let fail = async |email: &str| {
        let started = Instant::now();
        app.post("/login")
            .form(json!({ "email": email, "password": "wrong-password" }))
            .await
            .assert_invalid(&["email"]);
        started.elapsed()
    };

    // The fastest of several runs, so other tests' load doesn't decide the comparison...
    let (mut missing, mut existing) = (Duration::MAX, Duration::MAX);
    for _ in 0..3 {
        missing = missing.min(fail("nobody@example.com").await);
        existing = existing.min(fail("taylor@example.com").await);
    }

    assert!(
        existing > missing / 2,
        "the existing account failed in {existing:?}, but a missing one in {missing:?}"
    );
}

#[tokio::test]
async fn passwords_too_long_to_hash_fail_validation_on_their_field() {
    let (app, _) = with_taylor().await;

    app.post("/login")
        .json(json!({ "email": "taylor@example.com", "password": "é".repeat(37) }))
        .await
        .assert_invalid_messages(&[("password", "The password field must not be greater than 72 bytes.")]);
    app.post("/login")
        .json(json!({ "email": "taylor@example.com", "password": 12345678 }))
        .await
        .assert_invalid_messages(&[("password", "The password field must be a string.")]);
}

#[tokio::test]
async fn extractors_built_on_authenticated_send_guests_to_log_in_and_check_ownership() {
    let (app, users) = with_taylor().await;
    users.add("jess@example.com", None);
    let taylor = users.get("taylor@example.com");

    let guest = app.get("/projects/1/edit").await;
    guest.assert_redirect_to("http://localhost/login");
    app.get("/projects/1/edit")
        .header("accept", "application/json")
        .await
        .assert_unauthorized()
        .assert_json_path("message", "Unauthenticated.");

    app.post("/login")
        .with_cookies_from(&guest)
        .form(json!({ "email": "taylor@example.com", "password": "secret-password" }))
        .await
        .assert_redirect_to("http://localhost/projects/1/edit");

    app.get("/projects/1/edit")
        .acting_as(&taylor)
        .await
        .assert_ok()
        .assert_see("Editing project 1");
    app.get("/projects/1/edit")
        .acting_as(&users.get("jess@example.com"))
        .await
        .assert_forbidden();
    app.get("/projects/3/edit").acting_as(&taylor).await.assert_not_found();
}

#[tokio::test]
async fn request_guards_authenticate_routes_without_a_session() {
    let (app, users) = with_taylor().await;

    app.get("/api/me")
        .header("authorization", "Bearer taylor@example.com")
        .await
        .assert_ok()
        .assert_see("Hello, taylor@example.com");
    app.get("/api/me")
        .header("authorization", "Bearer nobody@example.com")
        .await
        .assert_unauthorized();
    app.get("/api/me").await.assert_unauthorized();
    app.get("/api/me")
        .acting_as(&users.get("taylor@example.com"))
        .await
        .assert_ok()
        .assert_see("Hello, taylor@example.com");
}

#[tokio::test]
async fn request_guards_can_share_token_scopes_or_challenge_the_client() {
    #[derive(Clone)]
    struct Scope(&'static str);

    struct AccessTokens(User);

    impl RequestGuard for AccessTokens {
        type User = User;

        async fn user(&self, request: &mut Request) -> laravel::Result<Option<User>> {
            match request.bearer_token() {
                Some("reader") => {
                    request.extensions_mut().insert(Scope("orders:read"));
                    Ok(Some(self.0.clone()))
                }
                Some("limited") => {
                    Err(laravel::abort(403).with_header("www-authenticate", r#"Bearer error="insufficient_scope""#))
                }
                _ => Err(laravel::abort(401).with_header("www-authenticate", r#"Bearer realm="orders""#)),
            }
        }
    }

    async fn orders(user: Authenticated<User>, request: Request) -> String {
        format!("{} {}", user.email, request.extension::<Scope>().unwrap().0)
    }

    let users = Arc::new(Users::default());
    users.add("taylor@example.com", None);
    let taylor = users.get("taylor@example.com");
    let app = configure(&users)
        .with_services(move |app| {
            app.instance(FailingTokens);
            app.instance(AccessTokens(taylor));
        })
        .with_routing(|routing, _| {
            routing.web(|route| {
                route
                    .get("/orders", orders)
                    .middleware(Authenticate::via::<FailingTokens>().or::<AccessTokens>());
            });
        })
        .create();

    app.get("/orders")
        .header("authorization", "Bearer reader")
        .await
        .assert_ok()
        .assert_see("taylor@example.com orders:read");
    app.get("/orders")
        .await
        .assert_unauthorized()
        .assert_header("www-authenticate", r#"Bearer realm="orders""#);
    app.get("/orders")
        .header("authorization", "Bearer limited")
        .await
        .assert_forbidden()
        .assert_header("www-authenticate", r#"Bearer error="insufficient_scope""#);
}

#[tokio::test]
async fn the_request_says_whether_a_user_is_logged_in() {
    let (app, users) = with_taylor().await;

    app.get("/logged-in").await.assert_ok().assert_see("false");
    app.get("/logged-in")
        .acting_as(&users.get("taylor@example.com"))
        .await
        .assert_ok()
        .assert_see("true");
    app.get("/api/logged-in")
        .header("authorization", "Bearer taylor@example.com")
        .await
        .assert_ok()
        .assert_see("true");
}

#[tokio::test]
async fn request_guards_replace_a_guest_found_earlier_in_the_request() {
    let (app, _) = with_taylor().await;

    app.get("/keyed")
        .header("authorization", "Bearer taylor@example.com")
        .await
        .assert_ok()
        .assert_see("Hello, taylor@example.com");
}

#[tokio::test]
async fn request_guards_nested_in_another_for_the_same_user_type_still_run() {
    /// Authenticates a request whose `x-admin-token` header is Taylor's email address.
    struct AdminTokens {
        users: Arc<Users>,
    }

    impl RequestGuard for AdminTokens {
        type User = User;

        async fn user(&self, request: &mut Request) -> laravel::Result<Option<User>> {
            match request.header("x-admin-token") {
                Some(token @ "taylor@example.com") => self.users.find_for_login(token).await,
                _ => Ok(None),
            }
        }
    }

    let users = Arc::new(Users::default());
    let shared = Arc::clone(&users);
    let app = Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_services(move |app| {
            app.instance_as(shared);
            app.singleton(|app| async move {
                Ok(EmailTokens {
                    users: app.resolve::<Users>().await?,
                })
            });
            app.singleton(|app| async move {
                Ok(AdminTokens {
                    users: app.resolve::<Users>().await?,
                })
            });
        })
        .with_routing(|routing, _| {
            routing.api(|route| {
                route.middleware(Authenticate::via::<EmailTokens>()).group(|route| {
                    route.get("/me", me);
                    route.middleware(Authenticate::via::<AdminTokens>()).group(|route| {
                        route.get("/admin", me);
                    });
                });
            });
        })
        .create();
    users.add("taylor@example.com", None);
    users.add("jess@example.com", None);

    app.get("/api/me")
        .header("authorization", "Bearer jess@example.com")
        .await
        .assert_ok()
        .assert_see("Hello, jess@example.com");
    app.get("/api/admin")
        .header("authorization", "Bearer jess@example.com")
        .await
        .assert_unauthorized();
    app.get("/api/admin")
        .header("authorization", "Bearer jess@example.com")
        .header("x-admin-token", "jess@example.com")
        .await
        .assert_unauthorized();
    app.get("/api/admin")
        .header("authorization", "Bearer jess@example.com")
        .header("x-admin-token", "taylor@example.com")
        .await
        .assert_ok()
        .assert_see("Hello, taylor@example.com");
    app.get("/api/admin")
        .acting_as(&users.get("jess@example.com"))
        .await
        .assert_ok()
        .assert_see("Hello, jess@example.com");
}

#[tokio::test]
async fn session_methods_fail_for_users_from_a_request_guard() {
    let (app, _) = with_taylor().await;

    app.post("/api/logout")
        .header("authorization", "Bearer taylor@example.com")
        .await
        .assert_internal_server_error()
        .assert_see("needs a session guard");
    app.post("/api/logout-current-device")
        .header("authorization", "Bearer taylor@example.com")
        .await
        .assert_internal_server_error()
        .assert_see("`Auth::logout_current_device` needs a session guard");
}

#[tokio::test]
async fn validation_checks_the_password_of_a_user_from_a_request_guard() {
    async fn confirm(Valid(form): Valid<UpdatePassword>) -> NoContent {
        let _ = form;
        NoContent
    }

    let users = Arc::new(Users::default());
    let shared = Arc::clone(&users);
    let app = Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_services(move |app| {
            app.instance_as(shared);
            app.singleton(|app| async move {
                Ok(EmailTokens {
                    users: app.resolve::<Users>().await?,
                })
            });
        })
        .with_routing(|routing, _| {
            routing.api(|route| {
                route
                    .post("/password", confirm)
                    .middleware(Authenticate::via::<EmailTokens>());
            });
        })
        .create();
    let password = app.scope(async || hash::make("secret-password").await).await.unwrap();
    users.add("taylor@example.com", Some(password));

    app.post("/api/password")
        .header("authorization", "Bearer taylor@example.com")
        .json(json!({ "current_password": "secret-password", "password": "new-password" }))
        .await
        .assert_no_content();
    app.post("/api/password")
        .header("authorization", "Bearer taylor@example.com")
        .json(json!({ "current_password": "wrong-password", "password": "new-password" }))
        .await
        .assert_invalid_messages(&[("current_password", "The password is incorrect.")]);
}

/// The authentication events that the session guard dispatched, in order.
#[derive(Default)]
struct Dispatched(Mutex<Vec<String>>);

impl Dispatched {
    fn push(&self, event: String) {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).push(event);
    }

    fn take(&self) -> Vec<String> {
        std::mem::take(&mut self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

/// Checks the credentials without logging the user in.
async fn validate_credentials(auth: Auth<User>, Valid(form): Valid<Login>) -> laravel::Result<String> {
    Ok(auth.validate(&form.email, &form.password).await?.is_some().to_string())
}

/// Logs Taylor in inside a database transaction, noting when the transaction is about to commit.
#[cfg(feature = "database-sqlite")]
async fn log_in_in_a_transaction(
    auth: Auth<User>,
    users: Inject<Users>,
    dispatched: Inject<Dispatched>,
) -> laravel::Result<Redirect> {
    let user = users.get("taylor@example.com");
    laravel::db::transaction(async |_| {
        auth.login(&user).await?;
        dispatched.push("committing".to_owned());

        Ok(())
    })
    .await?;

    Ok(Redirect::to("/dashboard"))
}

/// An application that records the authentication events.
fn configure_with_events(users: &Arc<Users>) -> ApplicationBuilder {
    configure(users)
        .with_services(|app| {
            app.instance(Dispatched::default());
        })
        .with_routing(|routing, _| {
            routing.web(|route| {
                route.post("/validate", validate_credentials);
                #[cfg(feature = "database-sqlite")]
                route.post("/transaction", log_in_in_a_transaction);
            });
        })
        .with_events(|events, _| {
            events
                .listen(
                    |event: Event<events::AttemptingLogin>, dispatched: Inject<Dispatched>| async move {
                        dispatched.push(format!("attempting {} {}", event.login, event.remember));
                    },
                )
                .listen(
                    |event: Event<events::CredentialsValidated<User>>, dispatched: Inject<Dispatched>| async move {
                        dispatched.push(format!("validated {}", event.user.id));
                    },
                )
                .listen(
                    |event: Event<events::LoginFailed<User>>, dispatched: Inject<Dispatched>| async move {
                        let user = event.user.as_ref().map(|user| user.id);
                        dispatched.push(format!("failed {} {user:?}", event.login));
                    },
                )
                .listen(
                    |event: Event<events::LoggedIn<User>>, dispatched: Inject<Dispatched>| async move {
                        dispatched.push(format!("login {} {}", event.user.id, event.remember));
                    },
                )
                .listen(
                    |event: Event<events::UserAuthenticated<User>>, dispatched: Inject<Dispatched>| async move {
                        dispatched.push(format!("authenticated {}", event.user.id));
                    },
                )
                .listen(
                    |event: Event<events::LoggedOut<User>>, dispatched: Inject<Dispatched>| async move {
                        dispatched.push(format!("logout {}", event.user.id));
                    },
                )
                .listen(
                    |event: Event<events::CurrentDeviceLoggedOut<User>>, dispatched: Inject<Dispatched>| async move {
                        dispatched.push(format!("current device logout {}", event.user.id));
                    },
                )
                .listen(
                    |event: Event<events::OtherDevicesLoggedOut<User>>, dispatched: Inject<Dispatched>| async move {
                        dispatched.push(format!("other device logout {}", event.user.id));
                    },
                );
        })
}

/// An application with Taylor's account that records the authentication events.
async fn with_taylor_and_events() -> (Application, Arc<Users>, Inject<Dispatched>) {
    let users = Arc::new(Users::default());
    let app = configure_with_events(&users).create();
    let password = app.scope(async || hash::make("secret-password").await).await.unwrap();
    users.add("taylor@example.com", Some(password));
    let dispatched = app.resolve::<Dispatched>().await;

    (app, users, dispatched)
}

async fn with_generated_password() -> (Application, Arc<Users>, String) {
    let users = Arc::new(Users::default());
    let app = configure_with_events(&users).create();
    let password = laravel::str::password(24);
    let hash = app.scope(async || hash::make(&password).await).await.unwrap();
    users.add("taylor@example.com", Some(hash));

    (app, users, password)
}

#[tokio::test]
async fn password_checks_share_the_default_limit_with_login_attempts() {
    let (app, _, password) = with_generated_password().await;
    app.freeze_time();
    let fake = app
        .scope(async || laravel::event::fake().only::<events::LoginThrottled>())
        .await;
    for _ in 0..5 {
        app.post("/validate")
            .json(json!({ "email": "taylor@example.com", "password": "wrong-password" }))
            .await
            .assert_ok()
            .assert_see("false");
    }
    log_in(&app, &password, false)
        .await
        .assert_guest()
        .assert_invalid(&["email"]);
    fake.assert_dispatched_times::<events::LoginThrottled>(1);
    app.travel(12.seconds());
    log_in(&app, &password, false).await.assert_authenticated();
    log_in(&app, &password, false).await.assert_authenticated();
}

#[tokio::test]
async fn a_throttled_login_skips_the_credential_check_and_reports_the_wait() {
    let (app, _) = with_taylor().await;
    app.freeze_time();
    for _ in 0..2 {
        app.post("/throttled-login")
            .with_ip("2001:db8::1".parse::<std::net::IpAddr>().unwrap())
            .json(json!({ "email": "taylor@example.com", "password": "wrong-password" }))
            .await
            .assert_invalid(&["email"]);
    }

    let fake = app.scope(async || laravel::event::fake()).await;
    let ip = "2001:db8::2".parse::<std::net::IpAddr>().unwrap();
    app.post("/throttled-login")
        .with_ip(ip)
        .json(json!({ "email": "TAYLOR@example.com", "password": "secret-password" }))
        .await
        .assert_invalid(&["email"]);

    fake.assert_not_dispatched::<events::AttemptingLogin>()
        .assert_not_dispatched::<events::LoginFailed<User>>()
        .assert_dispatched_times::<events::LoginThrottled>(1);
    let throttled = &fake.dispatched::<events::LoginThrottled>()[0];
    assert_eq!(throttled.login, "TAYLOR@example.com");
    assert_eq!(throttled.ip, ip);
    assert_eq!(throttled.retry_after, 30.seconds());
}

#[tokio::test]
async fn successful_attempts_dispatch_login_events_in_order() {
    let (app, _, dispatched) = with_taylor_and_events().await;

    log_in(&app, "secret-password", false)
        .await
        .assert_redirect_to("http://localhost/dashboard");

    assert_eq!(
        dispatched.take(),
        [
            "attempting taylor@example.com false",
            "validated 1",
            "login 1 false",
            "authenticated 1",
        ]
    );
}

#[tokio::test]
async fn failed_attempts_report_the_user_the_provider_found() {
    let (app, _, dispatched) = with_taylor_and_events().await;

    log_in(&app, "wrong-password", true).await.assert_invalid(&["email"]);
    assert_eq!(
        dispatched.take(),
        [
            "attempting taylor@example.com true",
            "failed taylor@example.com Some(1)"
        ]
    );

    app.post("/login")
        .form(json!({ "email": "nobody@example.com", "password": "secret-password" }))
        .await
        .assert_invalid(&["email"]);
    assert_eq!(
        dispatched.take(),
        ["attempting nobody@example.com false", "failed nobody@example.com None"]
    );
}

#[tokio::test]
async fn credentials_validated_carries_the_upgraded_hash() {
    let users = Arc::new(Users::default());
    let app = configure_with_events(&users)
        .with_events(|events, _| {
            events.listen(
                |event: Event<events::CredentialsValidated<User>>, dispatched: Inject<Dispatched>| async move {
                    let hash = event.user.password.as_ref().map_or("", |hash| &hash.as_str()[..7]);
                    dispatched.push(format!("validated with {hash}"));
                },
            );
        })
        .create();
    let older = Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_env("BCRYPT_ROUNDS", "5")
        .create();
    let password = older.scope(async || hash::make("secret-password").await).await.unwrap();
    users.add("taylor@example.com", Some(password));
    let dispatched = app.resolve::<Dispatched>().await;

    log_in(&app, "secret-password", false)
        .await
        .assert_redirect_to("http://localhost/dashboard");

    assert_eq!(
        dispatched.take(),
        [
            "attempting taylor@example.com false",
            "validated 1",
            "validated with $2y$04$",
            "login 1 false",
            "authenticated 1",
        ]
    );
}

#[tokio::test]
async fn validation_dispatches_only_credentials_validated() {
    let (app, _, dispatched) = with_taylor_and_events().await;

    app.post("/validate")
        .form(json!({ "email": "taylor@example.com", "password": "secret-password" }))
        .await
        .assert_ok()
        .assert_see("true");
    assert_eq!(dispatched.take(), ["validated 1"]);

    app.post("/validate")
        .form(json!({ "email": "taylor@example.com", "password": "wrong-password" }))
        .await
        .assert_ok()
        .assert_see("false");
    assert!(dispatched.take().is_empty());
}

#[tokio::test]
async fn logging_in_dispatches_logged_in_then_user_authenticated() {
    let (app, _, dispatched) = with_taylor_and_events().await;

    app.post("/sessions/taylor@example.com").await.assert_redirect();

    assert_eq!(dispatched.take(), ["login 1 false", "authenticated 1"]);
}

#[tokio::test]
async fn the_session_dispatches_user_authenticated_once_per_request() {
    let (app, _, dispatched) = with_taylor_and_events().await;
    let response = log_in(&app, "secret-password", false).await;
    dispatched.take();

    app.get("/whoami").with_cookies_from(&response).await.assert_ok();
    assert_eq!(dispatched.take(), ["authenticated 1"]);

    app.get("/whoami").await.assert_redirect_to("http://localhost/login");
    assert!(dispatched.take().is_empty());
}

#[tokio::test]
async fn the_session_dispatches_user_authenticated_to_a_fake_without_listeners() {
    let (app, users) = with_taylor().await;
    let response = log_in(&app, "secret-password", false).await;

    app.scope(async || {
        let fake = laravel::event::fake();
        app.get("/dashboard").with_cookies_from(&response).await.assert_ok();

        fake.assert_dispatched_times::<events::UserAuthenticated<User>>(1);
        let user = &fake.dispatched::<events::UserAuthenticated<User>>()[0].user;
        assert_eq!(user.email, users.get("taylor@example.com").email);
    })
    .await;
}

#[tokio::test]
async fn remember_cookies_dispatch_a_remembered_login() {
    let (app, _, dispatched) = with_taylor_and_events().await;
    let response = log_in(&app, "secret-password", true).await;
    let remember = response.cookie("remember_web").expect("a remember cookie");
    dispatched.take();

    app.get("/dashboard")
        .cookie("remember_web", &remember)
        .await
        .assert_ok();

    assert_eq!(dispatched.take(), ["login 1 true"]);
}

#[tokio::test]
async fn logging_out_dispatches_the_logout_for_how_the_user_logged_out() {
    let (app, _, dispatched) = with_taylor_and_events().await;

    for (uri, event) in [
        ("/logout", "logout 1"),
        ("/logout-current-device", "current device logout 1"),
    ] {
        let response = log_in(&app, "secret-password", false).await;
        dispatched.take();

        app.post(uri).with_cookies_from(&response).await.assert_redirect_to("/");
        assert_eq!(dispatched.take(), ["authenticated 1", event]);

        app.post(uri).await.assert_redirect_to("/");
        assert!(dispatched.take().is_empty(), "a guest logging out dispatches nothing");
    }
}

#[tokio::test]
async fn a_password_changed_elsewhere_dispatches_current_device_logged_out() {
    let (app, users, dispatched) = with_taylor_and_events().await;
    let response = log_in(&app, "secret-password", false).await;
    dispatched.take();
    let password = app.scope(async || hash::make("new-password").await).await.unwrap();
    users.update(1, |user| user.password = Some(password));

    app.get("/dashboard")
        .with_cookies_from(&response)
        .await
        .assert_redirect_to("http://localhost/login");

    assert_eq!(dispatched.take(), ["current device logout 1"]);
}

#[tokio::test]
async fn changing_a_password_dispatches_other_devices_logged_out() {
    let (app, _, dispatched) = with_taylor_and_events().await;
    let response = log_in(&app, "secret-password", false).await;
    dispatched.take();

    app.post("/password")
        .with_cookies_from(&response)
        .form(json!({ "current_password": "secret-password", "password": "new-password" }))
        .await
        .assert_redirect()
        .assert_session_missing("errors");

    assert_eq!(dispatched.take(), ["authenticated 1", "other device logout 1"]);
}

#[tokio::test]
async fn users_from_a_request_guard_or_acting_as_dispatch_nothing() {
    let (app, users, dispatched) = with_taylor_and_events().await;

    app.get("/api/me")
        .header("authorization", "Bearer taylor@example.com")
        .await
        .assert_ok();
    app.get("/billing")
        .acting_as(&users.get("taylor@example.com"))
        .await
        .assert_ok();

    assert!(dispatched.take().is_empty());
}

#[cfg(feature = "database-sqlite")]
#[tokio::test]
async fn a_failing_login_listener_after_commit_does_not_interrupt_authentication() {
    let users = Arc::new(Users::default());
    let app = configure_with_events(&users)
        .with_events(|events, _| {
            events.listen(fail_to_audit);
        })
        .with_config(|config, _| {
            let mut connection = laravel::config::database::ConnectionConfig::new("sqlite::memory:");
            connection.max_connections = 1;
            config.database.default = "primary".into();
            config.database.connections.insert("primary".into(), connection);
        })
        .create();
    let password = app.scope(async || hash::make("secret-password").await).await.unwrap();
    users.add("taylor@example.com", Some(password));
    let dispatched = app.resolve::<Dispatched>().await;

    app.post("/transaction")
        .await
        .assert_redirect_to("/dashboard")
        .assert_authenticated()
        .assert_reported::<std::io::Error>();

    assert_eq!(dispatched.take(), ["committing", "login 1 false", "authenticated 1"]);
}

/// Fails, as a listener whose audit log is down would.
async fn fail_to_audit(_: Event<events::LoggedIn<User>>) -> laravel::Result<()> {
    Err(std::io::Error::other("the audit log is down").into())
}

/// Panics, as a listener with a bug would.
async fn panic_while_auditing(_: Event<events::LoggedOut<User>>) {
    panic!("the audit log panicked");
}

/// An application whose `LoggedIn` listener fails and whose `LoggedOut` listener panics, and the
/// messages of the errors it reported.
async fn with_failing_listeners() -> (Application, Arc<Mutex<Vec<String>>>) {
    let users = Arc::new(Users::default());
    let reported = Arc::new(Mutex::new(Vec::new()));
    let reports = Arc::clone(&reported);
    let app = configure_with_events(&users)
        .with_events(|events, _| {
            events.listen(fail_to_audit).listen(panic_while_auditing);
        })
        .with_errors(move |errors, _| {
            errors.report_all(move |error| reports.lock().unwrap().push(error.to_string()));
        })
        .create();
    let password = app.scope(async || hash::make("secret-password").await).await.unwrap();
    users.add("taylor@example.com", Some(password));

    (app, reported)
}

#[tokio::test]
async fn failing_and_panicking_listeners_are_reported_without_failing_the_login_or_logout() {
    let (app, reported) = with_failing_listeners().await;

    let response = log_in(&app, "secret-password", false).await;
    response
        .assert_redirect_to("http://localhost/dashboard")
        .assert_authenticated()
        .assert_reported::<std::io::Error>();

    app.post("/logout")
        .with_cookies_from(&response)
        .await
        .assert_redirect_to("/")
        .assert_guest();

    let reported = reported.lock().unwrap().clone();
    assert_eq!(reported.len(), 2, "{reported:?}");
    assert!(reported[0].contains("the audit log is down"), "{reported:?}");
    assert!(reported[1].contains("the audit log panicked"), "{reported:?}");
}

/// Ask for a reset link for `email`, open it, and return the token and the email its page shows.
/// `None` when no link was sent.
async fn reset_link(app: &Application, email: &str) -> Option<(String, String)> {
    let mail = app.scope(async || mail::fake()).await;

    app.post("/forgot-password")
        .form(json!({ "email": email }))
        .await
        .assert_redirect()
        .assert_session_missing("errors");

    let queued = mail.queued::<ResetPasswordEmail>().into_iter().next()?;
    let link = link_in(queued.text()?, "/reset-password/");
    let path = link
        .strip_prefix("http://localhost")
        .expect("the link is the application's");
    let page = app.get(path).await.text();
    let (token, email) = page.split_once(' ').expect("the page shows a token and an email");
    assert_eq!(queued.mailable().token, token);

    Some((token.to_owned(), email.to_owned()))
}

/// The link to a path starting with `prefix` in an email's text.
fn link_in(text: &str, prefix: &str) -> String {
    let start = text
        .find(&format!("http://localhost{prefix}"))
        .expect("the email has the link");

    text[start..].split_whitespace().next().unwrap().to_owned()
}

async fn reset(app: &Application, token: &str, email: &str, password: &str) -> TestResponse {
    app.post("/reset-password")
        .form(json!({ "token": token, "email": email, "password": password }))
        .await
}

/// The error a failed reset gives the `email` field, or `None` when the reset worked.
fn reset_error(response: &TestResponse) -> Option<String> {
    let error = response.session("errors")?.pointer("/default/email/0")?;

    Some(error.as_str().expect("the error is a message").to_owned())
}

const INVALID_TOKEN: &str = "This password reset token is invalid.";

#[tokio::test]
async fn reset_links_reset_the_password_once() {
    let (app, users) = with_taylor().await;
    let fake = app
        .scope(async || laravel::event::fake().only::<events::PasswordReset<User>>())
        .await;
    let (token, email) = reset_link(&app, "taylor@example.com").await.expect("a link is sent");
    assert_eq!(email, "taylor@example.com");
    fake.assert_nothing_dispatched();

    let response = reset(&app, &token, &email, "new-password").await;
    response.assert_redirect_to("http://localhost/login");
    assert_eq!(reset_error(&response), None);
    log_in(&app, "secret-password", false).await.assert_invalid(&["email"]);
    log_in(&app, "new-password", false)
        .await
        .assert_redirect_to("http://localhost/dashboard");

    let reused = reset(&app, &token, &email, "another-password").await;
    assert_eq!(reset_error(&reused).as_deref(), Some(INVALID_TOKEN));
    fake.assert_dispatched_times::<events::PasswordReset<User>>(1);
    let reset_user = &fake.dispatched::<events::PasswordReset<User>>()[0].user;
    assert_eq!(reset_user.email, email);
    assert_eq!(reset_user.password, users.get(&email).password);
    log_in(&app, "new-password", false)
        .await
        .assert_redirect_to("http://localhost/dashboard");
}

#[tokio::test]
async fn reset_links_carry_emails_with_plus_signs() {
    let (app, users) = with_taylor().await;
    users.add("jess+reset@example.com", None);

    let (token, email) = reset_link(&app, "jess+reset@example.com")
        .await
        .expect("a link is sent");
    assert_eq!(email, "jess+reset@example.com");

    assert_eq!(reset_error(&reset(&app, &token, &email, "new-password").await), None);
    assert!(
        users.get("jess+reset@example.com").password.is_some(),
        "the user has a password now"
    );
}

#[tokio::test]
async fn unknown_emails_get_the_same_response_and_no_link() {
    let (app, _) = with_taylor().await;
    let mail = app.scope(async || mail::fake()).await;

    let known = app
        .post("/forgot-password")
        .form(json!({ "email": "taylor@example.com" }))
        .await;
    let unknown = app
        .post("/forgot-password")
        .form(json!({ "email": "nobody@example.com" }))
        .await;

    mail.assert_queued_times::<ResetPasswordEmail>(1);
    for response in [&known, &unknown] {
        response.assert_redirect().assert_session_missing("errors");
    }
    assert_eq!(known.header("location"), unknown.header("location"));
    for response in [&known, &unknown] {
        assert_eq!(
            response.session("status"),
            Some(&json!("If that email has an account, we've sent it a reset link."))
        );
    }
}

#[tokio::test]
async fn a_new_link_waits_a_minute_and_replaces_the_old_one() {
    let (app, _) = with_taylor().await;
    app.travel_to("2026-10-12T12:00:00.9Z".parse::<Timestamp>().unwrap());
    let (first, email) = reset_link(&app, "taylor@example.com").await.expect("a link is sent");

    app.travel(59_200.milliseconds());
    assert_eq!(
        reset_link(&app, "taylor@example.com").await,
        None,
        "no link within a minute"
    );

    app.travel(2.seconds());
    let (second, _) = reset_link(&app, "taylor@example.com")
        .await
        .expect("a new link is sent");

    let old = reset(&app, &first, &email, "new-password").await;
    assert_eq!(reset_error(&old).as_deref(), Some(INVALID_TOKEN));
    assert_eq!(reset_error(&reset(&app, &second, &email, "new-password").await), None);
}

#[tokio::test]
async fn reset_links_expire_after_an_hour() {
    let (app, _) = with_taylor().await;

    let (token, email) = reset_link(&app, "taylor@example.com").await.expect("a link is sent");
    app.travel(59.minutes());
    assert_eq!(reset_error(&reset(&app, &token, &email, "new-password").await), None);

    let (token, email) = reset_link(&app, "taylor@example.com").await.expect("a link is sent");
    app.travel(61.minutes());
    let expired = reset(&app, &token, &email, "newer-password").await;
    assert_eq!(reset_error(&expired).as_deref(), Some(INVALID_TOKEN));
}

#[tokio::test]
async fn a_token_works_only_with_its_own_email_and_wrong_tokens_dont_spend_it() {
    let (app, users) = with_taylor().await;
    users.add("jess@example.com", None);
    let (token, email) = reset_link(&app, "taylor@example.com").await.expect("a link is sent");
    reset_link(&app, "jess@example.com").await.expect("a link is sent");

    let someone_else = reset(&app, &token, "jess@example.com", "new-password").await;
    assert_eq!(reset_error(&someone_else).as_deref(), Some(INVALID_TOKEN));
    let wrong = reset(&app, "not-the-token", &email, "new-password").await;
    assert_eq!(reset_error(&wrong).as_deref(), Some(INVALID_TOKEN));
    assert!(users.get("jess@example.com").password.is_none());

    assert_eq!(reset_error(&reset(&app, &token, &email, "new-password").await), None);
}

#[tokio::test]
async fn a_link_stops_working_once_the_user_changes_their_email() {
    let (app, users) = with_taylor().await;
    let (token, email) = reset_link(&app, "taylor@example.com").await.expect("a link is sent");
    let taylor = users.get("taylor@example.com");
    users.update(taylor.id, |user| user.email = "otwell@example.com".to_owned());

    for email in [email.as_str(), "otwell@example.com"] {
        let response = reset(&app, &token, email, "new-password").await;
        assert_eq!(reset_error(&response).as_deref(), Some(INVALID_TOKEN), "with {email}");
    }
}

#[tokio::test]
async fn reset_emails_go_to_the_user_with_a_link_that_expires_in_an_hour() {
    let (app, _) = with_taylor().await;
    let mail = app.scope(async || mail::fake()).await;

    app.post("/forgot-password")
        .form(json!({ "email": "taylor@example.com" }))
        .await
        .assert_redirect();

    mail.assert_queued_where::<ResetPasswordEmail>(|email| {
        let text = email.text().unwrap();
        email.has_to("taylor@example.com")
            && email.subject() == "Reset your password"
            && text.contains("Reset password: http://localhost/reset-password/")
            && text.contains("?email=taylor%40example.com")
            && text.contains("This link expires in 60 minutes.")
    });
}

#[tokio::test]
async fn reset_emails_need_a_reset_page() {
    let app = Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_services(|app| {
            app.instance(Members);
        })
        .with_auth(|auth, _| {
            auth.session::<Members>();
        })
        .with_routing(|routing, _| {
            routing.web(|route| {
                route.post("/forgot-password", async |passwords: Passwords<Member>| {
                    passwords.send_reset_link("nobody@example.com").await
                });
            });
        })
        .create();
    let mail = app.scope(async || mail::fake()).await;

    app.post("/forgot-password")
        .header("accept", "application/json")
        .form(json!({ "email": "nobody@example.com" }))
        .await
        .assert_internal_server_error()
        .assert_json_path(
            "message",
            "reset links need a page to open: mark the reset page's handler `#[laravel::auth::page(reset_password)]`",
        );
    mail.assert_nothing_sent();
}

#[tokio::test]
async fn a_link_that_fails_to_send_can_be_sent_again_right_away() {
    let (app, _) = with_taylor().await;
    let fake = app
        .scope(async || laravel::event::fake().only::<events::PasswordResetLinkSent<User>>())
        .await;

    app.post("/forgot-password-while-mail-is-down")
        .form(json!({ "email": "taylor@example.com" }))
        .await
        .assert_status(503);

    assert!(reset_link(&app, "nobody@example.com").await.is_none());
    fake.assert_nothing_dispatched();
    reset_link(&app, "taylor@example.com").await.expect("a link is sent");
    assert!(reset_link(&app, "taylor@example.com").await.is_none());
    fake.assert_dispatched_times::<events::PasswordResetLinkSent<User>>(1)
        .assert_dispatched_where::<events::PasswordResetLinkSent<User>>(|event| {
            event.user.email == "taylor@example.com"
        });
}

#[tokio::test]
async fn resetting_a_password_logs_out_every_session_and_remember_cookie() {
    let (app, _) = with_taylor().await;
    let laptop = log_in(&app, "secret-password", true).await;
    let (token, email) = reset_link(&app, "taylor@example.com").await.expect("a link is sent");

    let reset = app
        .post("/reset-password-and-log-in")
        .form(json!({ "token": token, "email": email, "password": "new-password" }))
        .await;
    reset.assert_redirect_to("http://localhost/dashboard");

    app.get("/dashboard").with_cookies_from(&reset).await.assert_ok();
    app.get("/dashboard")
        .with_cookies_from(&laptop)
        .await
        .assert_redirect_to("http://localhost/login");
    app.get("/dashboard")
        .cookie("remember_web", laptop.cookie("remember_web").unwrap())
        .await
        .assert_redirect_to("http://localhost/login");
}

#[tokio::test]
async fn reset_links_keep_working_after_rotating_the_application_key() {
    let users = Arc::new(Users::default());
    let cache = MemoryStore::default();
    let with_keys = |key: String, previous_keys: Vec<String>| {
        let cache = cache.clone();
        configure(&users)
            .with_config(move |config, _| {
                config.app.key = Some(key);
                config.app.previous_keys = previous_keys;
            })
            .booted(|app| async move {
                app.resolve::<CacheManager>().await?.add_store("memory", cache);
                laravel::Result::Ok(())
            })
            .create()
    };
    let old_key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let before = with_keys(old_key.clone(), Vec::new());
    users.add("taylor@example.com", None);
    let (token, email) = reset_link(&before, "taylor@example.com").await.expect("a link is sent");

    let after = with_keys(Encrypter::generate_key(Cipher::Aes256Cbc), vec![old_key]);
    assert_eq!(reset_error(&reset(&after, &token, &email, "new-password").await), None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_token_resets_once_when_requests_race() {
    let (app, _) = with_taylor().await;
    let (token, email) = reset_link(&app, "taylor@example.com").await.expect("a link is sent");

    let (first, second) = tokio::join!(
        reset(&app, &token, &email, "first-password"),
        reset(&app, &token, &email, "second-password"),
    );

    let errors = [reset_error(&first), reset_error(&second)];
    assert_eq!(errors.iter().filter(|error| error.is_none()).count(), 1, "{errors:?}");
}

#[test]
#[should_panic(expected = "an application has one session guard")]
fn applications_have_one_session_guard() {
    configure(&Arc::new(Users::default()))
        .with_auth(|auth, _| {
            auth.session::<Users>();
        })
        .create();
}

#[test]
fn derived_users_read_the_fields_marked_with_auth() {
    #[derive(Clone, Authenticatable)]
    struct Member {
        #[auth(id)]
        handle: String,
        #[auth(password)]
        hash: PasswordHash,
        #[auth(remember_token)]
        token: RememberToken,
        // Unmarked fields with the conventional names don't count once another field is marked...
        id: u64,
        password: Option<PasswordHash>,
    }

    let member = Member {
        handle: "taylor".to_owned(),
        hash: PasswordHash::from("$2y$04$hash"),
        token: RememberToken::from("token"),
        id: 7,
        password: None,
    };

    assert_eq!(member.auth_id(), "taylor");
    assert_eq!(member.auth_password().map(PasswordHash::as_str), Some("$2y$04$hash"));
    assert_eq!(member.remember_token(), Some("token"));
    let _ = (member.id, member.password);
}

/// Ask for a verification link in the session that `session` holds, and return the link's path.
async fn verification_link(app: &Application, session: &TestResponse) -> String {
    let mail = app.scope(async || mail::fake()).await;

    app.post("/verify-email")
        .with_cookies_from(session)
        .await
        .assert_redirect();

    let email = mail.queued::<VerificationEmail>();
    let email = email.first().expect("a link is sent");
    assert!(email.has_to("taylor@example.com"));
    assert_eq!(email.subject(), "Verify your email address");
    let text = email.text().expect("the email has text");
    assert!(text.contains("This link expires in 60 minutes."), "{text}");

    link_in(text, "/verify-email/")
        .strip_prefix("http://localhost")
        .expect("the link is the application's")
        .to_owned()
}

#[tokio::test]
async fn unverified_users_verify_their_email_and_arrive_at_the_page_they_wanted() {
    let (app, users) = with_taylor().await;
    let fake = app
        .scope(async || laravel::event::fake().only::<events::EmailVerified<User>>())
        .await;
    let session = log_in(&app, "secret-password", false).await;

    app.get("/settings?tab=profile")
        .with_cookies_from(&session)
        .await
        .assert_redirect_to("http://localhost/verify-email");
    app.get("/settings")
        .with_cookies_from(&session)
        .header("accept", "application/json")
        .await
        .assert_forbidden()
        .assert_see("Your email address is not verified.");

    let link = verification_link(&app, &session).await;
    assert!(link.starts_with("/verify-email/1/"), "{link}");
    fake.assert_nothing_dispatched();
    app.get(&link)
        .with_cookies_from(&session)
        .await
        .assert_redirect_to("http://localhost/settings?tab=profile");
    assert!(users.get("taylor@example.com").email_verified_at.is_some());
    fake.assert_dispatched_where::<events::EmailVerified<User>>(|event| {
        event.user.id == 1 && event.user.has_verified_email()
    });

    app.get("/settings")
        .with_cookies_from(&session)
        .await
        .assert_ok()
        .assert_see("Settings for taylor@example.com");

    let mail = app.scope(async || mail::fake()).await;
    app.post("/verify-email")
        .with_cookies_from(&session)
        .await
        .assert_redirect();
    mail.assert_nothing_sent();
    app.get(&link)
        .with_cookies_from(&session)
        .await
        .assert_redirect_to("http://localhost/dashboard");
    fake.assert_dispatched_times::<events::EmailVerified<User>>(1);
}

#[tokio::test]
async fn guests_who_open_a_verification_link_log_in_and_come_back_to_it() {
    let (app, users) = with_taylor().await;
    let link = verification_link(&app, &log_in(&app, "secret-password", false).await).await;

    let guest = app.get(&link).await;
    guest.assert_redirect_to("http://localhost/login");
    assert!(users.get("taylor@example.com").email_verified_at.is_none());

    let response = app
        .post("/login")
        .with_cookies_from(&guest)
        .form(json!({ "email": "taylor@example.com", "password": "secret-password" }))
        .await;
    response.assert_redirect_to(format!("http://localhost{link}"));

    app.get(&link)
        .with_cookies_from(&response)
        .await
        .assert_redirect_to("http://localhost/dashboard");
    assert!(users.get("taylor@example.com").email_verified_at.is_some());
}

#[tokio::test]
async fn verification_links_fail_when_changed_expired_or_not_for_this_user_and_address() {
    let (app, users) = with_taylor().await;
    users.add("jess@example.com", None);
    let link = verification_link(&app, &log_in(&app, "secret-password", false).await).await;

    let changed = link.replacen("/verify-email/1/", "/verify-email/2/", 1);
    app.get(&changed)
        .acting_as(&users.get("jess@example.com"))
        .await
        .assert_forbidden()
        .assert_see("Invalid signature.");

    app.get(&link)
        .acting_as(&users.get("jess@example.com"))
        .await
        .assert_forbidden()
        .assert_see("This verification link is invalid.");

    users.update(1, |user| user.email = "otwell@example.com".to_owned());
    app.get(&link)
        .acting_as(&users.get("otwell@example.com"))
        .await
        .assert_forbidden()
        .assert_see("This verification link is invalid.");

    users.update(1, |user| user.email = "taylor@example.com".to_owned());
    app.travel(61.minutes());
    app.get(&link)
        .acting_as(&users.get("taylor@example.com"))
        .await
        .assert_forbidden()
        .assert_see("This link has expired.");

    assert!(users.get("taylor@example.com").email_verified_at.is_none());
    assert!(users.get("jess@example.com").email_verified_at.is_none());
}

/// A user type that doesn't derive `MustVerifyEmail`.
#[derive(Clone, Authenticatable)]
struct Member {
    id: u64,
    password: Option<PasswordHash>,
    remember_token: Option<RememberToken>,
}

struct Members;

impl From<&Member> for Address {
    fn from(member: &Member) -> Self {
        Self::new(format!("member-{}@example.com", member.id))
    }
}

impl UserProvider for Members {
    type User = Member;

    async fn find(&self, id: &u64) -> laravel::Result<Option<Member>> {
        Ok(Some(Member {
            id: *id,
            password: None,
            remember_token: None,
        }))
    }

    async fn find_for_login(&self, _: &str) -> laravel::Result<Option<Member>> {
        Ok(None)
    }

    async fn update_password(&self, _: &Member, _: &PasswordHash) -> laravel::Result<()> {
        Ok(())
    }

    async fn update_remember_token(&self, _: &Member, _: &str) -> laravel::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn users_whose_type_doesnt_verify_emails_pass_require_verified_email() {
    let app = Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_services(|app| {
            app.instance(Members);
        })
        .with_auth(|auth, _| {
            auth.session::<Members>();
        })
        .with_routing(|routing, _| {
            routing.web(|route| {
                route
                    .get("/settings", async |member: Authenticated<Member>| {
                        format!("Settings for {}", member.id)
                    })
                    .middleware(Authenticate)
                    .middleware(RequireVerifiedEmail);
            });
        })
        .create();
    let member = Member {
        id: 7,
        password: None,
        remember_token: None,
    };

    app.get("/settings")
        .acting_as(&member)
        .await
        .assert_ok()
        .assert_see("Settings for 7");
}

#[test]
fn users_whose_type_doesnt_verify_emails_count_as_verified() {
    let mut user = User {
        id: 1,
        email: "taylor@example.com".to_owned(),
        email_verified_at: None,
        password: None,
        remember_token: None,
    };
    let member = Member {
        id: 7,
        password: None,
        remember_token: None,
    };

    assert!(!auth::has_verified_email(&user));
    assert!(auth::has_verified_email(&member));

    user.email_verified_at = Some(Timestamp::from_second(1_800_000_000).unwrap());

    assert!(auth::has_verified_email(&user));
}

/// The panic a test request gets from an application whose auth pages are invalid, or an empty
/// string when the request is served.
async fn serving_problems(app: Application) -> String {
    let served = tokio::spawn(async move {
        app.get("/login").await;
    })
    .await;

    match served {
        Ok(()) => String::new(),
        Err(error) => *error.into_panic().downcast::<String>().expect("the panic is a message"),
    }
}

#[tokio::test]
async fn verification_pages_and_the_derive_need_each_other_to_serve_requests() {
    let routes = |verify_route: &'static str| {
        move |routing: &mut laravel::routing::Routing, _: &laravel::config::Config| {
            routing.web(|route| {
                route.get("/login", show_login);
                route.get("/dashboard", dashboard);
                route.get("/reset-password/{token}", show_reset_password);
                route.get("/confirm-password", show_confirm_password);
                route.get("/verify-email", verification_notice);
                route.get(verify_route, verify_email);
            });
        }
    };

    let members = Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_services(|app| {
            app.instance(Members);
        })
        .with_auth(|auth, _| {
            auth.session::<Members>().discover(env!("CARGO_CRATE_NAME"));
        })
        .with_routing(routes("/verify-email/{id}/{hash}"))
        .create();
    let members = serving_problems(members).await;
    assert!(
        members.contains("::verify_email` is marked `#[laravel::auth::page(verify_email)]`")
            && members.contains("::verification_notice` is marked `#[laravel::auth::page(verification_notice)]`")
            && members.contains("derive `MustVerifyEmail` for the user type"),
        "{members}"
    );

    let users = |verify_route| {
        let users = Arc::new(Users::default());
        Application::configure()
            .for_testing(env!("CARGO_MANIFEST_DIR"))
            .with_services(move |app| {
                app.instance_as(users);
            })
            .with_auth(|auth, _| {
                auth.session::<Users>().discover(env!("CARGO_CRATE_NAME"));
            })
            .with_routing(routes(verify_route))
            .create()
    };
    let missing_hash = serving_problems(users("/verify-email/{id}")).await;
    assert!(
        missing_hash.contains("so its route needs the `{hash}` parameter, as in `/verify-email/{id}/{hash}`"),
        "{missing_hash}"
    );
    assert_eq!(serving_problems(users("/verify-email/{id}/{hash}")).await, "");

    let without_pages = Arc::new(Users::default());
    let without_pages = Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_services(move |app| {
            app.instance_as(without_pages);
        })
        .with_auth(|auth, _| {
            auth.session::<Users>();
        })
        .create();
    without_pages.command("route:list").await.assert_successful();
    let problems = serving_problems(without_pages).await;
    assert!(
        problems.contains(
            "derives `MustVerifyEmail`, so verification links need a page to open: mark the handler of a route such as"
        ),
        "{problems}"
    );
}

#[tokio::test]
async fn broadcast_channel_with_authenticated_user_denies_guests_with_403_even_with_a_login_page() {
    let users = Arc::new(Users::default());
    let app = configure(&users)
        .with_config(|config, _| {
            config.broadcasting.default = "reverb".into();
            config.broadcasting.add_connection(
                "reverb",
                laravel::config::broadcasting::Reverb::new("app", "key", "secret"),
            );
        })
        .with_routing(|routing, _| {
            routing.channels(|channel| {
                channel.private(
                    "orders.{order}",
                    async |user: Authenticated<User>, Params(order): Params<u64>| user.id == order,
                );
            });
        })
        .create();

    // Form-encoded guest request (as Echo sends) gets 403, not a 302 redirect to /login...
    app.post("/broadcasting/auth")
        .form([("socket_id", "3.97"), ("channel_name", "private-orders.42")])
        .await
        .assert_forbidden();
}

struct HeaderEmailTokens {
    users: Arc<Users>,
    calls: Arc<AtomicUsize>,
}

impl RequestGuard for HeaderEmailTokens {
    type User = User;

    async fn user(&self, request: &mut Request) -> laravel::Result<Option<User>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let Some(email) = request.header("x-api-email") else {
            return Ok(None);
        };

        self.users.find_for_login(email).await
    }
}

struct FailingTokens;

impl RequestGuard for FailingTokens {
    type User = User;

    async fn user(&self, request: &mut Request) -> laravel::Result<Option<User>> {
        if request.header("x-fail-guard").is_some() {
            return Err(laravel::abort_with(503, "Token store unavailable."));
        }
        Ok(None)
    }
}

struct MemberTokens;

impl RequestGuard for MemberTokens {
    type User = Member;

    async fn user(&self, request: &mut Request) -> laravel::Result<Option<Member>> {
        let Some(id) = request.header("x-member-id").and_then(|id| id.parse().ok()) else {
            return Ok(None);
        };
        Ok(Some(Member {
            id,
            password: None,
            remember_token: None,
        }))
    }
}

/// Reads the user from `Auth<User>` before a later middleware runs, seeding `AuthCache`.
struct WarmUserCache;

impl laravel::http::Middleware for WarmUserCache {
    async fn handle(&self, request: Request, next: laravel::http::Next) -> laravel::Result<laravel::http::Response> {
        let _ = request.user::<User>().await?;

        Ok(next.run(request).await)
    }
}

async fn maybe_me(auth: Auth<User>) -> laravel::Result<String> {
    Ok(match auth.user().await? {
        Some(user) => format!("user:{}", user.email),
        None => "guest".to_owned(),
    })
}

#[tokio::test]
async fn request_guard_or_session_accepts_bearer_tokens_or_sessions_and_rejects_guests() {
    let users = Arc::new(Users::default());
    let hybrid = Authenticate::via::<EmailTokens>().or_session();
    let app = configure(&users)
        .with_routing(move |routing, _| {
            let web_hybrid = hybrid.clone();
            routing.web(move |route| {
                route.get("/hybrid", me).middleware(web_hybrid);
            });
            routing.api(move |route| {
                route
                    .get("/hybrid-stateful", me)
                    .middleware(laravel::cookie::EncryptCookies::default())
                    .middleware(laravel::session::StartSession)
                    .middleware(hybrid);
                route
                    .get("/hybrid-stateless", me)
                    .middleware(Authenticate::via::<EmailTokens>().or_session());
            });
        })
        .create();
    let password = app.scope(async || hash::make("secret-password").await).await.unwrap();
    users.add("taylor@example.com", Some(password));
    users.add("abigail@example.com", None);
    let taylor = users.get("taylor@example.com");

    app.get("/hybrid").await.assert_redirect_to("/login");
    app.get("/hybrid").json(json!({})).await.assert_unauthorized();
    app.get("/api/hybrid-stateful").await.assert_unauthorized();

    app.get("/api/hybrid-stateless")
        .await
        .assert_internal_server_error()
        .assert_see("needs a session");

    let session = app.post("/sessions/taylor@example.com").await;
    for path in ["/hybrid", "/api/hybrid-stateful"] {
        app.get(path)
            .header("authorization", "Bearer taylor@example.com")
            .await
            .assert_ok()
            .assert_see("Hello, taylor@example.com");
        app.get(path)
            .with_cookies_from(&session)
            .await
            .assert_ok()
            .assert_see("Hello, taylor@example.com");
    }

    let remembered = log_in(&app, "secret-password", true).await;
    app.get("/hybrid")
        .cookie("remember_web", remembered.cookie("remember_web").unwrap())
        .await
        .assert_ok()
        .assert_see("Hello, taylor@example.com");

    app.get("/hybrid")
        .with_cookies_from(&session)
        .header("authorization", "Bearer abigail@example.com")
        .await
        .assert_ok()
        .assert_see("Hello, abigail@example.com");

    app.get("/hybrid")
        .with_cookies_from(&session)
        .header("authorization", "Bearer nobody@example.com")
        .await
        .assert_ok()
        .assert_see("Hello, taylor@example.com");

    app.get("/hybrid")
        .acting_as(&taylor)
        .await
        .assert_ok()
        .assert_see("Hello, taylor@example.com");
}

#[tokio::test]
async fn or_session_fails_when_the_request_guard_authenticates_a_different_user_type() {
    let users = Arc::new(Users::default());
    let app = configure(&users)
        .with_services(|app| {
            app.instance(MemberTokens);
        })
        .with_routing(|routing, _| {
            routing.web(|route| {
                route
                    .get("/member-only", async || "secret")
                    .middleware(Authenticate::via::<MemberTokens>().or_session());
            });
        })
        .create();
    users.add("taylor@example.com", None);

    let session = app.post("/sessions/taylor@example.com").await;
    app.get("/member-only")
        .with_cookies_from(&session)
        .await
        .assert_internal_server_error()
        .assert_see("no session guard logs in");
}

#[tokio::test]
async fn request_guard_chains_fallbacks_with_or_and_optional() {
    let users = Arc::new(Users::default());
    let header_calls = Arc::new(AtomicUsize::new(0));
    let calls = Arc::clone(&header_calls);
    let app = configure(&users)
        .with_services(move |app| {
            app.singleton(move |app| {
                let calls = Arc::clone(&calls);
                async move {
                    Ok(HeaderEmailTokens {
                        users: app.resolve::<Users>().await?,
                        calls,
                    })
                }
            });
            app.instance(FailingTokens);
        })
        .with_routing(|routing, _| {
            routing.api(|route| {
                route
                    .get("/or", me)
                    .middleware(Authenticate::via::<EmailTokens>().or::<HeaderEmailTokens>());
                route
                    .get("/or-optional", maybe_me)
                    .middleware(Authenticate::via::<EmailTokens>().or::<HeaderEmailTokens>().optional());
                route
                    .get("/or-error", me)
                    .middleware(Authenticate::via::<FailingTokens>().or::<HeaderEmailTokens>());
                route
                    .get("/chained-middleware", me)
                    .middleware(Authenticate::via::<EmailTokens>().optional())
                    .middleware(Authenticate::via::<HeaderEmailTokens>());
                route
                    .get("/chained-optional", maybe_me)
                    .middleware(Authenticate::via::<EmailTokens>())
                    .middleware(Authenticate::via::<HeaderEmailTokens>().optional());
            });
            routing.web(|route| {
                route.get("/web-or-session", me).middleware(
                    Authenticate::via::<EmailTokens>()
                        .or::<HeaderEmailTokens>()
                        .or_session(),
                );
                route
                    .get("/web-chained-or-session", me)
                    .middleware(Authenticate::via::<EmailTokens>().optional())
                    .middleware(Authenticate::via::<HeaderEmailTokens>().or_session());
            });
        })
        .create();
    users.add("taylor@example.com", None);
    users.add("abigail@example.com", None);
    let taylor = users.get("taylor@example.com");

    let debug = format!(
        "{:?}",
        Authenticate::via::<EmailTokens>()
            .or::<HeaderEmailTokens>()
            .or_session()
    );
    assert!(
        debug.contains("EmailTokens") && debug.contains("HeaderEmailTokens"),
        "{debug}"
    );

    app.get("/api/or").await.assert_unauthorized();
    header_calls.store(0, Ordering::SeqCst);
    app.get("/api/or")
        .header("authorization", "Bearer taylor@example.com")
        .header("x-api-email", "abigail@example.com")
        .await
        .assert_ok()
        .assert_see("Hello, taylor@example.com");
    assert_eq!(header_calls.load(Ordering::SeqCst), 0, "second guard was skipped");

    app.get("/api/or")
        .header("x-api-email", "abigail@example.com")
        .await
        .assert_ok()
        .assert_see("Hello, abigail@example.com");
    assert_eq!(header_calls.load(Ordering::SeqCst), 1);

    header_calls.store(0, Ordering::SeqCst);
    app.get("/api/or")
        .acting_as(&taylor)
        .await
        .assert_ok()
        .assert_see("Hello, taylor@example.com");
    assert_eq!(header_calls.load(Ordering::SeqCst), 0);

    app.get("/api/or-error")
        .header("x-fail-guard", "1")
        .header("x-api-email", "abigail@example.com")
        .await
        .assert_status(503);
    assert_eq!(header_calls.load(Ordering::SeqCst), 0);

    app.get("/api/or-optional").await.assert_ok().assert_see("guest");
    app.get("/api/or-optional")
        .header("x-api-email", "abigail@example.com")
        .await
        .assert_ok()
        .assert_see("user:abigail@example.com");

    let session = app.post("/sessions/taylor@example.com").await;
    app.get("/web-or-session").await.assert_redirect_to("/login");
    app.get("/web-or-session")
        .with_cookies_from(&session)
        .await
        .assert_ok()
        .assert_see("Hello, taylor@example.com");
    app.get("/web-or-session")
        .header("x-api-email", "abigail@example.com")
        .await
        .assert_ok()
        .assert_see("Hello, abigail@example.com");

    // Nested `Authenticate::via` middleware each enforce their own guard (use `.or()` for fallbacks)...
    app.get("/api/chained-middleware").await.assert_unauthorized();
    app.get("/api/chained-middleware")
        .header("authorization", "Bearer taylor@example.com")
        .await
        .assert_unauthorized();
    app.get("/api/chained-middleware")
        .header("x-api-email", "abigail@example.com")
        .await
        .assert_ok()
        .assert_see("Hello, abigail@example.com");
    app.get("/api/chained-optional")
        .header("authorization", "Bearer taylor@example.com")
        .await
        .assert_ok()
        .assert_see("guest");
    app.get("/api/chained-optional")
        .header("authorization", "Bearer taylor@example.com")
        .header("x-api-email", "abigail@example.com")
        .await
        .assert_ok()
        .assert_see("user:abigail@example.com");
    app.get("/web-chained-or-session")
        .with_cookies_from(&session)
        .await
        .assert_ok()
        .assert_see("Hello, taylor@example.com");
    app.get("/web-chained-or-session")
        .header("authorization", "Bearer abigail@example.com")
        .await
        .assert_redirect_to("/login");
    app.get("/web-chained-or-session")
        .with_cookies_from(&session)
        .header("authorization", "Bearer abigail@example.com")
        .await
        .assert_ok()
        .assert_see("Hello, taylor@example.com");
    app.get("/web-chained-or-session")
        .acting_as(&taylor)
        .await
        .assert_ok()
        .assert_see("Hello, taylor@example.com");
}

#[tokio::test]
async fn optional_request_guard_keeps_session_isolated_unless_or_session_is_chained() {
    let users = Arc::new(Users::default());
    let app = configure(&users)
        .with_routing(|routing, _| {
            routing.web(|route| {
                route
                    .middleware(WarmUserCache)
                    .middleware(Authenticate::via::<EmailTokens>().optional())
                    .group(|route| {
                        route.get("/token-only", maybe_me);
                        route.get("/token-only-authenticated", logged_in);
                        route.get("/token-only-required", me);
                    });

                route
                    .get("/hybrid-optional-a", maybe_me)
                    .middleware(Authenticate::via::<EmailTokens>().or_session().optional());
                route
                    .get("/hybrid-optional-b", maybe_me)
                    .middleware(Authenticate::via::<EmailTokens>().optional().or_session());

                route
                    .middleware(Authenticate::via::<EmailTokens>().or_session().optional())
                    .group(|route| {
                        route.get("/group-public", maybe_me);
                        route.get("/group-private", me).middleware(Authenticate);
                    });
            });
        })
        .create();
    users.add("taylor@example.com", None);
    users.add("abigail@example.com", None);

    let session = app.post("/sessions/taylor@example.com").await;

    // WarmUserCache already loaded the session user, but the optional guard must ignore it...
    app.get("/token-only")
        .with_cookies_from(&session)
        .await
        .assert_ok()
        .assert_see("guest");
    app.get("/token-only-authenticated")
        .with_cookies_from(&session)
        .await
        .assert_ok()
        .assert_see("false");
    app.get("/token-only-required")
        .with_cookies_from(&session)
        .await
        .assert_redirect_to("/login");
    app.get("/token-only")
        .with_cookies_from(&session)
        .header("authorization", "Bearer abigail@example.com")
        .await
        .assert_ok()
        .assert_see("user:abigail@example.com");

    for path in ["/hybrid-optional-a", "/hybrid-optional-b", "/group-public"] {
        app.get(path).await.assert_ok().assert_see("guest");
        app.get(path)
            .with_cookies_from(&session)
            .await
            .assert_ok()
            .assert_see("user:taylor@example.com");
        app.get(path)
            .with_cookies_from(&session)
            .header("authorization", "Bearer abigail@example.com")
            .await
            .assert_ok()
            .assert_see("user:abigail@example.com");
    }

    app.get("/group-private").await.assert_redirect_to("/login");
    app.get("/group-private")
        .with_cookies_from(&session)
        .await
        .assert_ok()
        .assert_see("Hello, taylor@example.com");
    app.get("/group-private")
        .header("authorization", "Bearer abigail@example.com")
        .await
        .assert_ok()
        .assert_see("Hello, abigail@example.com");
}

#[tokio::test]
async fn optional_request_guard_works_without_a_session_guard_and_integrates_with_validation_and_throttling() {
    #[laravel::input]
    #[validate(authenticated)]
    struct AuthenticatedOnly {
        #[validate(required)]
        name: String,
    }

    async fn confirm_password(Valid(form): Valid<UpdatePassword>) -> NoContent {
        let _ = form;
        NoContent
    }

    async fn create_item(Valid(form): Valid<AuthenticatedOnly>) -> String {
        form.name
    }

    let users = Arc::new(Users::default());
    let shared = Arc::clone(&users);
    let app = Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_services(move |app| {
            app.instance_as(shared);
            app.singleton(|app| async move {
                Ok(EmailTokens {
                    users: app.resolve::<Users>().await?,
                })
            });
        })
        .with_routing(|routing, _| {
            routing.api(|route| {
                route.post("/unprotected-password", confirm_password);
                route
                    .middleware(Authenticate::via::<EmailTokens>().optional())
                    .group(|route| {
                        route.get("/optional", maybe_me);
                        route.get("/optional-extracted", greeting);
                        route.get("/required", me);
                        route.get("/logged-in", logged_in);
                        route.post("/password", confirm_password);
                        route.post("/items", create_item);
                        route.post("/logout", api_logout);
                        route
                            .get("/limited", maybe_me)
                            .middleware(laravel::http::middleware::Throttle::per_minute(1));
                    });
            });
        })
        .create();
    let password = app.scope(async || hash::make("secret-password").await).await.unwrap();
    users.add("taylor@example.com", Some(password));

    app.get("/api/optional").await.assert_ok().assert_see("guest");
    app.get("/api/optional")
        .header("authorization", "Bearer taylor@example.com")
        .await
        .assert_ok()
        .assert_see("user:taylor@example.com");
    app.get("/api/optional-extracted")
        .await
        .assert_ok()
        .assert_see("Hello, guest");
    app.get("/api/optional-extracted")
        .header("authorization", "Bearer taylor@example.com")
        .await
        .assert_ok()
        .assert_see("Hello, taylor@example.com");
    app.get("/api/required").await.assert_unauthorized();
    app.get("/api/required")
        .header("authorization", "Bearer taylor@example.com")
        .await
        .assert_ok()
        .assert_see("Hello, taylor@example.com");
    app.get("/api/logged-in").await.assert_ok().assert_see("false");
    app.get("/api/logged-in")
        .header("authorization", "Bearer taylor@example.com")
        .await
        .assert_ok()
        .assert_see("true");

    app.post("/api/unprotected-password")
        .json(json!({ "current_password": "secret-password", "password": "new-password" }))
        .await
        .assert_internal_server_error()
        .assert_see("no session guard");
    app.post("/api/password")
        .json(json!({ "current_password": "secret-password", "password": "new-password" }))
        .await
        .assert_status(422)
        .assert_invalid_messages(&[("current_password", "The password is incorrect.")]);
    app.post("/api/password")
        .header("authorization", "Bearer taylor@example.com")
        .json(json!({ "current_password": "secret-password", "password": "new-password" }))
        .await
        .assert_no_content();
    app.post("/api/items")
        .json(json!({ "name": "widget" }))
        .await
        .assert_unauthorized();
    app.post("/api/items")
        .header("authorization", "Bearer taylor@example.com")
        .json(json!({ "name": "widget" }))
        .await
        .assert_ok()
        .assert_see("widget");

    app.post("/api/logout")
        .await
        .assert_internal_server_error()
        .assert_see("needs a session guard");

    app.get("/api/limited").await.assert_ok().assert_see("guest");
    app.get("/api/limited").await.assert_status(429);
    app.get("/api/limited")
        .header("authorization", "Bearer taylor@example.com")
        .await
        .assert_ok()
        .assert_see("user:taylor@example.com");
    app.get("/api/limited")
        .header("authorization", "Bearer taylor@example.com")
        .await
        .assert_status(429);
}

#[tokio::test]
async fn validate_works_on_stateless_routes() {
    async fn api_user(auth: Auth<User>) -> laravel::Result<String> {
        Ok(auth.user().await?.map_or_else(|| "guest".to_owned(), |user| user.email))
    }

    let users = Arc::new(Users::default());
    let app = configure(&users)
        .with_routing(|routing, _| {
            routing.api(|route| {
                route.post("/validate", validate_credentials);
                route.post("/login", login);
                route.get("/user", api_user);
                route
                    .post("/guarded-validate", validate_credentials)
                    .middleware(Authenticate::via::<EmailTokens>());
            });
        })
        .create();
    let secret = laravel::str::random(24);
    let password = app.scope(async || hash::make(&secret).await).await.unwrap();
    users.add("taylor@example.com", Some(password));

    app.post("/api/validate")
        .json(json!({ "email": "taylor@example.com", "password": &secret }))
        .await
        .assert_ok()
        .assert_see("true");
    app.post("/api/validate")
        .json(json!({ "email": "taylor@example.com", "password": "wrong-password" }))
        .await
        .assert_ok()
        .assert_see("false");

    app.post("/api/guarded-validate")
        .header("authorization", "Bearer taylor@example.com")
        .json(json!({ "email": "taylor@example.com", "password": &secret }))
        .await
        .assert_ok()
        .assert_see("true");

    app.get("/api/user")
        .await
        .assert_internal_server_error()
        .assert_see("this route has no request guard and no session");
    app.post("/api/login")
        .json(json!({ "email": "taylor@example.com", "password": &secret }))
        .await
        .assert_internal_server_error()
        .assert_see("`Auth::attempt` needs a session");
}

#[tokio::test]
async fn logging_out_other_devices_needs_the_current_password() {
    let (app, users, password) = with_generated_password().await;
    let laptop = log_in(&app, &password, true).await;
    let phone = log_in(&app, &password, false).await;
    let before = users.get("taylor@example.com").password;

    app.scope(async || {
        let events = laravel::event::fake()
            .only::<events::OtherDevicesLoggedOut<User>>()
            .only::<events::PasswordUpdated<User>>();

        app.post("/logout-other-devices")
            .with_cookies_from(&laptop)
            .form(json!({ "password": "wrong-password" }))
            .await
            .assert_invalid_messages(&[("password", "The provided password is incorrect.")]);
        assert_eq!(users.get("taylor@example.com").password, before);
        app.get("/dashboard").with_cookies_from(&phone).await.assert_ok();

        let response = app
            .post("/logout-other-devices")
            .with_cookies_from(&laptop)
            .form(json!({ "password": password }))
            .await;
        response.assert_session_missing("errors");

        app.get("/dashboard").with_cookies_from(&response).await.assert_ok();
        app.get("/dashboard")
            .with_cookies_from(&phone)
            .await
            .assert_redirect_to("http://localhost/login");
        events.assert_dispatched_times::<events::OtherDevicesLoggedOut<User>>(1);
        events.assert_not_dispatched::<events::PasswordUpdated<User>>();
    })
    .await;

    // The password is the same, so it still logs in...
    log_in(&app, &password, false)
        .await
        .assert_redirect_to("http://localhost/dashboard");
}

#[tokio::test]
async fn sensitive_pages_ask_for_the_password_again_and_come_back() {
    let (app, _) = with_taylor().await;
    app.freeze_time();
    app.get("/security").await.assert_redirect_to("http://localhost/login");
    let session = app.post("/sessions/taylor@example.com").await;

    let asked = app.get("/security?tab=devices").with_cookies_from(&session).await;
    asked.assert_redirect_to("http://localhost/confirm-password");
    app.get("/security")
        .with_cookies_from(&session)
        .header("accept", "application/json")
        .await
        .assert_status(423)
        .assert_see("Password confirmation required.");

    app.post("/confirm-password")
        .with_cookies_from(&asked)
        .form(json!({ "password": "wrong-password" }))
        .await
        .assert_invalid_messages(&[("password", "The provided password is incorrect.")]);
    let confirmed = app
        .post("/confirm-password")
        .with_cookies_from(&asked)
        .form(json!({ "password": "secret-password" }))
        .await;
    confirmed.assert_redirect_to("http://localhost/security?tab=devices");

    app.get("/security")
        .with_cookies_from(&confirmed)
        .await
        .assert_ok()
        .assert_see("Security for taylor@example.com");
    app.travel(15.minutes());
    app.get("/delete-account")
        .with_cookies_from(&confirmed)
        .await
        .assert_redirect_to("http://localhost/confirm-password");
    app.get("/security").with_cookies_from(&confirmed).await.assert_ok();

    // A visit keeps the session alive, and the confirmation lasts three hours from when it was made...
    app.travel(100.minutes());
    let visited = app.get("/security").with_cookies_from(&confirmed).await;
    visited.assert_ok();
    app.travel(66.minutes());
    app.get("/security")
        .with_cookies_from(&visited)
        .await
        .assert_redirect_to("http://localhost/confirm-password");
}

#[tokio::test]
async fn confirming_a_blocked_write_returns_to_the_form_on_this_site() {
    let (app, _) = with_taylor().await;
    for (referer, expected) in [
        ("http://localhost/security?tab=devices", "/security?tab=devices"),
        ("https://example.org/security", "/dashboard"),
    ] {
        let session = app.post("/sessions/taylor@example.com").await;
        let asked = app
            .post("/security/update")
            .with_cookies_from(&session)
            .header("referer", referer)
            .await;
        asked.assert_redirect_to("/confirm-password");

        app.post("/confirm-password")
            .with_cookies_from(&asked)
            .form(json!({ "password": "secret-password" }))
            .await
            .assert_redirect_to(expected);
    }
}

#[tokio::test]
async fn logging_in_again_forgets_the_confirmed_password() {
    let (app, _) = with_taylor().await;
    let session = app.post("/sessions/taylor@example.com").await;
    let confirmed = app
        .post("/confirm-password")
        .with_cookies_from(&session)
        .form(json!({ "password": "secret-password" }))
        .await;
    app.get("/security").with_cookies_from(&confirmed).await.assert_ok();

    let again = app
        .post("/login")
        .with_cookies_from(&confirmed)
        .form(json!({ "email": "taylor@example.com", "password": "secret-password" }))
        .await;

    app.get("/security")
        .with_cookies_from(&again)
        .await
        .assert_redirect_to("http://localhost/confirm-password");
}

#[tokio::test]
async fn tests_may_send_requests_with_a_confirmed_password() {
    let (app, users) = with_taylor().await;
    let taylor = users.get("taylor@example.com");

    app.get("/security")
        .acting_as(&taylor)
        .password_confirmed()
        .await
        .assert_ok();
    app.get("/security")
        .acting_as(&taylor)
        .await
        .assert_redirect_to("http://localhost/confirm-password");
}
