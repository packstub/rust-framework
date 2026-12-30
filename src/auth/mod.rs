//! Authentication: logging users in and out, and checking what they may do.
//!
//! Most applications let users log in and keep some pages for them alone. This module logs users
//! in with the session, protects routes, resets passwords, verifies email addresses, and checks
//! [policies](crate::auth::policy) before a user acts on a record. The
//! [authentication guide](https://github.com/laravel/rust-framework/blob/0.x/docs/authentication.md)
//! and the [authorization guide](https://github.com/laravel/rust-framework/blob/0.x/docs/authorization.md)
//! walk through each part.
//!
//! Your application tells Laravel how to find its users with a [`UserProvider`], and derives
//! [`Authenticatable`] for its user type. For a [model](crate::model) user, the provider is
//! [`model::Users`](crate::model::Users). Otherwise, implement the trait for a service, such as a
//! `Users` repository. Register the session guard for them in `src/app.rs`:
//!
//! ```no_run
//! # mod app {
//! # use laravel::auth::{Authenticatable, UserProvider};
//! # use laravel::hash::PasswordHash;
//! # #[derive(Clone)] pub struct User;
//! # impl Authenticatable for User {
//! #     type Id = u64;
//! #     fn auth_id(&self) -> u64 { 1 }
//! #     fn auth_password(&self) -> Option<&PasswordHash> { None }
//! #     fn remember_token(&self) -> Option<&str> { None }
//! # }
//! # pub struct Users;
//! # impl UserProvider for Users {
//! #     type User = User;
//! #     async fn find(&self, _: &u64) -> laravel::Result<Option<User>> { Ok(None) }
//! #     async fn find_for_login(&self, _: &str) -> laravel::Result<Option<User>> { Ok(None) }
//! #     async fn update_password(&self, _: &User, _: &PasswordHash) -> laravel::Result<()> { Ok(()) }
//! #     async fn update_remember_token(&self, _: &User, _: &str) -> laravel::Result<()> { Ok(()) }
//! # }
//! # }
//! # use app::*;
//! laravel::Application::configure().with_auth(|auth, _| {
//!     auth.session::<Users>();
//! });
//! ```
//!
//! Mark the handlers of the login page, the password reset page, and the home page of logged-in
//! users with [`#[laravel::auth::page(..)]`](macro@page), so authentication knows where to send
//! users.
//!
//! Then take [`Auth`] as a handler argument to log users in and out, and protect routes with the
//! [`Authenticate`] middleware. [`Passwords`] sends password reset links and resets passwords.
//! [`EmailVerification`] sends email verification links and verifies emails, and
//! [`RequireVerifiedEmail`] keeps users who haven't verified their email out of routes.
//! [`has_verified_email`] tells whether a user of a generic type has verified their email.
//!
//! For [API authentication](https://github.com/laravel/rust-framework/blob/0.x/docs/api-authentication.md),
//! enable personal access tokens with `auth.tokens()` or share a browser session with
//! [`MiddlewareConfig::stateful_api`](crate::http::MiddlewareConfig::stateful_api). For custom
//! credentials, implement [`RequestGuard`] and protect routes with [`Authenticate::via`].
//!
//! Listen for [events] when users log in, log out, reset passwords, or verify email addresses.

mod passwords;
pub mod social;
#[cfg(feature = "database")]
pub(crate) mod tokens;
mod verification;

pub(crate) use laravel_http::auth::*;
#[doc(hidden)]
pub use laravel_http::auth::{__Page, __PageKind, __VerifiedUser, __authenticated, __private};
#[doc(inline)]
pub use laravel_http::auth::{
    Ability, Access, Auth, AuthConfig, Authenticatable, Authenticate, AuthenticateVia, Authenticated, Authorizable,
    Decision, MustVerifyEmail, PendingAttempt, PendingLogin, PendingTwoFactor, RedirectIfAuthenticated, RememberToken,
    RequestGuard, RequirePassword, RequireScopes, RequireVerifiedEmail, Scopes, TwoFactor, TwoFactorAuthenticatable,
    TwoFactorCredentials, TwoFactorRequired, TwoFactorUpdate, UserProvider, events, has_verified_email, page, policy,
};

pub use self::passwords::{Passwords, ResetPasswordEmail};
pub use self::verification::{EmailVerification, InvalidVerificationLink, VerificationEmail};

#[cfg(feature = "database")]
#[doc(inline)]
pub use laravel_http::auth::{NewAccessToken, PendingAccessToken, PersonalAccessToken, TokenConfig};

/// Define a migration that creates the `personal_access_tokens` table for users with integer IDs.
///
/// ```ignore
/// laravel::auth::tokens_table!();
/// ```
#[cfg(feature = "database")]
pub use laravel_rust_database_macros::tokens_table;
