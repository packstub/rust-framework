use std::fmt;
use std::future::Future;
use std::marker::PhantomData;
use std::sync::{Arc, Mutex, PoisonError};

use serde_json::{Map, Value as Json};

use super::{Feature, Features, HasFeatures, check, registered};
use crate::auth::Authenticatable;
use crate::context::{Context, Internals};
use crate::error::Result;
use crate::http::{Middleware, Next, Request, Response};
use crate::routing::Handler;
use axum::routing::{MethodFilter, MethodRouter};
use tower::ServiceExt;

/// Route middleware that responds with `400 Bad Request` unless the feature is active.
///
/// In debug mode, a JSON response names the feature. The middleware checks a user's feature for
/// the request's user, and the feature is inactive for guests unless it takes `Option<&User>`.
/// Add the middleware more than once to require several features:
///
/// ```no_run,standalone_crate
/// # use laravel::routing::Router;
/// # use laravel::feature::flag;
/// # #[flag] fn new_api() -> bool { true }
/// # async fn index() {}
/// use laravel::feature::RequireFeature;
///
/// fn api(route: &mut Router) {
///     route.get("/api/servers", index).middleware(RequireFeature::new(new_api));
/// }
/// ```
///
/// The middleware can't find another scope, such as a team, in the request. For a feature of
/// another scope, write a middleware that finds the scope and calls `scope.features().active(..)`:
///
/// ```compile_fail,E0277
/// # use laravel::feature::{flag, RequireFeature, HasFeatures, ScopeKey};
/// # pub struct Team;
/// # impl HasFeatures for Team {
/// #     fn feature_key(&self) -> ScopeKey { ScopeKey::new("Team", 1) }
/// # }
/// # async fn index() {}
/// #[flag]
/// fn billing_v2(_team: &Team) -> bool { true }
///
/// fn billing(route: &mut laravel::routing::Router) {
///     route.get("/billing", index).middleware(RequireFeature::new(billing_v2));
/// }
/// ```
#[derive(Clone)]
pub struct RequireFeature<F> {
    feature: F,
    otherwise: Option<MethodRouter>,
}

impl<F> RequireFeature<F>
where
    F: Feature,
    F::Scope: __RequestScope,
{
    /// Create the middleware for this feature.
    #[must_use]
    pub fn new(feature: F) -> Self {
        Self {
            feature,
            otherwise: None,
        }
    }

    /// Respond with this handler instead of a `400` when the feature is inactive.
    ///
    /// The handler works like a route's handler, so it may take `Request`, `Inject<T>` services,
    /// and other extractors:
    ///
    /// ```no_run,standalone_crate
    /// # use laravel::routing::Router;
    /// # use laravel::feature::flag;
    /// # #[flag] fn new_api() -> bool { true }
    /// # async fn index() {}
    /// use laravel::feature::RequireFeature;
    /// use laravel::http::Redirect;
    ///
    /// fn api(route: &mut Router) {
    ///     route
    ///         .get("/servers", index)
    ///         .middleware(RequireFeature::new(new_api).otherwise(async || Redirect::to("/upgrade")));
    /// }
    /// ```
    #[must_use]
    pub fn otherwise<H: Handler<T>, T: 'static>(mut self, handler: H) -> Self {
        let every_method = MethodFilter::GET
            .or(MethodFilter::HEAD)
            .or(MethodFilter::POST)
            .or(MethodFilter::PUT)
            .or(MethodFilter::PATCH)
            .or(MethodFilter::DELETE)
            .or(MethodFilter::OPTIONS)
            .or(MethodFilter::TRACE)
            .or(MethodFilter::CONNECT);
        self.otherwise = Some(handler.into_method_router(every_method).0);
        self
    }
}

impl<F: Feature> fmt::Debug for RequireFeature<F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RequireFeature")
            .field("feature", &F::NAME)
            .field("otherwise", &self.otherwise.is_some())
            .finish()
    }
}

impl<F> Middleware for RequireFeature<F>
where
    F: Feature,
    F::Scope: __RequestScope,
{
    async fn handle(&self, request: Request, next: Next) -> Result<Response> {
        let scope = F::Scope::of(&request).await?;
        if (Features { scope: scope.as_ref() }).active(self.feature).await? {
            return Ok(next.run(request).await);
        }
        if let Some(otherwise) = &self.otherwise {
            let response = otherwise.clone().oneshot(request.into_http()).await;
            return Ok(Response::from_http(match response {
                Ok(response) => response,
                Err(infallible) => match infallible {},
            }));
        }

        Err(if crate::config().app.debug {
            crate::abort_with(400, format!("The `{}` feature isn't active.", F::NAME))
        } else {
            crate::abort(400)
        })
    }
}

/// Middleware that shares the request's user's features with templates, for the `feature(name)`
/// template function.
///
/// Add the middleware to the `web` group:
///
/// ```no_run
/// # #[derive(Clone, laravel::auth::Authenticatable)]
/// # pub struct User { id: i64, password: Option<laravel::hash::PasswordHash>, remember_token: Option<laravel::auth::RememberToken> }
/// use laravel::feature::ShareFeatures;
///
/// laravel::Application::configure().with_middleware(|middleware, _| {
///     middleware.web(|web| {
///         web.append(ShareFeatures::<User>::new());
///     });
/// });
/// ```
///
/// ```jinja
/// {% if feature("new_api") %}
///     <a href="/api/docs">Try the new API</a>
/// {% endif %}
/// {% if feature("purchase-button") == "tart-orange" %} ... {% endif %}
/// ```
///
/// On every request, the middleware loads every feature whose scope is `U`, for the user or as a
/// guest, and every application-wide feature, with one store query, whether or not the view
/// checks them. Later checks in the request, such as [`Features::all`] in an Inertia `share`,
/// reuse those values.
///
/// `feature(name)` returns the value as [`Features::all`] lists it: `false` when the feature is
/// inactive, or the JSON of a rich value. The render fails in these cases:
///
/// - The application doesn't define the name. The error suggests a defined name that differs only
///   by `-` or `_`.
/// - The feature has another scope type.
/// - A template calls `feature(..)` in a request that this middleware didn't run for.
pub struct ShareFeatures<U>(PhantomData<fn() -> U>);

impl<U: Authenticatable> ShareFeatures<U> {
    /// Create the middleware, which shares the features of `U` users.
    #[must_use]
    pub fn new() -> Self {
        Self(PhantomData)
    }
}

impl<U: Authenticatable> Default for ShareFeatures<U> {
    fn default() -> Self {
        Self::new()
    }
}

impl<U> fmt::Debug for ShareFeatures<U> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ShareFeatures<{}>", std::any::type_name::<U>())
    }
}

impl<U: Authenticatable> Middleware for ShareFeatures<U> {
    async fn handle(&self, request: Request, next: Next) -> Result<Response> {
        let user = request.user::<U>().await?;
        let externals = check::externals(&[check::key_of(user.as_ref()), super::Global.feature_key()]).await?;
        let features = check::values(
            registered(user.as_ref()).chain(registered(Some(&super::Global))),
            externals,
        )
        .await?;
        Context::expect("laravel::feature::ShareFeatures")
            .local::<Shared>()
            .publish(features);

        Ok(next.run(request).await)
    }
}

/// The features [`ShareFeatures`] shared with one context's templates.
#[derive(Debug, Default)]
struct Shared(Mutex<Option<Arc<Map<String, Json>>>>);

impl Shared {
    fn publish(&self, features: Map<String, Json>) {
        let earlier = self
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .replace(Arc::new(features));
        drop(earlier);
    }

    #[cfg(feature = "minijinja")]
    fn get(&self) -> Option<Arc<Map<String, Json>>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }
}

/// Add the `feature(name)` template function to the views, the way a package adds a function of
/// its own.
#[cfg(feature = "minijinja")]
pub fn add_template_function(views: &mut crate::view::ViewConfig) {
    use crate::view::minijinja::{Error, ErrorKind};

    views.minijinja(|environment| {
        environment.add_function("feature", |name: &str| {
            shared(name)
                .map(|value| crate::view::minijinja::Value::from_serialize(&value))
                .map_err(|message| Error::new(ErrorKind::InvalidOperation, message))
        });
    });
}

/// The value [`ShareFeatures`] shared for the feature with this stored name.
#[cfg(feature = "minijinja")]
fn shared(name: &str) -> std::result::Result<Json, String> {
    let features = Context::current()
        .and_then(|context| context.local::<Shared>().get())
        .ok_or_else(|| {
            "`feature()` reads the features `ShareFeatures` shares: add `ShareFeatures::<User>::new()` to the `web` group"
                .to_owned()
        })?;
    if let Some(value) = features.get(name) {
        return Ok(value.clone());
    }

    Err(if super::find(name).is_some() {
        format!(
            "the `{name}` flag isn't shared, since `ShareFeatures` shares the user's flags and application-wide ones"
        )
    } else if let Some(similar) = super::any::similar(name) {
        format!("unknown flag `{name}`, did you mean `{similar}`?")
    } else {
        format!("unknown flag `{name}`")
    })
}

/// A scope that [`RequireFeature`] finds in the request: the request's user, or
/// [`Global`](super::Global) for an application-wide feature.
#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "`RequireFeature` can't find a `{Self}` in the request",
    label = "this flag is checked for a `{Self}`",
    note = "write your own `#[middleware]` that finds the `{Self}` and calls `scope.features().active(..)`"
)]
pub trait __RequestScope: HasFeatures {
    /// `None` is a guest.
    fn of(request: &Request) -> impl Future<Output = Result<Option<Self>>> + Send;
}

#[diagnostic::do_not_recommend]
impl<U: Authenticatable> __RequestScope for U {
    fn of(request: &Request) -> impl Future<Output = Result<Option<Self>>> + Send {
        request.user::<U>()
    }
}

impl __RequestScope for super::Global {
    async fn of(_request: &Request) -> Result<Option<Self>> {
        Ok(Some(Self))
    }
}
