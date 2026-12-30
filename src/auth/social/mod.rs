//! Social login, which lets users log in with their Google, GitHub, or Microsoft account, or with
//! any OAuth 2.0 provider that the application adds with [`Drivers::extend`].
//!
//! Many users would rather sign in with an account they already have than make a new password.
//! This module sends them to the provider and returns their verified profile, and the
//! [social login guide](https://github.com/laravel/rust-framework/blob/0.x/docs/social-login.md)
//! shows how to find or create the matching user.
//!
//! Set a provider's client ID and secret, as [`config::social`](crate::config::social) describes.
//! Then add two routes in the `web` group, which keeps the login's state in the session. The
//! first route sends the user to the provider, and the second receives the user back with their
//! profile:
//!
//! ```no_run
//! use laravel::auth::social::{self, Provider};
//! use laravel::http::Redirect;
//! use laravel::routing::Params;
//!
//! pub async fn redirect(Params(provider): Params<Provider>) -> laravel::Result<Redirect> {
//!     social::redirect(provider)
//! }
//!
//! pub async fn callback(Params(provider): Params<Provider>) -> laravel::Result<Redirect> {
//!     let profile = social::user(provider).await?;
//!     // Find or create the user by `profile.provider` and `profile.id`, then log them in.
//!     Ok(Redirect::to("/dashboard"))
//! }
//! ```
//!
//! The callback's route is `/auth/{provider}/callback` unless the provider's `*_REDIRECT_URI`
//! names another URI. In tests, [`fake`] replaces the providers.

mod drivers;
mod fake;
mod providers;

use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt;
use std::sync::LazyLock;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use url::Url;

pub(crate) use self::drivers::Registered;
use self::drivers::Registration;
pub use self::drivers::{Driver, Drivers, Profile, Tokens};
pub(crate) use self::fake::Fakes;
pub use self::fake::{FakeUser, SocialFake, fake};
use crate::config::social::{Credentials, Social};
use crate::context::{Context, Internals};
use crate::http::Redirect;
use crate::http::client::Client;
use crate::session::{Session, SessionInternals as _};
use crate::time::Timestamp;

static CLIENT: LazyLock<Client> = LazyLock::new(Client::for_provider);

/// The parameters social login sets on the authorization URL itself.
const RESERVED: [&str; 7] = [
    "client_id",
    "redirect_uri",
    "response_type",
    "scope",
    "state",
    "code_challenge",
    "code_challenge_method",
];

/// The name of a provider that users can log in with, such as `google` or `gitlab`.
///
/// Laravel registers [`GOOGLE`](Self::GOOGLE), [`GITHUB`](Self::GITHUB), and
/// [`MICROSOFT`](Self::MICROSOFT), and an application adds others with
/// [`Drivers::extend`]. As a route parameter, a provider parses from any name, and
/// [`redirect`] and [`user`] respond with a `404` for a name that no provider is registered
/// under. In a model, a provider is stored as its name.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Provider(Cow<'static, str>);

impl Provider {
    /// Google accounts, through OpenID Connect.
    pub const GOOGLE: Self = Self(Cow::Borrowed("google"));
    /// GitHub accounts, through OAuth.
    pub const GITHUB: Self = Self(Cow::Borrowed("github"));
    /// Microsoft work, school, and personal accounts, through OpenID Connect.
    pub const MICROSOFT: Self = Self(Cow::Borrowed("microsoft"));

    /// A provider by name, such as `gitlab`.
    pub fn new(name: impl Into<Cow<'static, str>>) -> Self {
        Self(name.into())
    }

    /// The provider's name.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<&'static str> for Provider {
    fn from(name: &'static str) -> Self {
        Self::new(name)
    }
}

impl From<String> for Provider {
    fn from(name: String) -> Self {
        Self::new(name)
    }
}

impl From<&Provider> for Provider {
    fn from(provider: &Provider) -> Self {
        provider.clone()
    }
}

impl PartialEq<str> for Provider {
    fn eq(&self, other: &str) -> bool {
        self.as_str() == other
    }
}

impl PartialEq<&str> for Provider {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

impl fmt::Display for Provider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(feature = "database")]
mod database {
    use std::borrow::Cow;

    use super::Provider;
    use crate::db::{Decode, JsonElement, Nullable, Row, Value};

    impl JsonElement for Provider {}

    impl Nullable for Provider {
        fn null() -> Value<'static> {
            Value::Text(None)
        }
    }

    impl From<Provider> for Value<'_> {
        fn from(provider: Provider) -> Self {
            Self::Text(Some(provider.0))
        }
    }

    impl<'a> From<&'a Provider> for Value<'a> {
        fn from(provider: &'a Provider) -> Self {
            Self::Text(Some(Cow::Borrowed(provider.as_str())))
        }
    }

    impl<'a> From<&&'a Provider> for Value<'a> {
        fn from(provider: &&'a Provider) -> Self {
            (*provider).into()
        }
    }

    impl Decode for Provider {
        fn decode(row: &Row, index: usize) -> crate::Result<Self> {
            String::decode(row, index).map(Self::from)
        }
    }
}

/// The profile of a user who logged in with a provider.
#[derive(Debug, Clone)]
pub struct User {
    /// The provider the user logged in with.
    pub provider: Provider,
    /// The user's ID at the provider, which never changes. Look users up by this ID together
    /// with `provider`.
    pub id: String,
    /// The user's full name.
    pub name: Option<String>,
    /// The user's handle, such as a GitHub login.
    pub nickname: Option<String>,
    /// The user's email address.
    pub email: Option<Email>,
    /// The URL of the user's avatar.
    pub avatar: Option<String>,
    /// The access token, for calling the provider's API as the user.
    pub token: Token,
    /// The profile exactly as the provider sent it: the ID token's claims for Google and
    /// Microsoft, the `/user` response for GitHub, or what a [`Driver`] put in
    /// [`Profile::raw`].
    pub raw: serde_json::Value,
}

impl User {
    /// The user's email address, or `None` unless the provider verified that the user owns it.
    /// Match existing accounts by this address, never by an unverified one.
    pub fn verified_email(&self) -> Option<&str> {
        self.email
            .as_ref()
            .filter(|email| email.verified)
            .map(|email| email.address.as_str())
    }
}

/// An email address, and whether the provider verified that the user owns it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Email {
    /// The address.
    pub address: String,
    /// Whether the provider verified the address.
    pub verified: bool,
}

/// The tokens that the provider issued. Debug output never includes them, but serialized output
/// does, so [encrypt](crate::crypt::encrypt) a token before you store it.
#[derive(Clone, Serialize, Deserialize)]
pub struct Token {
    /// The access token.
    pub access: String,
    /// The refresh token, when the provider issued one.
    pub refresh: Option<String>,
    /// When the access token expires, if the provider said.
    pub expires_at: Option<Timestamp>,
    /// The scopes the provider granted.
    pub scopes: Vec<String>,
}

#[cfg(feature = "database")]
impl crate::crypt::Encryptable for Token {
    fn __encrypt(&self, encrypter: &crate::crypt::Encrypter) -> crate::Result<String> {
        crate::crypt::__encrypt_json(self, encrypter)
    }

    fn __decrypt(payload: &str, encrypter: &crate::crypt::Encrypter) -> crate::Result<(Self, bool)> {
        crate::crypt::__decrypt_json(payload, encrypter)
    }

    fn __same(&self, other: &Self) -> bool {
        crate::crypt::__same_json(self, other)
    }
}

impl fmt::Debug for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Token")
            .field("access", &"[redacted]")
            .field("refresh", &self.refresh.as_ref().map(|_| "[redacted]"))
            .field("expires_at", &self.expires_at)
            .field("scopes", &self.scopes)
            .finish()
    }
}

/// Why a social login failed. When returned with `?`, each variant responds with its own status.
#[derive(Debug, thiserror::Error, crate::errors::Status)]
pub enum Error {
    /// The provider's client ID or secret isn't set. The response is a `404` that says only "Not
    /// Found", so visitors don't learn how the application is configured. A warning in the log
    /// names the variables to set.
    #[error("Not Found")]
    #[status(404)]
    NotConfigured(Provider),
    /// No provider is registered under the name, such as a mistyped `{provider}` in the URL. The
    /// response is a `404`.
    #[error("Not Found")]
    #[status(404)]
    UnknownProvider(Provider),
    /// The user cancelled the login at the provider. The response is a `403`.
    #[error("The login was cancelled.")]
    #[status(403)]
    Denied,
    /// The callback doesn't belong to a login that this session started. Its state doesn't
    /// match, the login already finished, or the provider sent no code. The response is a `403`.
    #[error("The login has expired. Please try again.")]
    #[status(403)]
    InvalidState,
    /// The provider reported an error or sent a response that can't be trusted. The response is
    /// a `502`.
    #[error("{0}")]
    #[status(502)]
    Provider(String),
}

/// Sends the user to the provider to log in, with the provider's default scopes. For an Inertia
/// visit, such as one from a `<Link>`, it responds with a `409` and `X-Inertia-Location`, so that
/// the browser goes to the provider with a full page load.
///
/// # Errors
///
/// Fails with [`Error::UnknownProvider`] when no provider is registered under the name,
/// [`Error::NotConfigured`] when the provider's credentials aren't set, and with a server error
/// when the request has no session. Only routes in the `web` group start a session.
///
/// # Panics
///
/// Panics outside an application context.
#[track_caller]
pub fn redirect(provider: impl Into<Provider>) -> crate::Result<Redirect> {
    self::provider(provider).redirect()
}

/// Starts a redirect to the provider with more scopes or authorization parameters.
///
/// ```no_run
/// use laravel::auth::social::{self, Provider};
///
/// # fn example() -> laravel::Result<()> {
/// social::provider(Provider::GITHUB)
///     .scopes(["repo"])
///     .with([("allow_signup", "false")])
///     .redirect()?;
/// # Ok(()) }
/// ```
pub fn provider(provider: impl Into<Provider>) -> PendingRedirect {
    PendingRedirect {
        provider: provider.into(),
        client: None,
        scopes: Vec::new(),
        parameters: Vec::new(),
    }
}

/// A pending login with a provider, with its client, scopes, and parameters. [`provider`]
/// returns one.
#[derive(Debug, Clone)]
#[must_use = "a pending redirect does nothing until `redirect()` or `user()` runs it"]
pub struct PendingRedirect {
    provider: Provider,
    client: Option<Credentials>,
    scopes: Vec<String>,
    parameters: Vec<(String, String)>,
}

impl PendingRedirect {
    /// Logs in with this OAuth client instead of the one configured for the provider. Its
    /// `redirect` is the callback URL, or `/auth/{provider}/callback` when it's `None`.
    ///
    /// Use it when each login chooses its client, such as a client that each tenant stores in
    /// the database. Pass the same client to the callback's [`user`](Self::user), which needs the
    /// secret to exchange the code:
    ///
    /// ```no_run
    /// use laravel::auth::social::{self, Provider};
    /// use laravel::config::social::Credentials;
    ///
    /// # async fn example() -> laravel::Result<()> {
    /// let client = Credentials {
    ///     client_id: "tenant-id".into(),
    ///     client_secret: "tenant-secret".into(),
    ///     redirect: Some("/login/callback?tenant=acme".into()),
    /// };
    ///
    /// // The redirect route:
    /// social::provider(Provider::GOOGLE).client(client.clone()).redirect()?;
    ///
    /// // The callback route:
    /// let user = social::provider(Provider::GOOGLE).client(client).user().await?;
    /// # Ok(()) }
    /// ```
    pub fn client(mut self, client: Credentials) -> Self {
        self.client = Some(client);
        self
    }

    /// Asks for these scopes in addition to the provider's defaults.
    pub fn scopes<S: Into<String>>(mut self, scopes: impl IntoIterator<Item = S>) -> Self {
        self.scopes.extend(scopes.into_iter().map(Into::into));
        self
    }

    /// Adds parameters to the authorization URL, such as `prompt` or `login_hint`.
    ///
    /// # Panics
    ///
    /// Panics when social login sets a parameter itself: `client_id`, `redirect_uri`,
    /// `response_type`, `scope`, `state`, `code_challenge`, or `code_challenge_method`.
    #[track_caller]
    pub fn with<K: Into<String>, V: Into<String>>(mut self, parameters: impl IntoIterator<Item = (K, V)>) -> Self {
        for (name, value) in parameters {
            let name = name.into();
            assert!(
                !RESERVED.contains(&name.as_str()),
                "social login sets the `{name}` parameter itself"
            );

            self.parameters.push((name, value.into()));
        }

        self
    }

    /// Sends the user to the provider to log in.
    ///
    /// # Errors
    ///
    /// Fails when [`redirect`] would fail.
    ///
    /// # Panics
    ///
    /// Panics outside an application context.
    #[track_caller]
    pub fn redirect(self) -> crate::Result<Redirect> {
        let context = Context::expect("laravel::auth::social::redirect()");
        let registration = context.part::<Registered>().get(&self.provider)?;

        if let Some(fake) = Fakes::of(&context).active() {
            let url = format!("https://social.fake/{}/authorize", self.provider);
            fake.record_redirect(self.provider);
            return Ok(leave_for(&context, url));
        }

        let credentials = self.credentials(&context, &registration.label)?;
        let session = Session::of(&context).ok_or_else(|| {
            crate::error::fail("social login needs a session: use it in routes of the `web` group, which start one")
        })?;
        let login = PendingLogin {
            state: crate::str::random(40),
            verifier: crate::str::random(64),
            callback_url: callback_url(&self.provider, credentials),
        };
        let url = self.authorize_url(registration, credentials, &login)?;

        session.put(&session_key(&self.provider), &login);
        Ok(leave_for(&context, url))
    }

    /// Returns the profile of the user that the provider sent back, on the callback route. Scopes
    /// and parameters don't apply to the callback.
    ///
    /// # Errors
    ///
    /// Fails when [`user`](fn@user) would fail.
    ///
    /// # Panics
    ///
    /// Panics when [`user`](fn@user) would panic.
    pub async fn user(self) -> Result<User, Error> {
        let context = Context::expect("laravel::auth::social::user()");
        let registration = context.part::<Registered>().get(&self.provider)?;

        if let Some(fake) = Fakes::of(&context).active() {
            return fake.user(&self.provider);
        }

        let Registration { label, driver } = registration;
        let credentials = self.credentials(&context, label)?;
        let (login, code) = callback(&context, &self.provider, label)?;

        let response = exchange(registration, credentials, &login, &code).await?;
        let tokens = Tokens {
            label,
            client_id: &credentials.client_id,
            response: &response,
        };
        let profile = driver.user(&tokens).await?;
        if profile.id.is_empty() {
            return Err(Error::Provider(format!("{label}'s profile has no ID")));
        }

        Ok(User {
            provider: self.provider,
            id: profile.id,
            name: profile.name,
            nickname: profile.nickname,
            email: profile.email,
            avatar: profile.avatar,
            token: response.into_token(),
            raw: profile.raw,
        })
    }

    fn credentials<'a>(&'a self, context: &'a Context, label: &str) -> Result<&'a Credentials, Error> {
        if let Some(client) = &self.client {
            return Ok(client);
        }

        let name = self.provider.as_str();
        context.config().social.client(name).ok_or_else(|| {
            let prefix = Social::env_prefix(name);
            tracing::warn!("set {prefix}_CLIENT_ID and {prefix}_CLIENT_SECRET to log in with {label}");

            Error::NotConfigured(self.provider.clone())
        })
    }

    /// The provider's authorization URL for the login, with the driver's scopes and then these.
    fn authorize_url(
        &self,
        Registration { label, driver }: &Registration,
        credentials: &Credentials,
        login: &PendingLogin,
    ) -> Result<String, Error> {
        let mut scopes: Vec<&str> = driver.scopes().to_vec();
        for scope in &self.scopes {
            if !scopes.contains(&scope.as_str()) {
                scopes.push(scope);
            }
        }
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(login.verifier.as_bytes()));

        let mut url = Url::parse(&driver.authorize_url())
            .map_err(|error| Error::Provider(format!("{label}'s authorization URL is invalid: {error}")))?;
        url.query_pairs_mut()
            .append_pair("client_id", &credentials.client_id)
            .append_pair("redirect_uri", &login.callback_url)
            .append_pair("response_type", "code")
            .append_pair("scope", &scopes.join(" "))
            .append_pair("state", &login.state)
            .append_pair("code_challenge", &challenge)
            .append_pair("code_challenge_method", "S256")
            .extend_pairs(&self.parameters);

        Ok(url.into())
    }
}

/// A redirect to the provider. An Inertia visit fetches responses in the background and can't
/// follow a redirect to another site, so it gets a `409` with `X-Inertia-Location` instead.
/// Inertia's client answers that response with a full page load.
fn leave_for(context: &Context, url: String) -> Redirect {
    if context.request().is_some_and(|request| request.is_inertia_visit()) {
        return Redirect::to(url.clone())
            .status(409)
            .with_header("x-inertia-location", url);
    }

    Redirect::to(url)
}

/// Returns the profile of the user that the provider sent back, on the callback route. Each
/// login's callback works once.
///
/// # Errors
///
/// Fails with [`Error::Denied`] when the user cancelled, [`Error::InvalidState`] when the
/// callback doesn't match a login that this session started, [`Error::UnknownProvider`] when no
/// provider is registered under the name, [`Error::NotConfigured`] when the provider's
/// credentials aren't set, and [`Error::Provider`] when the provider reports an error or its
/// response fails verification.
///
/// # Panics
///
/// Panics outside an application context, or when the request has no session. Only routes in
/// the `web` group start a session.
pub async fn user(provider: impl Into<Provider>) -> Result<User, Error> {
    self::provider(provider).user().await
}

/// Checks the callback's query against the session's pending login, which it pulls so each state
/// works once, and returns the login with the callback's code.
fn callback(context: &Context, provider: &Provider, label: &str) -> Result<(PendingLogin, String), Error> {
    let Some(session) = Session::of(context) else {
        panic!("social login needs a session: use it in routes of the `web` group, which start one");
    };
    let login: Option<PendingLogin> = session.pull(&session_key(provider));
    let mut query: HashMap<String, String> = context.request().map_or_else(HashMap::new, |request| {
        url::form_urlencoded::parse(request.query().as_bytes())
            .into_owned()
            .collect()
    });

    if let Some(error) = query.get("error") {
        if error == "access_denied" {
            return Err(Error::Denied);
        }
        let description = query
            .get("error_description")
            .map(|description| format!(": {description}"))
            .unwrap_or_default();
        return Err(Error::Provider(format!(
            "{label} returned `{error}` to the callback{description}"
        )));
    }

    let login = login
        .filter(|login| {
            query
                .get("state")
                .is_some_and(|state| bool::from(state.as_bytes().ct_eq(login.state.as_bytes())))
        })
        .ok_or(Error::InvalidState)?;
    let code = query.remove("code").ok_or(Error::InvalidState)?;

    Ok((login, code))
}

/// Exchanges the callback's code for the provider's tokens.
async fn exchange(
    Registration { label, driver }: &Registration,
    credentials: &Credentials,
    login: &PendingLogin,
    code: &str,
) -> Result<TokenResponse, Error> {
    let response = CLIENT
        .post(driver.token_url())
        .accept_json()
        .form([
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", &login.callback_url),
            ("client_id", &credentials.client_id),
            ("client_secret", &credentials.client_secret),
            ("code_verifier", &login.verifier),
        ])
        .send()
        .await
        .map_err(|error| Error::Provider(format!("couldn't reach {label}'s token endpoint: {error}")))?;

    let body: serde_json::Value = response.json().unwrap_or_default();
    if let Some(error) = body.get("error").and_then(serde_json::Value::as_str) {
        let description = body
            .get("error_description")
            .and_then(serde_json::Value::as_str)
            .map(|description| format!(": {description}"))
            .unwrap_or_default();
        return Err(Error::Provider(format!(
            "{label} refused the token exchange with HTTP {} and `{error}`{description}",
            response.status().as_u16(),
        )));
    }
    if !response.successful() {
        return Err(Error::Provider(format!(
            "{label} refused the token exchange with HTTP {}: {}",
            response.status().as_u16(),
            response.text()
        )));
    }

    serde_json::from_value(body)
        .map_err(|error| Error::Provider(format!("{label}'s token response is invalid: {error}")))
}

/// The token endpoint's response.
#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    refresh_token: Option<String>,
    expires_in: Option<i64>,
    scope: Option<String>,
    id_token: Option<String>,
}

impl TokenResponse {
    fn into_token(self) -> Token {
        let expires_at = self.expires_in.and_then(|seconds| {
            crate::now()
                .timestamp()
                .checked_add(jiff::SignedDuration::from_secs(seconds))
                .ok()
        });

        Token {
            access: self.access_token,
            refresh: self.refresh_token,
            expires_at,
            scopes: self
                .scope
                .as_deref()
                .unwrap_or_default()
                .split([' ', ','])
                .filter(|scope| !scope.is_empty())
                .map(str::to_owned)
                .collect(),
        }
    }
}

/// A login waiting for its callback, kept in the session.
#[derive(Serialize, Deserialize)]
struct PendingLogin {
    state: String,
    verifier: String,
    callback_url: String,
}

fn session_key(provider: &Provider) -> String {
    format!("social.{provider}")
}

#[track_caller]
fn callback_url(provider: &Provider, credentials: &Credentials) -> String {
    match &credentials.redirect {
        Some(redirect) => crate::url::to(redirect),
        None => crate::url::to(&format!("/auth/{provider}/callback")),
    }
}
