//! Events for registration, authentication, password resets, and email verification.
//!
//! The events that carry a user are generic over the user type, so a listener names its own:
//!
//! ```
//! # use laravel::auth::Authenticatable;
//! # use laravel::hash::PasswordHash;
//! # #[derive(Clone)] pub struct User { pub email: String }
//! # impl Authenticatable for User {
//! #     type Id = u64;
//! #     fn auth_id(&self) -> u64 { 1 }
//! #     fn auth_password(&self) -> Option<&PasswordHash> { None }
//! #     fn remember_token(&self) -> Option<&str> { None }
//! # }
//! use laravel::Application;
//! use laravel::auth::events::{LoggedIn, LoginFailed};
//! use laravel::event::Event;
//!
//! Application::configure().with_events(|events, _| {
//!     events.listen(|event: Event<LoggedIn<User>>| async move {
//!         tracing::info!(email = %event.user.email, remember = event.remember, "A user logged in");
//!     });
//!     events.listen(|event: Event<LoginFailed<User>>| async move {
//!         tracing::warn!(login = %event.login, "A login failed");
//!     });
//! });
//! ```
//!
//! Authenticating through a `RequestGuard` or setting a user with `TestRequest::acting_as`
//! doesn't fire login events. Queued listeners receive a fresh copy of the user model.
//! For events Laravel dispatches automatically, it reports listener errors and panics without
//! interrupting authentication. This also applies to listeners that run after a transaction commits.

use std::net::IpAddr;

use crate::time::ExactDuration;

/// Dispatch this event in your registration handler after creating the account.
///
/// ```no_run
/// use laravel::auth::events::Registered;
///
/// # async fn registered<U: laravel::auth::Authenticatable>(user: U) -> laravel::Result<()> {
/// laravel::event::dispatch(Registered { user }).await?;
/// # Ok(()) }
/// ```
#[derive(Clone, Debug)]
pub struct Registered<U> {
    /// The newly registered user.
    pub user: U,
}

/// Dispatched when the login limit blocks a password check.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct LoginThrottled {
    /// The login the user entered.
    pub login: String,
    /// The client IP address used to limit attempts.
    pub ip: IpAddr,
    /// How long the user must wait before trying again.
    pub retry_after: ExactDuration,
}

/// Dispatched just before `Auth::attempt` checks the credentials.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct AttemptingLogin {
    /// The login the user entered, such as their email address. The event doesn't hold the
    /// password.
    pub login: String,
    /// Whether the attempt remembers the user with a cookie.
    pub remember: bool,
}

/// Dispatched when `Auth::attempt` or `Auth::validate` accepts the password, before any second factor.
#[derive(Clone, Debug)]
pub struct CredentialsValidated<U> {
    /// The user whose credentials are valid.
    pub user: U,
}

/// Dispatched when `Auth::attempt` fails because the credentials are wrong.
///
/// A listener that does slow work only when `user` is `Some` makes failed logins for existing
/// accounts take longer, which tells an attacker which logins have accounts.
#[derive(Clone, Debug)]
pub struct LoginFailed<U> {
    /// The user that the login belongs to, or `None` when no user has it.
    pub user: Option<U>,
    /// The login the user entered, such as their email address. The event doesn't hold the
    /// password.
    pub login: String,
}

/// Dispatched when a user finishes logging in or a remember cookie logs them back in.
#[derive(Clone, Debug)]
pub struct LoggedIn<U> {
    /// The user who logged in.
    pub user: U,
    /// Whether the user is remembered with a cookie. A login through a remember cookie is `true`.
    pub remember: bool,
}

/// Dispatched when a request loads its user from a session or personal access token, and after
/// a user finishes logging in.
#[derive(Clone, Debug)]
pub struct UserAuthenticated<U> {
    /// The logged-in user.
    pub user: U,
}

/// Dispatched when `Auth::logout` logs a user out.
#[derive(Clone, Debug)]
pub struct LoggedOut<U> {
    /// The user who logged out.
    pub user: U,
}

/// Dispatched when `Auth::logout_current_device` logs a user out of the current device or
/// a change to their credentials invalidates the session.
#[derive(Clone, Debug)]
pub struct CurrentDeviceLoggedOut<U> {
    /// The user who logged out.
    pub user: U,
}

/// Dispatched when `Auth::update_password` or `Auth::logout_other_devices` signs out other devices.
#[derive(Clone, Debug)]
pub struct OtherDevicesLoggedOut<U> {
    /// The user, with their new password hash.
    pub user: U,
}

/// Dispatched after Laravel sends a password reset link or queues the email.
#[derive(Clone, Debug)]
pub struct PasswordResetLinkSent<U> {
    /// The user who requested the link.
    pub user: U,
}

/// Dispatched after a user resets their password with a reset token.
#[derive(Clone, Debug)]
pub struct PasswordReset<U> {
    /// The user with their new password hash.
    pub user: U,
}

/// Dispatched when a user verifies a previously unverified email address.
#[derive(Clone, Debug)]
pub struct EmailVerified<U> {
    /// The user with their verified email address.
    pub user: U,
}

/// Dispatched after `Auth::update_password` changes the user's password.
#[derive(Clone, Debug)]
pub struct PasswordUpdated<U> {
    /// The user, with their new password hash.
    pub user: U,
}

/// Dispatched when a login needs a second factor.
#[derive(Clone, Debug)]
pub struct TwoFactorChallenged<U> {
    /// The user who must enter a code.
    pub user: U,
}

/// Dispatched when a user enters an invalid or previously used code at login.
#[derive(Clone, Debug)]
pub struct TwoFactorFailed<U> {
    /// The challenged user.
    pub user: U,
}

/// Dispatched when the rate limit blocks a code check during login or setup.
#[derive(Clone, Debug)]
pub struct TwoFactorThrottled<U> {
    /// The user who reached the limit.
    pub user: U,
    /// How long the user must wait before trying again.
    pub retry_after: ExactDuration,
}

/// Dispatched when a user confirms their authenticator app.
#[derive(Clone, Debug)]
pub struct TwoFactorEnabled<U> {
    /// The user, with their new credentials.
    pub user: U,
}

/// Dispatched when a user removes their authenticator app.
#[derive(Clone, Debug)]
pub struct TwoFactorDisabled<U> {
    /// The user, without credentials.
    pub user: U,
}

/// Dispatched when a user confirms setup or replaces their recovery codes.
#[derive(Clone, Debug)]
pub struct RecoveryCodesGenerated<U> {
    /// The user, with their new codes.
    pub user: U,
}

/// A user finished a two-factor challenge with a recovery code, which no longer works.
#[derive(Clone, Debug)]
pub struct RecoveryCodeUsed<U> {
    /// The user, without the used code.
    pub user: U,
    /// How many recovery codes the user has left.
    pub remaining: usize,
}
