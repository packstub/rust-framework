//! The local Reverb WebSocket server that the `reverb:start` command runs.
//!
//! Configure it with
//! [`with_reverb`](crate::foundation::ApplicationBuilder::with_reverb), such as to add middleware
//! in front of every Reverb route.

use std::convert::Infallible;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;

use axum::http::HeaderMap;
use axum::response::IntoResponse as _;
use laravel_cache::rate_limit::TooManyAttemptsInternals as _;
use laravel_reverb::reverb::Front;
use tower::Service;

use crate::context::{Context, Internals as _};
use crate::error::ErrorInternals as _;
use crate::errors::panic;
use crate::errors::report::{PendingError, Reporter};
use crate::http::{Around, AroundLayer, IntoMiddleware, MiddlewareGroup, call_next};

/// What the application adds to the Reverb server that `reverb:start` runs, configured with
/// [`with_reverb`](crate::foundation::ApplicationBuilder::with_reverb).
#[derive(Debug, Clone, Default)]
pub struct ReverbConfig {
    middleware: MiddlewareGroup,
}

impl ReverbConfig {
    /// Add middleware in front of every Reverb route, so it runs after the middleware added before
    /// it. It takes [`Middleware`](crate::http::Middleware), such as a `#[middleware]` function,
    /// and tower layers. Limits such as [`LimitBody`](crate::http::middleware::LimitBody) and
    /// [`Timeout`](crate::http::middleware::Timeout) have no effect there.
    ///
    /// The middleware runs before the WebSocket upgrade on `/app/{key}`, before the HTTP API under
    /// `/apps`, and before `/up`. A response it returns without calling `next` goes to the client
    /// as plain HTTP, and the connection is never upgraded.
    pub fn middleware(&mut self, middleware: impl IntoMiddleware) -> &mut Self {
        self.middleware.append(middleware);
        self
    }
}

/// What `reverb:start` puts in front of its routes: nothing, or the middleware in a context of the
/// application.
pub(crate) fn front(config: ReverbConfig, reporter: Arc<Reporter>) -> Front {
    let middleware = config.middleware;
    if middleware.is_empty() {
        return Front::default();
    }

    Front::new(move |router| {
        // `reverb:start` builds its router in its own task, so this is the command's context...
        let around = InApplication {
            context: Context::current(),
            reporter: Arc::clone(&reporter),
        };

        middleware.apply_to_router(router).layer(AroundLayer(around))
    })
}

/// Runs the middleware in a context of the application, as a command runs, so helpers such as
/// `laravel::config()` and `laravel::resolve` work in it.
///
/// No error handler renders Reverb's responses, so an error, or a panic, leaves with its status and
/// headers and no body, and a server error is reported in the context.
#[derive(Clone)]
struct InApplication {
    context: Option<Context>,
    reporter: Arc<Reporter>,
}

impl Around for InApplication {
    async fn around<S>(self, request: axum::extract::Request, next: S) -> axum::response::Response
    where
        S: Service<axum::extract::Request, Response = axum::response::Response, Error = Infallible> + Send + 'static,
        S::Future: Send,
    {
        let Self { context, reporter } = self;
        let handled = async move {
            let mut response = match panic::catch_unwind(AssertUnwindSafe(call_next(next, request))).await {
                Ok(response) => response,
                Err(panicked) => panic::into_error(&*panicked).into_response(),
            };
            if let Some(PendingError(error)) = response.extensions_mut().remove::<PendingError>() {
                let status = reporter.status_of(&error).0;
                reporter.report_with(&error, status, false);
                *response.status_mut() = status;
                if let Some(headers) = error.headers() {
                    append_missing(headers, response.headers_mut());
                }
                // The HTTP error handler adds a throttle's `Retry-After` the same way...
                if let Some(limited) = error.downcast_ref::<crate::rate_limit::TooManyAttempts>() {
                    append_missing(&limited.headers(), response.headers_mut());
                }
            }

            response
        };

        match context {
            Some(context) => context.of_application().scope(handled).await,
            None => handled.await,
        }
    }
}

/// Adds each of `headers` that `response` doesn't have yet.
fn append_missing(headers: &HeaderMap, response: &mut HeaderMap) {
    for name in headers.keys() {
        if !response.contains_key(name) {
            for value in headers.get_all(name) {
                response.append(name.clone(), value.clone());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use axum::body::Body;
    use axum::routing::get;
    use tower::ServiceExt as _;

    use crate::context::Context;
    use crate::foundation::ApplicationBuilder;
    use crate::http::middleware::Throttle;
    use crate::http::{Next, Request, Response, middleware};

    #[derive(Debug, thiserror::Error)]
    #[error("the request didn't come through the proxy")]
    struct NotProxied;

    #[derive(Debug, thiserror::Error)]
    #[error("the ledger is down")]
    struct LedgerDown;

    /// Refuses requests whose `x-app` header isn't the application's name.
    #[middleware]
    async fn ensure_named(request: Request, next: Next) -> crate::Result<Response> {
        if request.header("x-app") != Some(crate::config().app.name.as_str()) {
            return Err(NotProxied.into());
        }

        Ok(next.run(request).await)
    }

    #[middleware]
    async fn fail(_request: Request, _next: Next) -> crate::Result<Response> {
        Err(LedgerDown.into())
    }

    #[middleware]
    async fn panic(_request: Request, _next: Next) -> Response {
        panic!("the middleware panicked");
    }

    #[middleware]
    async fn slow_down(_request: Request, _next: Next) -> crate::Result<Response> {
        Err(crate::abort(429).with_header("retry-after", "5"))
    }

    /// The errors reported, each with whether the application's context was current.
    type Reported = Arc<Mutex<Vec<(String, bool)>>>;

    fn app(reported: &Reported) -> ApplicationBuilder {
        let reported = Arc::clone(reported);

        crate::Application::configure()
            .for_testing(env!("CARGO_MANIFEST_DIR"))
            .with_env("APP_NAME", "Bookings")
            .with_errors(move |errors, _| {
                errors.status::<NotProxied>(403).report_all(move |error| {
                    reported
                        .lock()
                        .unwrap()
                        .push((error.to_string(), Context::current().is_some()));
                });
            })
    }

    /// The responses to requests for `/up`, each with the `x-app` header given, through what
    /// `reverb:start` would put in front of its routes.
    async fn responses(app: ApplicationBuilder, names: &[Option<&str>]) -> Vec<axum::response::Response> {
        // `reverb:start` reads and applies the front in the command's context...
        let router = app
            .create()
            .scope(async || {
                laravel_reverb::reverb::front().wrap(axum::Router::new().route("/up", get(|| async { "Up" })))
            })
            .await;

        let mut responses = Vec::new();
        for name in names {
            let mut request = axum::http::Request::get("/up");
            if let Some(name) = name {
                request = request.header("x-app", *name);
            }
            responses.push(
                router
                    .clone()
                    .oneshot(request.body(Body::empty()).unwrap())
                    .await
                    .unwrap(),
            );
        }

        responses
    }

    async fn status(app: ApplicationBuilder, name: Option<&str>) -> u16 {
        responses(app, &[name]).await[0].status().as_u16()
    }

    #[tokio::test]
    async fn reverb_runs_the_middleware_given_to_with_reverb_in_the_application() {
        let reported = Reported::default();
        let guarded = || {
            app(&reported).with_reverb(|reverb, _| {
                reverb.middleware(ensure_named);
            })
        };

        assert_eq!(status(guarded(), None).await, 403);
        assert_eq!(status(guarded(), Some("Other")).await, 403);
        assert_eq!(status(guarded(), Some("Bookings")).await, 200);
        assert_eq!(status(app(&reported), None).await, 200);
        assert_eq!(*reported.lock().unwrap(), [], "client errors aren't reported");
    }

    #[tokio::test]
    async fn server_errors_and_panics_are_reported_in_the_application() {
        let reported = Reported::default();

        let failing = app(&reported).with_reverb(|reverb, _| {
            reverb.middleware(fail);
        });
        assert_eq!(status(failing, None).await, 500);

        let panicking = app(&reported).with_reverb(|reverb, _| {
            reverb.middleware(panic);
        });
        assert_eq!(status(panicking, None).await, 500);

        let reported = reported.lock().unwrap();
        assert_eq!(reported.len(), 2, "{reported:?}");
        assert_eq!(reported[0], ("the ledger is down".to_owned(), true));
        assert!(reported[1].0.contains("the middleware panicked"), "{reported:?}");
        assert!(reported[1].1, "the panic is reported in the application's context");
    }

    #[tokio::test]
    async fn errors_keep_their_headers_and_throttles_their_retry_after() {
        let reported = Reported::default();

        let slowed = app(&reported).with_reverb(|reverb, _| {
            reverb.middleware(slow_down);
        });
        let slowed = responses(slowed, &[None]).await;
        assert_eq!(slowed[0].status(), 429);
        assert_eq!(slowed[0].headers()["retry-after"], "5");

        let throttled = app(&reported).with_reverb(|reverb, _| {
            reverb.middleware(Throttle::per_minute(1));
        });
        let throttled = responses(throttled, &[None, None]).await;
        assert_eq!(throttled[0].status(), 200);
        assert_eq!(throttled[1].status(), 429);
        assert!(
            throttled[1].headers().contains_key("retry-after"),
            "{:?}",
            throttled[1].headers()
        );
    }
}
