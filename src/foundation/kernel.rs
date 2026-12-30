use crate::wasm::Instant;
use std::convert::Infallible;
use std::future::Future;
use std::mem::ManuallyDrop;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::task::{self, Poll};

use axum::body::{Body, Bytes};
use axum::extract::DefaultBodyLimit;
use axum::response::Html;
use axum::response::{IntoResponse, Response};
use futures_util::future::BoxFuture;
use http::{Method, StatusCode, header};
use http_body::{Body as HttpBody, Frame, SizeHint};
use tower::Service;
use tracing::{Instrument, Span};

use super::telemetry::REQUEST_TARGET;
use crate::context::{App, Context, CutOff, InContext, Internals, LazyOrigin, RequestState};
use crate::errors::{Handled, ResponseBoundary};
use crate::http::middleware::TrustProxies;
use crate::http::request::{client_ip, lazy_origin};
use crate::http::request_id::{self, RequestIdInternals};
use crate::http::{ChainLayer, RequestId, call_next};
use crate::session::Flash;

pub(super) struct Kernel {
    pub(super) app: Arc<App>,
    pub(super) proxies: TrustProxies,
    pub(super) health: Option<String>,
    #[cfg(feature = "opentelemetry")]
    pub(super) continue_incoming_traces: bool,
}

/// Wrap the router in the kernel. The kernel's parts (and the fast global middleware chain when
/// eligible) make one layer, so a request pays for one boxed service instead of one per part.
pub(super) fn wrap(
    router: axum::Router,
    kernel: Kernel,
    boundary: ResponseBoundary,
    global_chain: Option<ChainLayer>,
) -> axum::Router {
    let kernel = Arc::new(kernel);
    let boot = BootLayer(Arc::clone(&kernel.app));

    router.layer(
        tower::ServiceBuilder::new()
            .layer(KernelLayer(kernel))
            .layer(boundary)
            // Enforce LimitBody and LimitUploads for framework input and Axum extractors, not Axum's default limit...
            .layer(DisableDefaultBodyLimitLayer)
            .layer(boot)
            .option_layer(global_chain)
            .into_inner(),
    )
}

/// Disables Axum's 2 MiB default body limit without allocating `request.extensions` on empty
/// request bodies (which can never exceed the default limit anyway).
#[derive(Clone, Copy)]
struct DisableDefaultBodyLimitLayer;

impl<S: Clone> tower::Layer<S> for DisableDefaultBodyLimitLayer
where
    DefaultBodyLimit: tower::Layer<S>,
{
    type Service = DisableDefaultBodyLimitService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        let disabled = tower::Layer::layer(&DefaultBodyLimit::disable(), inner.clone());
        DisableDefaultBodyLimitService { inner, disabled }
    }
}

struct DisableDefaultBodyLimitService<S>
where
    DefaultBodyLimit: tower::Layer<S>,
{
    inner: S,
    disabled: <DefaultBodyLimit as tower::Layer<S>>::Service,
}

impl<S: Clone> Clone for DisableDefaultBodyLimitService<S>
where
    DefaultBodyLimit: tower::Layer<S>,
    <DefaultBodyLimit as tower::Layer<S>>::Service: Clone,
{
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            disabled: self.disabled.clone(),
        }
    }
}

impl<S> Service<axum::extract::Request> for DisableDefaultBodyLimitService<S>
where
    S: Service<axum::extract::Request, Response = Response, Error = Infallible> + Clone + Send + 'static,
    S::Future: Send + 'static,
    DefaultBodyLimit: tower::Layer<S>,
    <DefaultBodyLimit as tower::Layer<S>>::Service: Service<axum::extract::Request, Response = Response, Error = Infallible, Future = S::Future>
        + Clone
        + Send
        + 'static,
{
    type Response = Response;
    type Error = Infallible;
    type Future = S::Future;

    fn poll_ready(&mut self, cx: &mut task::Context<'_>) -> Poll<Result<(), Infallible>> {
        if self.inner.poll_ready(cx).is_pending() {
            return Poll::Pending;
        }
        self.disabled.poll_ready(cx)
    }

    fn call(&mut self, request: axum::extract::Request) -> Self::Future {
        if request.body().is_end_stream() {
            self.inner.call(request)
        } else {
            self.disabled.call(request)
        }
    }
}

/// Ensures the application has booted before forwarding requests. Once booted, forwards directly
/// to the inner service with a single atomic load and no boxed future.
#[derive(Clone)]
struct BootLayer(Arc<App>);

impl<S> tower::Layer<S> for BootLayer {
    type Service = BootService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        BootService {
            app: Arc::clone(&self.0),
            inner,
        }
    }
}

#[derive(Clone)]
struct BootService<S> {
    app: Arc<App>,
    inner: S,
}

enum BootFuture<F> {
    Ready(F),
    Booting(BoxFuture<'static, Result<Response, Infallible>>),
}

impl<F> Future for BootFuture<F>
where
    F: Future<Output = Result<Response, Infallible>>,
{
    type Output = Result<Response, Infallible>;

    fn poll(self: Pin<&mut Self>, cx: &mut task::Context<'_>) -> Poll<Self::Output> {
        // SAFETY: we never move the inner future out of `self`; both variants are structurally pinned...
        match unsafe { self.get_unchecked_mut() } {
            Self::Ready(fut) => unsafe { Pin::new_unchecked(fut) }.poll(cx),
            Self::Booting(fut) => fut.as_mut().poll(cx),
        }
    }
}

impl<S> Service<axum::extract::Request> for BootService<S>
where
    S: Service<axum::extract::Request, Response = Response, Error = Infallible> + Clone + Send + 'static,
    S::Future: Send + 'static,
{
    type Response = Response;
    type Error = Infallible;
    type Future = BootFuture<S::Future>;

    fn poll_ready(&mut self, cx: &mut task::Context<'_>) -> Poll<Result<(), Infallible>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, request: axum::extract::Request) -> Self::Future {
        if self.app.part::<super::Boot>().is_ready() {
            return BootFuture::Ready(self.inner.call(request));
        }

        let app = Arc::clone(&self.app);
        let ready = self.inner.clone();
        let inner = std::mem::replace(&mut self.inner, ready);
        BootFuture::Booting(Box::pin(async move {
            match app.part::<super::Boot>().run().await {
                Ok(()) => Ok(call_next(inner, request).await),
                Err(error) => Ok(error.into_response()),
            }
        }))
    }
}

/// The request's span, context, and log line, around everything else.
///
/// The fast path (no trailing-slash check, no active request span or access log, not `/up` or
/// live-reload) runs without allocating a `BoxFuture` unless a handler registers an `on_finish` callback.
#[derive(Clone)]
struct KernelLayer(Arc<Kernel>);

impl<S> tower::Layer<S> for KernelLayer {
    type Service = KernelService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        KernelService {
            kernel: Arc::clone(&self.0),
            inner,
        }
    }
}

#[derive(Clone)]
struct KernelService<S> {
    kernel: Arc<Kernel>,
    inner: S,
}

/// Runs `fut`'s polls and drop inside `context` without boxing.
struct ScopedFuture<F> {
    context: Context,
    fut: ManuallyDrop<F>,
    finish_handed_off: bool,
}

impl<F> ScopedFuture<F> {
    const fn new(context: Context, fut: F) -> Self {
        Self {
            context,
            fut: ManuallyDrop::new(fut),
            finish_handed_off: false,
        }
    }
}

impl<F: Future> Future for ScopedFuture<F> {
    type Output = F::Output;

    fn poll(self: Pin<&mut Self>, cx: &mut task::Context<'_>) -> Poll<Self::Output> {
        // SAFETY: `fut` is structurally pinned and never moved out of `self`...
        let this = unsafe { self.get_unchecked_mut() };
        let fut = unsafe { Pin::new_unchecked(&mut *this.fut) };
        this.context.clone().sync_scope(|| fut.poll(cx))
    }
}

impl<F> Drop for ScopedFuture<F> {
    fn drop(&mut self) {
        // SAFETY: `fut` is dropped once here and never accessed again...
        self.context
            .clone()
            .sync_scope(|| unsafe { ManuallyDrop::drop(&mut self.fut) });
        if !self.finish_handed_off {
            self.context.close_finish();
        }
    }
}

enum KernelFuture<F> {
    Immediate(Option<Response>),
    Fast {
        fut: ScopedFuture<F>,
        id: Option<RequestId>,
        cut_off: CutOff,
    },
    Slow(BoxFuture<'static, Result<Response, Infallible>>),
}

impl<F> Future for KernelFuture<F>
where
    F: Future<Output = Result<Response, Infallible>>,
{
    type Output = Result<Response, Infallible>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut task::Context<'_>) -> Poll<Self::Output> {
        // SAFETY: `fut` is structurally pinned and never moved out of `self`...
        match unsafe { self.as_mut().get_unchecked_mut() } {
            Self::Immediate(response) => Poll::Ready(Ok(response.take().expect("KernelFuture polled after Ready"))),
            Self::Fast { fut, id, cut_off } => {
                let mut id = || id.take().expect("id taken once");
                if cut_off.is_ready(&fut.context, cx) {
                    fut.context.close_finish();
                    return Poll::Ready(Ok(with_request_id(stopped(), id())));
                }

                // SAFETY: `fut` is structurally pinned inside `self`...
                match unsafe { Pin::new_unchecked(&mut *fut) }.poll(cx) {
                    Poll::Ready(Ok(response)) => {
                        let context = &fut.context;
                        let mut response = response.map(|body| InContext::wrap(body, context.clone(), Span::none()));
                        warn_of_dropped_flash(&mut response, context, &Span::none());

                        if let Some(finish) = context.finish() {
                            let context = context.clone();
                            let id = id();
                            fut.finish_handed_off = true;
                            self.set(Self::Slow(Box::pin(async move {
                                let response = race_cut_off(&context, async {
                                    finish.await;
                                    response
                                })
                                .await
                                .unwrap_or_else(stopped);
                                Ok(with_request_id(response, id))
                            })));
                            return self.poll(cx);
                        }

                        Poll::Ready(Ok(with_request_id(response, id())))
                    }
                    Poll::Ready(Err(never)) => match never {},
                    Poll::Pending => {
                        if cut_off.watch(&fut.context, cx) {
                            fut.context.close_finish();
                            Poll::Ready(Ok(with_request_id(stopped(), id())))
                        } else {
                            Poll::Pending
                        }
                    }
                }
            }
            Self::Slow(fut) => fut.as_mut().poll(cx),
        }
    }
}

/// The response to a request that the server cut off while it stopped.
fn stopped() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        [(header::CONNECTION, "close")],
        "The server stopped before the request finished.",
    )
        .into_response()
}

fn with_request_id(mut response: Response, id: RequestId) -> Response {
    response
        .headers_mut()
        .entry(request_id::HEADER_NAME)
        .or_insert_with(|| id.into_header_value());

    response
}

fn warn_of_dropped_flash(response: &mut Response, context: &Context, span: &Span) {
    if response.extensions_mut().remove::<Flash>().is_some() {
        let _entered = span.enter();
        context.clone().sync_scope(|| {
            tracing::warn!(
                target: REQUEST_TARGET,
                "data flashed with a redirect was dropped, since the route has no session; \
                 flash data needs the `web` middleware group"
            );
        });
    }
}

impl<S: Clone> KernelService<S> {
    /// The inner service and the kernel, for a boxed future that outlives this call.
    fn detach(&mut self) -> (S, Arc<Kernel>) {
        let ready = self.inner.clone();

        (std::mem::replace(&mut self.inner, ready), Arc::clone(&self.kernel))
    }
}

impl<S> Service<axum::extract::Request> for KernelService<S>
where
    S: Service<axum::extract::Request, Response = Response, Error = Infallible> + Clone + Send + 'static,
    S::Future: Send + 'static,
{
    type Response = Response;
    type Error = Infallible;
    type Future = KernelFuture<S::Future>;

    fn poll_ready(&mut self, cx: &mut task::Context<'_>) -> Poll<Result<(), Infallible>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, mut request: axum::extract::Request) -> Self::Future {
        self.kernel.proxies.apply(&mut request);

        let path = request.uri().path();
        if path.len() > 1 && path.ends_with('/') {
            let (inner, kernel) = self.detach();
            return KernelFuture::Slow(Box::pin(async move { Ok(handle(request, inner, kernel).await) }));
        }

        let id = RequestId::of(request.headers());
        let handling = self.kernel.handling(&request);

        if handling.health_check
            && !handling.log
            && self.kernel.app.part::<super::Boot>().is_ready()
            && request.extensions().get::<RecordRoot>().is_none()
        {
            return KernelFuture::Immediate(Some(with_request_id(Html(HEALTHY).into_response(), id)));
        }

        if handling.health_check || handling.reload_stream || handling.log {
            let (inner, kernel) = self.detach();
            return KernelFuture::Slow(Box::pin(async move {
                Ok(handle_classified(request, inner, kernel, id, handling).await)
            }));
        }

        let origin = lazy_origin(request.headers(), request.uri());
        let span = self.kernel.request_span(&mut request, &id, origin.scheme_str());
        if !span.is_disabled() {
            let (inner, kernel) = self.detach();
            return KernelFuture::Slow(Box::pin(async move {
                Ok(respond(request, inner, kernel, id, origin, span, handling).await)
            }));
        }

        let context = self.kernel.context(&request, origin, &id);
        if context.is_cut_off() {
            return KernelFuture::Immediate(Some(with_request_id(stopped(), id)));
        }

        let fut = context.clone().sync_scope(|| self.inner.call(request));
        KernelFuture::Fast {
            fut: ScopedFuture::new(context, fut),
            id: Some(id),
            cut_off: CutOff::default(),
        }
    }
}

/// What the kernel does around a request besides running it.
#[derive(Clone, Copy)]
struct Handling {
    health_check: bool,
    reload_stream: bool,
    /// Whether the request's line is a debug line instead of an info line.
    quiet: bool,
    log: bool,
}

impl Kernel {
    fn handling(&self, request: &axum::extract::Request) -> Handling {
        let (method, path) = (request.method(), request.uri().path());
        let health_check = (method == Method::GET || method == Method::HEAD) && self.health.as_deref() == Some(path);
        let reload_stream =
            !health_check && self.app.config.app.debug && method == Method::GET && path == crate::view::reload::PATH;

        // Outside local development, the platform's access logs already record each request...
        // Check the subscriber's max level instead of `tracing::enabled!`, which leaks per-layer...
        // filter state into the next span or event (tokio-rs/tracing#2519)...
        let quiet = health_check || reload_stream || !self.app.config.app.env.is_local();
        let level = if quiet {
            tracing::Level::DEBUG
        } else {
            tracing::Level::INFO
        };

        Handling {
            health_check,
            reload_stream,
            quiet,
            log: tracing::level_filters::LevelFilter::current() >= level,
        }
    }

    fn context(&self, request: &axum::extract::Request, origin: LazyOrigin, id: &RequestId) -> Context {
        if let Some(RecordRoot(recorded)) = request.extensions().get::<RecordRoot>() {
            let _ = recorded.set(origin.as_str().to_owned());
        }

        Context::new(
            Arc::clone(&self.app),
            Some(
                RequestState::new(request, origin)
                    .with_id(id.as_header_value())
                    .with_client_ip(client_ip(request.extensions())),
            ),
        )
    }
}

async fn handle<S>(mut request: axum::extract::Request, next: S, kernel: Arc<Kernel>) -> Response
where
    S: Service<axum::extract::Request, Response = Response, Error = Infallible> + Send + 'static,
    S::Future: Send,
{
    trim_trailing_slashes(&mut request, &kernel.app.config).await;

    let id = RequestId::of(request.headers());
    let handling = kernel.handling(&request);

    handle_classified(request, next, kernel, id, handling).await
}

async fn handle_classified<S>(
    mut request: axum::extract::Request,
    next: S,
    kernel: Arc<Kernel>,
    id: RequestId,
    handling: Handling,
) -> Response
where
    S: Service<axum::extract::Request, Response = Response, Error = Infallible> + Send + 'static,
    S::Future: Send,
{
    let origin = lazy_origin(request.headers(), request.uri());

    // Load balancers poll the health check, and the reload stream stays open, so neither is worth a span...
    // Built-in log channels read request metadata from `Context` lazily on log events, so when no...
    // OpenTelemetry or custom layer listens for `request` spans, `request_span` returns `Span::none()`...
    let span = if handling.health_check || handling.reload_stream {
        Span::none()
    } else {
        kernel.request_span(&mut request, &id, origin.scheme_str())
    };

    respond(request, next, kernel, id, origin, span, handling).await
}

/// Runs the request, or answers the health check or the reload stream, then finishes the response
/// with the request's ID, its span's status, and its line.
async fn respond<S>(
    request: axum::extract::Request,
    next: S,
    kernel: Arc<Kernel>,
    id: RequestId,
    origin: LazyOrigin,
    span: Span,
    handling: Handling,
) -> Response
where
    S: Service<axum::extract::Request, Response = Response, Error = Infallible> + Send + 'static,
    S::Future: Send,
{
    let is_head = *request.method() == Method::HEAD;
    let has_span = !span.is_disabled();
    let context = kernel.context(&request, origin, &id);
    let line = (has_span || handling.log).then(|| RequestLine {
        context: context.clone(),
        span: span.clone(),
        started: handling.log.then(Instant::now),
        quiet: handling.quiet,
        status: CLIENT_CLOSED_REQUEST,
    });

    let mut response = if handling.health_check {
        health(&kernel.app).await
    } else if handling.reload_stream {
        crate::view::reload::stream(&context).map(|body| InContext::wrap(body, context.clone(), Span::none()))
    } else {
        let scoped = context.clone().run_work(call_next(next, request));
        let response = if has_span {
            race_cut_off(&context, scoped.instrument(span.clone())).await
        } else {
            race_cut_off(&context, scoped).await
        };
        match response {
            Some(response) => response.map(|body| InContext::wrap(body, context.clone(), span.clone())),
            None => {
                context.close_finish();
                stopped()
            }
        }
    };

    warn_of_dropped_flash(&mut response, &context, &span);

    let status = response.status().as_u16();
    if has_span {
        let _entered = span.enter();
        span.record("http.response.status_code", i64::from(status));
        if response.status().is_server_error() {
            match response.extensions().get::<Handled>() {
                Some(handled) => super::telemetry::fail(&span, &*handled.error),
                None => super::telemetry::fail(&span, &super::telemetry::Summary::server_status(response.status())),
            }
        }
    }

    let response = with_request_id(response, id);
    let Some(mut line) = line else {
        return response;
    };

    // The server drops a body unread once it has sent the body's length, so it never polls the body...
    // of a `HEAD` response, an empty one, or one whose status can't have a body...
    let unsent = response.body().size_hint().exact().or_else(|| {
        response
            .headers()
            .get(header::CONTENT_LENGTH)?
            .to_str()
            .ok()?
            .parse()
            .ok()
    });
    if is_head || unsent == Some(0) || matches!(status, 100..=199 | 204 | 304) {
        line.status = status;
    }
    response.map(|body| {
        Body::new(Logged {
            body,
            line,
            status,
            unsent,
        })
    })
}

/// Race `fut` against the shutdown cut-off without subscribing to the shutdown watch channel
/// unless `fut` actually suspends.
async fn race_cut_off<F>(context: &Context, fut: F) -> Option<Response>
where
    F: Future<Output = Response>,
{
    tokio::pin!(fut);
    let mut cut_off = CutOff::default();

    std::future::poll_fn(|cx| {
        if cut_off.is_ready(context, cx) {
            return Poll::Ready(None);
        }
        match fut.as_mut().poll(cx) {
            Poll::Ready(response) => Poll::Ready(Some(response)),
            Poll::Pending => {
                if cut_off.watch(context, cx) {
                    Poll::Ready(None)
                } else {
                    Poll::Pending
                }
            }
        }
    })
    .await
}

impl Kernel {
    /// The request's span, which its handler, its log lines, and its OpenTelemetry trace run in.
    fn request_span(&self, request: &mut axum::extract::Request, id: &RequestId, scheme: &str) -> Span {
        let method = request.method().as_str();
        let path = request.uri().path();
        let otel_method = super::telemetry::http_method(method);
        let span = tracing::info_span!(
            target: REQUEST_TARGET,
            "request",
            id = id.as_str(),
            method = method,
            path = path,
            route = tracing::field::Empty,
            otel.name = otel_method.name,
            otel.kind = "server",
            sentry.name = otel_method.name,
            sentry.op = "http.server",
            otel.status_code = tracing::field::Empty,
            http.request.method = otel_method.attribute,
            http.request.method_original = otel_method.original,
            http.route = tracing::field::Empty,
            http.response.status_code = tracing::field::Empty,
            url.path = path,
            url.scheme = scheme,
        );
        if !span.is_disabled() {
            #[cfg(feature = "opentelemetry")]
            if self.continue_incoming_traces {
                super::telemetry::continue_trace(&span, request.headers());
            }
            request
                .extensions_mut()
                .insert(super::telemetry::RequestSpan(span.clone()));
        }

        span
    }
}

/// `499`, nginx's status for a client that closed the connection before the response was sent.
const CLIENT_CLOSED_REQUEST: u16 = 499;

/// A request's summary line, written when the request ends: once its response's body has been
/// sent, or when the client disconnects first, which drops the handler or the body. Until the body
/// ends, the line records a client that left.
struct RequestLine {
    context: Context,
    span: Span,
    started: Option<Instant>,
    quiet: bool,
    status: u16,
}

impl Drop for RequestLine {
    fn drop(&mut self) {
        if let Some(started) = self.started {
            let elapsed = started.elapsed();
            let duration_ms = crate::foundation::telemetry::duration_ms(elapsed);
            let status = self.status;
            let _entered = (!self.span.is_disabled()).then(|| self.span.enter());
            // In the request's context, so the line carries its request metadata, values, and Laravel...
            // Cloud's request ID. The macros format the elapsed time only when a channel takes the line...
            self.context.clone().sync_scope(|| {
                let request = self.context.request();
                let method = request.map_or("", |request| request.method().as_str());
                let path = request.map_or("", RequestState::path);
                if self.quiet {
                    tracing::debug!(
                        target: REQUEST_TARGET,
                        status,
                        duration_ms,
                        "{method} {path} {status} {}",
                        crate::console::theme::elapsed(elapsed)
                    );
                } else {
                    tracing::info!(
                        target: REQUEST_TARGET,
                        status,
                        duration_ms,
                        "{method} {path} {status} {}",
                        crate::console::theme::elapsed(elapsed)
                    );
                }
            });
        }
        // End the OpenTelemetry span now so detached `task::background` work holding a parent...
        // handle doesn't inflate the HTTP request span's duration...
        if !self.span.is_disabled() {
            super::telemetry::end_now(&self.span);
        }
    }
}

/// A response's body that writes the request's line once the body ends or has yielded its length. A
/// body that fails ends the response on the server's side, so its line keeps the response's status.
struct Logged {
    body: Body,
    line: RequestLine,
    status: u16,
    unsent: Option<u64>,
}

impl HttpBody for Logged {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(self: Pin<&mut Self>, cx: &mut task::Context<'_>) -> Poll<Option<Result<Frame<Bytes>, axum::Error>>> {
        let this = self.get_mut();
        let polled = Pin::new(&mut this.body).poll_frame(cx);
        match &polled {
            Poll::Ready(Some(Ok(frame))) => {
                if let (Some(unsent), Some(data)) = (&mut this.unsent, frame.data_ref()) {
                    *unsent = unsent.saturating_sub(data.len() as u64);
                    if *unsent == 0 {
                        this.line.status = this.status;
                    }
                }
            }
            Poll::Ready(_) => this.line.status = this.status,
            Poll::Pending => {}
        }
        polled
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}

impl Drop for Logged {
    fn drop(&mut self) {
        // The server stops polling a body that reports its end, such as an empty one or the last...
        // frame of one with a known length...
        if self.body.is_end_stream() {
            self.line.status = self.status;
        }
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct RecordRoot(pub(crate) Arc<OnceLock<String>>);

/// Route `/users/` as `/users`, so routing and everything after it sees
/// the path without the slash. A directory in `public/` keeps its slash.
/// The file server redirects `/docs` to `/docs/` to serve its `index.html`,
/// so trimming the slash would cause a redirect loop.
async fn trim_trailing_slashes(request: &mut axum::extract::Request, config: &crate::config::Config) {
    let path = request.uri().path();
    if path.len() <= 1 || !path.ends_with('/') {
        return;
    }

    let trimmed = path.trim_end_matches('/');
    let trimmed = if trimmed.is_empty() { "/" } else { trimmed };

    let decoded = percent_encoding::percent_decode_str(path).decode_utf8_lossy();
    let in_public = config.app.public_path(decoded.trim_start_matches('/'));
    if !decoded.contains("..")
        && tokio::fs::metadata(&in_public)
            .await
            .is_ok_and(|metadata| metadata.is_dir())
    {
        return;
    }

    let path_and_query = request
        .uri()
        .query()
        .map_or_else(|| trimmed.to_owned(), |query| format!("{trimmed}?{query}"));
    let mut parts = request.uri().clone().into_parts();
    if let Ok(path_and_query) = path_and_query.parse() {
        parts.path_and_query = Some(path_and_query);
        if let Ok(uri) = http::Uri::from_parts(parts) {
            *request.uri_mut() = uri;
        }
    }
}

async fn health(app: &App) -> Response {
    match app.part::<super::Boot>().run().await {
        Ok(()) => Html(HEALTHY).into_response(),
        Err(error) => {
            crate::foundation::telemetry::logging(
                &error,
                || tracing::error!(target: REQUEST_TARGET, %error, "the health check failed: the application can't boot"),
            );
            (StatusCode::SERVICE_UNAVAILABLE, Html(UNHEALTHY)).into_response()
        }
    }
}

const HEALTHY: &str = r#"<!DOCTYPE html><html lang="en"><head><meta charset="utf-8"><title>Application up</title>
<style>html{min-height:100%;background:linear-gradient(oklch(84.5% 0.143 164.978),#fff)}</style></head><body></body></html>"#;

const UNHEALTHY: &str = r#"<!DOCTYPE html><html lang="en"><head><meta charset="utf-8"><title>Application down</title>
<style>html{min-height:100%;background:linear-gradient(oklch(70.4% 0.191 22.216),#fff)}</style></head><body></body></html>"#;

#[cfg(test)]
mod tests {
    use std::pin::Pin;
    use std::sync::Arc;
    use std::task::{self, Poll};
    use std::time::Duration;

    use axum::body::{Body, Bytes};
    use http_body::{Body as HttpBody, Frame, SizeHint};
    use tokio::sync::Notify;

    use crate::Application;
    use crate::context::Context;
    use crate::routing::Router;
    use crate::testing::MakesHttpRequests;

    struct Lazy(bool);

    impl HttpBody for Lazy {
        type Data = Bytes;
        type Error = std::convert::Infallible;

        fn poll_frame(
            self: Pin<&mut Self>,
            _cx: &mut task::Context<'_>,
        ) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
            if std::mem::replace(&mut self.get_mut().0, true) {
                return Poll::Ready(None);
            }
            let read_in = if Context::current().is_some() { "ctx" } else { "no!" };
            Poll::Ready(Some(Ok(Frame::data(Bytes::from_static(read_in.as_bytes())))))
        }

        fn size_hint(&self) -> SizeHint {
            SizeHint::with_exact(3)
        }
    }

    #[derive(Default)]
    struct Gate {
        started: Notify,
        released: Notify,
    }

    fn app(gate: &Arc<Gate>) -> Application {
        let gate = Arc::clone(gate);

        Application::configure()
            .replace_env(crate::config::Env::from_iter([("APP_KEY", "")]))
            .with_routing(|routing, _| {
                routing.api(move |route: &mut Router| {
                    route.get("/lazy", || async { Body::new(Lazy(false)) });
                    route.get("/empty", || async { http::StatusCode::NO_CONTENT });
                    route.get("/held", move || {
                        let gate = Arc::clone(&gate);
                        async move {
                            gate.started.notify_one();
                            gate.released.notified().await;
                            "finished"
                        }
                    });
                    route.get("/pending-body", || async {
                        Body::from_stream(futures_util::stream::pending::<Result<Bytes, std::io::Error>>())
                    });
                    route.get("/panicking-body", || async {
                        let chunks = futures_util::stream::iter([false, true]);
                        crate::http::Streamed::new(futures_util::StreamExt::map(chunks, |fail| {
                            assert!(!fail, "the stream broke");
                            "partial"
                        }))
                    });
                });
            })
            .create()
    }

    fn get(uri: &str) -> http::Request<Body> {
        http::Request::get(uri)
            .header("host", "localhost")
            .body(Body::empty())
            .unwrap()
    }

    #[tokio::test]
    async fn bodies_keep_their_length_and_end() {
        let router = app(&Arc::default()).into_router();

        let lazy = tower::ServiceExt::oneshot(router.clone(), get("/api/lazy"))
            .await
            .unwrap();
        assert_eq!(lazy.body().size_hint().exact(), Some(3));
        assert!(!lazy.body().is_end_stream());

        let empty = tower::ServiceExt::oneshot(router, get("/api/empty")).await.unwrap();
        assert!(empty.body().is_end_stream());
    }

    #[tokio::test]
    async fn bodies_of_known_length_are_read_in_the_context() {
        app(&Arc::default())
            .get("/api/lazy")
            .await
            .assert_ok()
            .assert_see("ctx");
    }

    #[tokio::test]
    async fn a_body_that_panics_is_reported_and_fails() {
        let reports = crate::errors::RecordReports::default();
        let mut request = get("/api/panicking-body");
        request.extensions_mut().insert(reports.clone());

        let response = tower::ServiceExt::oneshot(app(&Arc::default()).into_router(), request)
            .await
            .unwrap();
        let body = http_body_util::BodyExt::collect(response.into_body()).await;

        assert!(body.is_err(), "the client can tell the response was cut short");
        let reports = reports.0.lock().unwrap();
        assert_eq!(reports.len(), 1, "{reports:?}");
        let message = reports[0].to_string();
        assert!(message.starts_with(concat!("panic at ", file!(), ":")), "{message}");
        assert!(message.ends_with(": the stream broke"), "{message}");
    }

    #[tokio::test]
    async fn requests_running_when_the_server_begins_to_stop_finish() {
        let gate = Arc::default();
        let app = app(&gate);

        let stop = async {
            gate.started.notified().await;
            app.begin_shutdown();
            gate.released.notify_one();
        };
        let (response, ()) = tokio::join!(app.get("/api/held"), stop);

        response.assert_ok().assert_see("finished");
    }

    #[tokio::test]
    async fn requests_still_running_are_cut_off() {
        let gate = Arc::default();
        let app = app(&gate);

        let cut_off = async {
            gate.started.notified().await;
            app.cut_off_requests();
        };
        let handled = tokio::time::timeout(Duration::from_secs(5), app.get("/api/held"));
        let (response, ()) = tokio::join!(handled, cut_off);

        response
            .expect("the request is cut off")
            .assert_status(503)
            .assert_see("The server stopped before the request finished.");
    }

    #[tokio::test]
    async fn bodies_still_streaming_are_cut_off() {
        let app = app(&Arc::default());
        let router = app.clone().into_router();
        let pending = tower::ServiceExt::oneshot(router.clone(), get("/api/pending-body"))
            .await
            .unwrap();
        let ready = tower::ServiceExt::oneshot(router, get("/api/lazy")).await.unwrap();

        app.cut_off_requests();
        for response in [pending, ready] {
            let body = tokio::time::timeout(
                Duration::from_secs(5),
                http_body_util::BodyExt::collect(response.into_body()),
            )
            .await;

            assert!(body.expect("the body is cut off").is_err());
        }
    }
}
