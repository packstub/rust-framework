use std::fmt;
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use axum::body::Body;
use axum::extract::FromRequest;
use http::{Method, StatusCode};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use super::{Resumed, Token};
use crate::config::Config;
use crate::context::{Context, Internals};
use crate::error::{Error, Result};
use crate::http::Request;
use crate::routing::table::Destination;
use crate::routing::url::RouteParams;
use crate::routing::{HandlerId, RouteHandler, Router, signed};
use crate::time::Moment;
use crate::time::MomentInternals as _;

const PATH: &str = "/_workflow/resume";
const TOKEN: &str = "workflow_token";
const VALUE: &str = "workflow_value";

/// Build a signed URL that resumes the run that owns `token` with `value`.
///
/// When anyone requests the URL with `GET` or `POST`, Laravel resumes the run as
/// [`resume`](super::resume) does. Put the URL in an email, such as an "Approve" link for a
/// manager.
///
/// ```no_run
/// use laravel::time::ToSpan;
/// use laravel::workflow;
///
/// #[derive(serde::Serialize, serde::Deserialize)]
/// enum Decision {
///     Approved,
///     Rejected,
/// }
///
/// # fn example(token: &str) -> laravel::Result<()> {
/// let approve = workflow::resume_url(token, Decision::Approved)?.expires(3.days());
/// let link = approve.to_string();
/// # Ok(()) }
/// ```
///
/// Laravel signs the URL with the application's key, so a caller can't change its token or value.
/// Building the URL reads nothing and records nothing, so a run that builds it again on a replay
/// changes nothing. Laravel's resume route responds with `202 Accepted`, or with `404 Not Found`
/// when no unfinished run owns the token, so a webhook sender retries. To respond with a page or
/// another response, send the URL to one of your routes with [`respond`](ResumeUrl::respond).
///
/// # Errors
///
/// Returns an error if the value doesn't serialize, or if there's no `APP_KEY` to sign with.
///
/// # Panics
///
/// Panics if called outside an application context.
#[track_caller]
pub fn resume_url<T: Serialize>(token: impl Into<Token<T>>, value: T) -> Result<ResumeUrl> {
    ResumeUrl::new(
        &Context::expect("laravel::workflow::resume_url()"),
        token.into().into(),
        Some(serde_json::to_string(&value)?),
    )
}

/// Build a signed URL that resumes the run that owns `token` with a request's JSON body.
///
/// Use it for a service that calls back when it finishes, such as a payment provider. A request
/// without a body resumes the run with `null`, and a request whose body isn't JSON gets a `400`
/// response.
///
/// ```no_run
/// use laravel::workflow;
///
/// # fn example(run_id: laravel::workflow::RunId) -> laravel::Result<()> {
/// let callback = workflow::webhook_url(format!("scans.{run_id}"))?;
/// # Ok(()) }
/// ```
///
/// The run decodes the body as the type its [`wait_for`](super::Run::wait_for) names, and a body
/// that doesn't decode fails the run. Anyone with the URL can send any body. Either wait for a
/// type that accepts what the service sends, such as `serde_json::Value`, or use
/// [`respond`](ResumeUrl::respond) with a handler whose [`Resume<T>`] rejects other bodies.
///
/// # Errors
///
/// Returns an error if there's no `APP_KEY` to sign with.
///
/// # Panics
///
/// Panics if called outside an application context.
#[track_caller]
pub fn webhook_url(token: impl Into<String>) -> Result<ResumeUrl> {
    ResumeUrl::new(&Context::expect("laravel::workflow::webhook_url()"), token.into(), None)
}

/// A signed URL that resumes a wait, built by [`resume_url`] or [`webhook_url`].
///
/// A `ResumeUrl` displays and serializes as the URL string.
#[derive(Clone)]
#[must_use]
pub struct ResumeUrl {
    config: Arc<Config>,
    origin: String,
    path: String,
    token: String,
    value: Option<String>,
    expires: Option<u64>,
}

impl ResumeUrl {
    /// Fails when the application has no key to sign the URL with.
    fn new(context: &Context, token: String, value: Option<String>) -> Result<Self> {
        let config = Arc::clone(context.config());
        let origin = context.origin().to_owned();
        signed::sign_path(&config.app, &origin, PATH)?;

        Ok(Self {
            config,
            origin,
            path: PATH.to_owned(),
            token,
            value,
            expires: None,
        })
    }

    /// Make the URL stop working at `expiration`.
    ///
    /// `expiration` is a span from now, such as `3.days()`, or the [`Moment`] the URL expires at.
    pub fn expires(mut self, expiration: impl Into<Moment>) -> Self {
        let time = expiration.into().time();
        self.expires = Some(time.duration_since(UNIX_EPOCH).map_or(0, |since| since.as_secs()));
        self
    }

    /// Point the URL at the route that `handler` handles, so the handler's response answers the
    /// request.
    ///
    /// `parameters` are the route's parameters, in the form [`url::route`](crate::url::route) takes
    /// them. The handler takes a [`Resume<T>`] as its last argument, which resumes the run before
    /// the handler runs and gives the handler the value:
    ///
    /// ```no_run
    /// use laravel::workflow::{self, Resume, Resumed};
    ///
    /// # #[derive(serde::Serialize, serde::Deserialize)] enum Decision { Approved }
    /// pub async fn decided(resume: Resume<Decision>) -> &'static str {
    ///     match resume.outcome {
    ///         Resumed::NotFound => "This expense was already decided.",
    ///         _ => "Thanks, the expense is approved.",
    ///     }
    /// }
    ///
    /// # fn example(token: &str) -> laravel::Result<()> {
    /// let approve = workflow::resume_url(token, Decision::Approved)?.respond(decided, ())?;
    /// # Ok(()) }
    /// ```
    ///
    /// The route's middleware run before the run resumes, so with `Authenticate` on the route,
    /// only a signed-in user can resume the run. A handler without a `Resume<T>` doesn't compile:
    ///
    /// ```compile_fail
    /// # fn example() -> laravel::Result<()> {
    /// async fn thanks() -> &'static str { "Thanks" }
    /// let url = laravel::workflow::resume_url("expenses.7.decision", true)?.respond(thanks, ())?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`url::route`](crate::url::route), such as when the handler
    /// handles no route.
    ///
    /// # Panics
    ///
    /// Panics if called outside an application context.
    #[track_caller]
    pub fn respond<H, T>(mut self, handler: H, parameters: impl RouteParams) -> Result<Self>
    where
        H: RouteHandler<T>,
        T: TakesResume,
    {
        let context = Context::expect("laravel::workflow::ResumeUrl::respond()");
        let Destination { origin, path } = context.part::<crate::routing::RouteTable>().destination(
            HandlerId::of(handler),
            parameters.into_params(),
            context.origin(),
        )?;
        self.origin = origin;
        self.path = path;

        Ok(self)
    }
}

impl fmt::Display for ResumeUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut query = vec![(TOKEN, self.token.clone())];
        if let Some(value) = &self.value {
            query.push((VALUE, value.clone()));
        }
        if let Some(expires) = self.expires {
            query.push(("expires", expires.to_string()));
        }
        let query = serde_urlencoded::to_string(query).expect("string pairs are URL encodable");
        let separator = if self.path.contains('?') { '&' } else { '?' };
        let path = format!("{}{separator}{query}", self.path);

        // The constructors checked that the application has a key to sign with...
        f.write_str(&signed::sign_path(&self.config.app, &self.origin, &path).map_err(|_| fmt::Error)?)
    }
}

impl fmt::Debug for ResumeUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResumeUrl")
            .field("path", &self.path)
            .field("token", &self.token)
            .field("value", &self.value)
            .field("expires", &self.expires)
            .finish_non_exhaustive()
    }
}

impl Serialize for ResumeUrl {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

/// The last argument of a handler that a [`ResumeUrl`] responds with.
///
/// Extracting a `Resume<T>` checks the URL's signature, resumes the run that owns its token,
/// and gives the handler the value. Extraction fails with a `403` when the signature is wrong or
/// has expired, and with a `405` for a `HEAD` request, so a link checker resumes nothing. When the
/// body sent to a [webhook URL](webhook_url) isn't JSON or doesn't decode as `T`, extraction fails
/// with a `400` and resumes nothing.
#[derive(Debug)]
#[non_exhaustive]
pub struct Resume<T> {
    /// The value that resumed the run.
    pub value: T,
    /// Whether a run took the value.
    ///
    /// When someone clicks a link after the run finished, the outcome is [`Resumed::NotFound`].
    pub outcome: Resumed,
}

impl<S: Send + Sync, T: DeserializeOwned + Send> FromRequest<S> for Resume<T> {
    type Rejection = Error;

    async fn from_request(request: http::Request<Body>, state: &S) -> Result<Self> {
        if request.method() == Method::HEAD {
            return Err(crate::abort_with(
                StatusCode::METHOD_NOT_ALLOWED,
                "A HEAD request doesn't resume a workflow.",
            ));
        }

        let request = Request::from_request(request, state).await?;
        request
            .validate_signature(&[])
            .map_err(|invalid| Error::new(StatusCode::FORBIDDEN, invalid))?;

        // The signature covers the query as it arrived, so read it raw, before input middleware...
        let query: Vec<(String, String)> =
            serde_urlencoded::from_str(request.uri().query().unwrap_or_default()).unwrap_or_default();
        let param = |name: &str| {
            query
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.as_str())
        };
        let token = param(TOKEN)
            .ok_or_else(|| crate::abort_with(StatusCode::BAD_REQUEST, "The URL isn't a workflow resume URL."))?;

        let (value, typed) = match param(VALUE) {
            Some(value) => {
                let value: Value = serde_json::from_str(value)?;
                let typed = decode(&value).map_err(crate::error::fail)?;
                (value, typed)
            }
            None => {
                let value = match request.content() {
                    Some(body) if !body.is_empty() => serde_json::from_slice(body).map_err(|error| {
                        crate::abort_with(StatusCode::BAD_REQUEST, format!("Invalid JSON body: {error}"))
                    })?,
                    _ => Value::Null,
                };
                let typed = decode(&value).map_err(|error| crate::abort_with(StatusCode::BAD_REQUEST, error))?;
                (value, typed)
            }
        };

        let outcome = super::resume(token, &value).await?;

        Ok(Self { value: typed, outcome })
    }
}

fn decode<T: DeserializeOwned>(value: &Value) -> std::result::Result<T, String> {
    T::deserialize(value).map_err(|error| {
        format!(
            "the resumed value doesn't decode as `{}`: {error}",
            std::any::type_name::<T>()
        )
    })
}

/// The arguments of a handler whose last argument is a [`Resume<T>`], which
/// [`ResumeUrl::respond`] requires.
#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "this handler doesn't take a `workflow::Resume<T>`",
    note = "a handler that a resume URL responds with takes `laravel::workflow::Resume<T>` as its last argument, which resumes the run"
)]
pub trait TakesResume {}

macro_rules! takes_resume {
    ($($arg:ident),*) => {
        impl<$($arg,)* V> TakesResume for ($($arg,)* Resume<V>,) {}
    };
}

takes_resume!();
takes_resume!(A1);
takes_resume!(A1, A2);
takes_resume!(A1, A2, A3);
takes_resume!(A1, A2, A3, A4);
takes_resume!(A1, A2, A3, A4, A5);
takes_resume!(A1, A2, A3, A4, A5, A6);
takes_resume!(A1, A2, A3, A4, A5, A6, A7);
takes_resume!(A1, A2, A3, A4, A5, A6, A7, A8);
takes_resume!(A1, A2, A3, A4, A5, A6, A7, A8, A9);
takes_resume!(A1, A2, A3, A4, A5, A6, A7, A8, A9, A10);
takes_resume!(A1, A2, A3, A4, A5, A6, A7, A8, A9, A10, A11);
takes_resume!(A1, A2, A3, A4, A5, A6, A7, A8, A9, A10, A11, A12);
takes_resume!(A1, A2, A3, A4, A5, A6, A7, A8, A9, A10, A11, A12, A13);
takes_resume!(A1, A2, A3, A4, A5, A6, A7, A8, A9, A10, A11, A12, A13, A14);
takes_resume!(A1, A2, A3, A4, A5, A6, A7, A8, A9, A10, A11, A12, A13, A14, A15);

/// Register the route that serves resume URLs without a [`respond`](ResumeUrl::respond) handler.
pub fn routes(route: &mut Router) {
    route.on(&[Method::GET, Method::POST], PATH, accept);
}

async fn accept(resume: Resume<Value>) -> StatusCode {
    match resume.outcome {
        Resumed::NotFound => StatusCode::NOT_FOUND,
        Resumed::Delivered | Resumed::Pending => StatusCode::ACCEPTED,
    }
}
