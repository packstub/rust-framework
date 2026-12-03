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
use crate::context::{App, Context, InContext, Internals, RequestState};
use crate::errors::{Handled, ResponseBoundary};
use crate::http::middleware::TrustProxies;
use crate::http::request::lazy_origin;
use crate::http::request_id::{self, RequestIdInternals};
use crate::http::{ChainLayer, RequestId, call_next};
use crate::session::Flash;

pub(super) struct Kernel {
    pub(super) app: Arc<App>,
    pub(super) proxies: TrustProxies,
    pub(super) health: Option<String>,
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
            // Enforce LimitBody and LimitUploads for framework input and Axum extractors, not Axum's default limit.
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
    Booting(futures_util::future::BoxFuture<'static, Result<Response, Infallible>>),
}

impl<F> Future for BootFuture<F>
where
    F: Future<Output = Result<Response, Infallible>>,
{
    type Output = Result<Response, Infallible>;

    fn poll(self: Pin<&mut Self>, cx: &mut task::Context<'_>) -> Poll<Self::Output> {
        // SAFETY: we never move the inner future out of `self`; both variants are structurally pinned.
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
/// live-reload) runs without allocating a `BoxFuture`.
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
}

impl<F> ScopedFuture<F> {
    const fn new(context: Context, fut: F) -> Self {
        Self {
            context,
            fut: ManuallyDrop::new(fut),
        }
    }
}

impl<F: Future> Future for ScopedFuture<F> {
    type Output = F::Output;

    fn poll(self: Pin<&mut Self>, cx: &mut task::Context<'_>) -> Poll<Self::Output> {
        // SAFETY: `fut` is structurally pinned and never moved out of `self`.
        let this = unsafe { self.get_unchecked_mut() };
        let fut = unsafe { Pin::new_unchecked(&mut *this.fut) };
        this.context.clone().sync_scope(|| fut.poll(cx))
    }
}

impl<F> Drop for ScopedFuture<F> {
    fn drop(&mut self) {
        // SAFETY: `fut` is dropped once here and never accessed again.
        self.context
            .clone()
            .sync_scope(|| unsafe { ManuallyDrop::drop(&mut self.fut) });
    }
}

enum KernelFuture<F> {
    Immediate(Option<Response>),
    Fast {
        fut: ScopedFuture<F>,
        id: Option<RequestId>,
        cut_off: Option<Pin<Box<dyn Future<Output = ()> + Send>>>,
    },
    Slow(BoxFuture<'static, Result<Response, Infallible>>),
}

impl<F> Future for KernelFuture<F>
where
    F: Future<Output = Result<Response, Infallible>>,
{
    type Output = Result<Response, Infallible>;

    fn poll(self: Pin<&mut Self>, cx: &mut task::Context<'_>) -> Poll<Self::Output> {
        // SAFETY: `fut` is structurally pinned and never moved out of `self`.
        match unsafe { self.get_unchecked_mut() } {
            Self::Immediate(response) => Poll::Ready(Ok(response.take().expect("KernelFuture polled after Ready"))),
            Self::Fast { fut, id, cut_off } => {
                if fut.context.is_cut_off() {
                    return Poll::Ready(Ok(cut_off_response(id.take().expect("id taken once"))));
                }
                if let Some(cut_off) = cut_off.as_mut()
                    && cut_off.as_mut().poll(cx).is_ready()
                {
                    return Poll::Ready(Ok(cut_off_response(id.take().expect("id taken once"))));
                }

                // SAFETY: `fut` is structurally pinned inside `self`.
                match unsafe { Pin::new_unchecked(&mut *fut) }.poll(cx) {
                    Poll::Ready(Ok(response)) => {
                        let context = fut.context.clone();
                        let mut response = response.map(|body| InContext::wrap(body, context.clone(), Span::none()));
                        let id = id.take().expect("id taken once");
                        response
                            .headers_mut()
                            .entry(request_id::HEADER_NAME)
                            .or_insert_with(|| id.into_header_value());

                        if response.extensions_mut().remove::<Flash>().is_some() {
                            context.sync_scope(|| {
                                tracing::warn!(
                                    target: REQUEST_TARGET,
                                    "data flashed with a redirect was dropped, since the route has no session; \
                                     flash data needs the `web` middleware group"
                                );
                            });
                        }

                        Poll::Ready(Ok(response))
                    }
                    Poll::Ready(Err(never)) => match never {},
                    Poll::Pending => {
                        let context = &fut.context;
                        let cut_off = cut_off.get_or_insert_with(|| Box::pin(context.cutting_off()));
                        if cut_off.as_mut().poll(cx).is_ready() {
                            return Poll::Ready(Ok(cut_off_response(id.take().expect("id taken once"))));
                        }
                        Poll::Pending
                    }
                }
            }
            Self::Slow(fut) => fut.as_mut().poll(cx),
        }
    }
}

fn cut_off_response(id: RequestId) -> Response {
    let mut response = (
        StatusCode::SERVICE_UNAVAILABLE,
        [(header::CONNECTION, "close")],
        "The server stopped before the request finished.",
    )
        .into_response();
    response
        .headers_mut()
        .entry(request_id::HEADER_NAME)
        .or_insert_with(|| id.into_header_value());
    response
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
            let ready = self.inner.clone();
            let inner = std::mem::replace(&mut self.inner, ready);
            let kernel = Arc::clone(&self.kernel);
            return KernelFuture::Slow(Box::pin(async move { Ok(handle(request, inner, kernel).await) }));
        }

        let id = RequestId::of(request.headers());

        let is_health_check = (request.method() == Method::GET || request.method() == Method::HEAD)
            && self.kernel.health.as_deref() == Some(request.uri().path());

        // Outside local development, the platform's access logs already record each request.
        // Check the subscriber's max level instead of `tracing::enabled!`, which leaks per-layer
        // filter state into the next span or event (tokio-rs/tracing#2519).
        let is_reload_stream = !is_health_check
            && self.kernel.app.config.app.debug
            && request.method() == Method::GET
            && request.uri().path() == crate::view::reload::PATH;
        let quiet = is_health_check || is_reload_stream || !self.kernel.app.config.app.env.is_local();
        let max_level = tracing::level_filters::LevelFilter::current();
        let log_request = if quiet {
            max_level >= tracing::Level::DEBUG
        } else {
            max_level >= tracing::Level::INFO
        };

        if is_health_check
            && !log_request
            && self.kernel.app.part::<super::Boot>().is_ready()
            && request.extensions().get::<RecordRoot>().is_none()
        {
            let mut response = Html(HEALTHY).into_response();
            response
                .headers_mut()
                .entry(request_id::HEADER_NAME)
                .or_insert_with(|| id.into_header_value());
            return KernelFuture::Immediate(Some(response));
        }

        if is_health_check || is_reload_stream || log_request {
            let ready = self.inner.clone();
            let inner = std::mem::replace(&mut self.inner, ready);
            let kernel = Arc::clone(&self.kernel);
            return KernelFuture::Slow(Box::pin(async move {
                Ok(handle_resolved(
                    request,
                    inner,
                    kernel,
                    id,
                    is_health_check,
                    is_reload_stream,
                    quiet,
                    log_request,
                )
                .await)
            }));
        }

        let origin = lazy_origin(request.headers(), request.uri());
        let span = request_span(&mut request, &id, origin.scheme_str());
        if !span.is_disabled() {
            let ready = self.inner.clone();
            let inner = std::mem::replace(&mut self.inner, ready);
            let kernel = Arc::clone(&self.kernel);
            return KernelFuture::Slow(Box::pin(async move {
                Ok(handle_with_span(request, inner, kernel, id, origin, span, quiet, false).await)
            }));
        }

        if let Some(RecordRoot(recorded)) = request.extensions().get::<RecordRoot>() {
            let _ = recorded.set(origin.as_str().to_owned());
        }

        let context = Context::new(
            Arc::clone(&self.kernel.app),
            Some(RequestState::new(&request, origin).with_id(id.as_header_value())),
        );
        if context.is_cut_off() {
            return KernelFuture::Immediate(Some(cut_off_response(id)));
        }

        let fut = context.clone().sync_scope(|| self.inner.call(request));
        KernelFuture::Fast {
            fut: ScopedFuture::new(context, fut),
            id: Some(id),
            cut_off: None,
        }
    }
}

async fn handle<S>(mut request: axum::extract::Request, next: S, kernel: Arc<Kernel>) -> Response
where
    S: Service<axum::extract::Request, Response = Response, Error = Infallible> + Send + 'static,
    S::Future: Send,
{
    trim_trailing_slashes(&mut request, &kernel.app.config).await;

    let id = RequestId::of(request.headers());

    let is_health_check = (request.method() == Method::GET || request.method() == Method::HEAD)
        && kernel.health.as_deref() == Some(request.uri().path());

    let is_reload_stream = !is_health_check
        && kernel.app.config.app.debug
        && request.method() == Method::GET
        && request.uri().path() == crate::view::reload::PATH;
    let quiet = is_health_check || is_reload_stream || !kernel.app.config.app.env.is_local();
    let max_level = tracing::level_filters::LevelFilter::current();
    let log_request = if quiet {
        max_level >= tracing::Level::DEBUG
    } else {
        max_level >= tracing::Level::INFO
    };

    handle_resolved(
        request,
        next,
        kernel,
        id,
        is_health_check,
        is_reload_stream,
        quiet,
        log_request,
    )
    .await
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal slow-path helper shared with KernelService"
)]
async fn handle_resolved<S>(
    mut request: axum::extract::Request,
    next: S,
    kernel: Arc<Kernel>,
    id: RequestId,
    is_health_check: bool,
    is_reload_stream: bool,
    quiet: bool,
    log_request: bool,
) -> Response
where
    S: Service<axum::extract::Request, Response = Response, Error = Infallible> + Send + 'static,
    S::Future: Send,
{
    let origin = lazy_origin(request.headers(), request.uri());

    // Load balancers poll the health check, and the reload stream stays open, so neither is worth a span.
    // Built-in log channels read request metadata from `Context` lazily on log events, so when no
    // OpenTelemetry or custom layer listens for `request` spans, `request_span` returns `Span::none()`.
    let span = if is_health_check || is_reload_stream {
        Span::none()
    } else {
        request_span(&mut request, &id, origin.scheme_str())
    };

    if is_health_check || is_reload_stream {
        return handle_special(request, kernel, id, origin, span, is_health_check, quiet, log_request).await;
    }

    handle_with_span(request, next, kernel, id, origin, span, quiet, log_request).await
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal slow-path helper for health and reload endpoints"
)]
async fn handle_special(
    request: axum::extract::Request,
    kernel: Arc<Kernel>,
    id: RequestId,
    origin: crate::context::LazyOrigin,
    span: Span,
    is_health_check: bool,
    quiet: bool,
    log_request: bool,
) -> Response {
    if let Some(RecordRoot(recorded)) = request.extensions().get::<RecordRoot>() {
        let _ = recorded.set(origin.as_str().to_owned());
    }

    let context = Context::new(
        Arc::clone(&kernel.app),
        Some(RequestState::new(&request, origin).with_id(id.as_header_value())),
    );

    let line = log_request.then(|| RequestLine {
        context: context.clone(),
        span: span.clone(),
        started: Some(Instant::now()),
        quiet,
        status: CLIENT_CLOSED_REQUEST,
    });

    let response = if is_health_check {
        health(&kernel.app).await
    } else {
        crate::view::reload::stream(&context).map(|body| InContext::wrap(body, context.clone(), span.clone()))
    };

    finish_slow_response(response, context, id, &span, false, line)
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal slow-path helper shared with KernelService"
)]
async fn handle_with_span<S>(
    request: axum::extract::Request,
    next: S,
    kernel: Arc<Kernel>,
    id: RequestId,
    origin: crate::context::LazyOrigin,
    span: Span,
    quiet: bool,
    log_request: bool,
) -> Response
where
    S: Service<axum::extract::Request, Response = Response, Error = Infallible> + Send + 'static,
    S::Future: Send,
{
    let has_span = !span.is_disabled();

    if let Some(RecordRoot(recorded)) = request.extensions().get::<RecordRoot>() {
        let _ = recorded.set(origin.as_str().to_owned());
    }

    let context = Context::new(
        Arc::clone(&kernel.app),
        Some(RequestState::new(&request, origin).with_id(id.as_header_value())),
    );

    let line = (has_span || log_request).then(|| RequestLine {
        context: context.clone(),
        span: span.clone(),
        started: log_request.then(Instant::now),
        quiet,
        status: CLIENT_CLOSED_REQUEST,
    });

    let scoped = context.clone().scope(call_next(next, request));
    let response = if has_span {
        race_cut_off(&context, scoped.instrument(span.clone())).await
    } else {
        race_cut_off(&context, scoped).await
    };
    let response = match response {
        Some(response) => response.map(|body| InContext::wrap(body, context.clone(), span.clone())),
        None => (
            StatusCode::SERVICE_UNAVAILABLE,
            [(header::CONNECTION, "close")],
            "The server stopped before the request finished.",
        )
            .into_response(),
    };

    finish_slow_response(response, context, id, &span, has_span, line)
}

fn finish_slow_response(
    mut response: Response,
    context: Context,
    id: RequestId,
    span: &Span,
    has_span: bool,
    mut line: Option<RequestLine>,
) -> Response {
    response
        .headers_mut()
        .entry(request_id::HEADER_NAME)
        .or_insert_with(|| id.into_header_value());

    if response.extensions_mut().remove::<Flash>().is_some() {
        let _entered = has_span.then(|| span.enter());
        context.sync_scope(|| {
            tracing::warn!(
                target: REQUEST_TARGET,
                "data flashed with a redirect was dropped, since the route has no session; \
                 flash data needs the `web` middleware group"
            );
        });
    }

    let status = response.status().as_u16();
    if has_span {
        let _entered = span.enter();
        span.record("http.response.status_code", i64::from(status));
        if response.status().is_server_error() {
            match response.extensions().get::<Handled>() {
                Some(handled) => super::telemetry::fail(span, &*handled.error),
                None => super::telemetry::fail(span, &super::telemetry::Summary::server_status(response.status())),
            }
        }
    }

    let Some(mut line) = line.take() else {
        return response;
    };

    // The server drops the body of a response that can't have one unread...
    if matches!(status, 100..=199 | 204 | 304) {
        line.status = status;
    }
    response.map(|body| Body::new(Logged { body, line, status }))
}

/// Race `fut` against the shutdown cut-off without subscribing to the shutdown watch channel
/// unless `fut` actually suspends.
async fn race_cut_off<F>(context: &Context, fut: F) -> Option<Response>
where
    F: Future<Output = Response>,
{
    tokio::pin!(fut);
    let mut cut_off: Option<Pin<Box<dyn Future<Output = ()> + Send>>> = None;

    std::future::poll_fn(|cx| {
        if context.is_cut_off() {
            return Poll::Ready(None);
        }
        if let Some(cut_off) = cut_off.as_mut()
            && cut_off.as_mut().poll(cx).is_ready()
        {
            return Poll::Ready(None);
        }
        match fut.as_mut().poll(cx) {
            Poll::Ready(response) => Poll::Ready(Some(response)),
            Poll::Pending => {
                let cut_off = cut_off.get_or_insert_with(|| Box::pin(context.cutting_off()));
                if cut_off.as_mut().poll(cx).is_ready() {
                    return Poll::Ready(None);
                }
                Poll::Pending
            }
        }
    })
    .await
}

/// The request's span, which its handler, its log lines, and its OpenTelemetry trace run in.
fn request_span(request: &mut axum::extract::Request, id: &RequestId, scheme: &str) -> Span {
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
        super::telemetry::continue_trace(&span, request.headers());
        request
            .extensions_mut()
            .insert(super::telemetry::RequestSpan(span.clone()));
    }

    span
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
            // In the request's context, so the line carries its request metadata, values, and Laravel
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
        // End the OpenTelemetry span now so detached `task::background` work holding a parent
        // handle doesn't inflate the HTTP request span's duration.
        if !self.span.is_disabled() {
            super::telemetry::end_now(&self.span);
        }
    }
}

/// A response's body that writes the request's line once the body ends. A body that fails ends the
/// response on the server's side, so its line keeps the response's status.
struct Logged {
    body: Body,
    line: RequestLine,
    status: u16,
}

impl HttpBody for Logged {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(self: Pin<&mut Self>, cx: &mut task::Context<'_>) -> Poll<Option<Result<Frame<Bytes>, axum::Error>>> {
        let this = self.get_mut();
        let polled = Pin::new(&mut this.body).poll_frame(cx);
        if matches!(polled, Poll::Ready(None | Some(Err(_)))) {
            this.line.status = this.status;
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
        // The server stops polling a body that reports its end, such as an empty one or the last
        // frame of one with a known length.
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
    use std::sync::Arc;
    use std::time::Duration;

    use tokio::sync::Notify;

    use std::pin::Pin;
    use std::task::{self, Poll};

    use axum::body::{Body, Bytes};
    use http_body::{Body as HttpBody, Frame, SizeHint};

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
