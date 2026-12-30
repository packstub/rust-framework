//! `laravel::task`, which the `laravel-rust` package documents.

mod fake;
#[doc(hidden)]
pub mod ticks;

use std::fmt;
use std::future::{Future, IntoFuture};
use std::time::Duration;

use futures_util::StreamExt;
use futures_util::future::Either;
use futures_util::stream::FuturesUnordered;
use jiff::ZonedDateTimeArithmetic;
use tokio::runtime::Handle;
use tokio::task::JoinHandle;
use tracing::Instrument;

use crate::context::{Context, Internals};
use crate::errors::panic;
use crate::foundation::shutdown::Background;
use crate::{Error, Result};

use self::fake::FakedSleep;
pub use self::fake::{SleepFake, SleepFakes, fake_sleep};
pub use self::ticks::{Tick, Ticks};
pub use tokio::{join, select, try_join};

/// Runs `operation` for each item in `items`, with at most `limit` operations in flight at once,
/// and returns their results in the order of `items`.
///
/// The operations run concurrently within the calling task, so `operation` may borrow local
/// variables and shares the caller's application context and tracing span. As soon as one
/// operation finishes, the next item starts.
///
/// If an operation returns `Err`, `map` stops starting new items, drops the other in-flight
/// futures to cancel them, and returns that error.
///
/// ```no_run
/// use laravel::http::client;
/// use laravel::task;
/// use serde_json::Value;
///
/// # async fn example() -> laravel::Result<Vec<Value>> {
/// let orgs = ["laravel", "rust-lang", "tokio-rs"];
///
/// let profiles = task::map(orgs, 5, async |org| {
///     client::get("https://api.github.com/orgs/{org}")
///         .url_parameters([("org", org)])
///         .await?
///         .json::<Value>()
/// })
/// .await?;
/// # Ok(profiles) }
/// ```
///
/// # Errors
///
/// Returns the first error returned by `operation`.
///
/// # Panics
///
/// Panics if `limit` is `0`.
#[track_caller]
pub fn map<I, T, R, E, F, Fut>(
    items: I,
    limit: usize,
    mut operation: F,
) -> impl Future<Output = std::result::Result<Vec<R>, E>>
where
    I: IntoIterator<Item = T>,
    F: FnMut(T) -> Fut,
    Fut: Future<Output = std::result::Result<R, E>>,
{
    assert!(
        limit >= 1,
        "task::map: the limit is 0, but it must be at least 1, such as 5"
    );

    async move {
        async fn indexed<Fut: Future>(index: usize, future: Fut) -> (usize, Fut::Output) {
            (index, future.await)
        }

        let mut iter = items.into_iter().enumerate();
        let mut in_flight = FuturesUnordered::new();
        let mut results: Vec<Option<R>> = Vec::new();

        for (index, item) in iter.by_ref().take(limit) {
            results.push(None);
            in_flight.push(indexed(index, operation(item)));
        }

        while let Some((index, outcome)) = in_flight.next().await {
            let value = outcome?;
            results[index] = Some(value);

            if let Some((next_index, item)) = iter.next() {
                results.push(None);
                in_flight.push(indexed(next_index, operation(item)));
            }
        }

        Ok(results
            .into_iter()
            .map(|slot| slot.expect("every started future completed"))
            .collect())
    }
}

/// Runs `future` with a time limit, such as `3.seconds()`, and returns its output.
///
/// `future` may be anything you can `.await`, such as a request builder. The limit starts when you
/// call `timeout`. If the future doesn't finish in time, `timeout` drops it, which cancels the work
/// at the `.await` it was waiting on.
///
/// `timeout` wraps the output in a `Result`, so a fallible future needs two `?`. The first `?`
/// handles the time limit, and the second handles the future's own error.
///
/// ```no_run
/// use laravel::http::client;
/// use laravel::task;
/// use laravel::time::ToSpan;
///
/// # async fn example() -> laravel::Result<()> {
/// let response = task::timeout(3.seconds(), client::get("https://rates.example.com/latest")).await??;
/// # Ok(()) }
/// ```
///
/// # Errors
///
/// Fails with [`TimedOut`], a `504 Gateway Timeout` error, when the future doesn't finish within
/// the limit.
pub fn timeout<F: IntoFuture>(
    limit: impl Into<ZonedDateTimeArithmetic>,
    future: F,
) -> impl Future<Output = Result<F::Output>> {
    let limit = crate::clock::exact_duration(limit);
    let limited = tokio::time::timeout(limit, future);

    async move { limited.await.map_err(|_| Error::new(504, TimedOut { limit })) }
}

/// Waits for `span`, such as `500.milliseconds()`, without blocking the thread.
///
/// Other requests and tasks keep running while the caller waits. The wait starts when you call
/// `sleep`. In a test, [`fake_sleep`] skips the wait and records its duration.
///
/// ```no_run
/// use laravel::task;
/// use laravel::time::ToSpan;
///
/// # async fn example() {
/// task::sleep(500.milliseconds()).await;
/// # }
/// ```
pub fn sleep(span: impl Into<ZonedDateTimeArithmetic>) -> impl Future<Output = ()> + Send + Sync + 'static {
    let duration = crate::clock::exact_duration(span);

    match FakedSleep::active() {
        Some(fake) => Either::Left(fake.sleep(duration.into())),
        None => Either::Right(tokio::time::sleep(duration)),
    }
}

/// The error for an operation that didn't finish within the limit that [`timeout`] gave it.
///
/// Match it with `error.is::<TimedOut>()`. When a handler returns this error, the response is
/// `504 Gateway Timeout`.
#[derive(Debug)]
pub struct TimedOut {
    limit: Duration,
}

impl TimedOut {
    /// Returns the limit that the operation exceeded.
    #[must_use]
    pub fn limit(&self) -> crate::time::ExactDuration {
        self.limit.into()
    }
}

impl fmt::Display for TimedOut {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "the operation didn't finish within {:?}", self.limit)
    }
}

impl std::error::Error for TimedOut {}

/// Spawns an async task with the caller's context and tracing span.
///
/// Returns Tokio's [`JoinHandle`], which resolves to the task's output.
///
/// The task shares the caller's context, including its values and `once` memos, rather than
/// copying it. Errors and unwind panics come back through the handle, and nothing reports them.
/// Dropping the handle detaches the task but doesn't cancel it. The server's graceful shutdown
/// doesn't wait for the task, so use [`background`] for fire-and-forget work that shutdown waits
/// for.
///
/// # Panics
///
/// Panics outside an application context, and without a Tokio runtime.
///
/// ```no_run
/// async fn example() -> laravel::Result<String> {
///     let handle = laravel::task::spawn(async { laravel::url::to("/users") });
///
///     Ok(handle.await?)
/// }
/// ```
#[track_caller]
pub fn spawn<F>(future: F) -> JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    let context = Context::expect("laravel::task::spawn()");

    tokio::spawn(context.scope(future).instrument(tracing::Span::current()))
}

/// Runs a synchronous closure on Tokio's blocking pool, with the caller's context and tracing
/// span.
///
/// Returns Tokio's [`JoinHandle`], which resolves to the closure's return value.
///
/// The closure shares the caller's context, and unwind panics come back through the handle. Once
/// the closure starts, nothing can abort it, even if the caller times out or drops the handle.
/// For CPU-heavy work, limit how many closures run at once. For ordinary async I/O, use an async
/// task instead. Server shutdown doesn't wait for this work.
///
/// # Panics
///
/// Panics outside an application context, and without a Tokio runtime.
///
/// ```no_run
/// async fn example() -> laravel::Result<String> {
///     let name = laravel::task::spawn_blocking(|| laravel::config().app.name.clone()).await?;
///
///     Ok(name)
/// }
/// ```
#[track_caller]
pub fn spawn_blocking<F, T>(function: F) -> JoinHandle<T>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    let context = Context::expect("laravel::task::spawn_blocking()");
    let span = tracing::Span::current();

    tokio::task::spawn_blocking(move || span.in_scope(|| context.sync_scope(function)))
}

/// Starts best-effort async work and reports its errors and unwind panics.
///
/// The work starts right away and shares the caller's context and tracing span. `Ok` means that
/// the work started, not that it finished. The error handler reports the work's error or
/// panic.
///
/// During graceful shutdown, the server waits for work that has started, and
/// [`Application::run`](crate::Application::run) waits once its console command finishes. Both
/// cancel the work at the shutdown deadline. Nested command invocations, test command
/// invocations, and custom runtimes don't wait for the work.
///
/// The work doesn't wait until the response is sent, and it isn't durable. Nothing retries it,
/// and nothing runs it after the process exits. For work that must happen, dispatch a
/// [queued job](crate::queue) instead.
///
/// # Errors
///
/// Fails without a Tokio runtime, and when the application has begun to shut down.
///
/// # Panics
///
/// Panics outside an application context.
///
/// ```no_run
/// async fn example() -> laravel::Result<()> {
///     laravel::task::background(async {
///         let url = laravel::url::to("/users");
///         tracing::info!(%url, "background work");
///
///         Ok(())
///     })?;
///
///     Ok(())
/// }
/// ```
#[track_caller]
pub fn background(future: impl Future<Output = Result<()>> + Send + 'static) -> Result<()> {
    let context = Context::expect("laravel::task::background()");
    let (runtime, work) = admit(&context, Context::background, "background tasks")?;

    run_background(context, &runtime, work, future);

    Ok(())
}

/// Find the runtime and admit background work with `admission`: `Context::background` for work
/// that starts now, or `Context::committed_work` for cleanup or follow-up work that must finish
/// after what it follows already happened (such as committed-transaction callbacks or releasing a
/// dropped cache lock).
///
/// # Errors
///
/// Fails outside a Tokio runtime, and with a 503 while the application is shutting down.
pub fn admit(
    context: &Context,
    admission: fn(&Context) -> Option<Background>,
    work: &str,
) -> Result<(Handle, Background)> {
    let runtime = Handle::try_current()
        .map_err(|error| crate::error::fail(format!("{work} can't run without a Tokio runtime: {error}")))?;
    let admitted = admission(context).ok_or_else(|| {
        crate::abort_with(
            503,
            format!("{work} can't start while the application is shutting down"),
        )
    })?;

    Ok((runtime, admitted))
}

pub fn run_background(
    context: Context,
    runtime: &Handle,
    work: Background,
    future: impl Future<Output = Result<()>> + Send + 'static,
) {
    // Nothing awaits background work, so it belongs to no factory, no transaction, and its own
    // finish queue...
    let context = context.without_factory().with_own_finish();
    #[cfg(feature = "database")]
    let context = context.without_database_transaction();
    let cut_off = context.cutting_off();
    let span = tracing::info_span!("background", otel.status_code = tracing::field::Empty);
    runtime.spawn(
        context
            .clone()
            .scope(async move {
                let _work = work;
                tokio::pin!(cut_off);
                let result = tokio::select! {
                    biased;
                    () = &mut cut_off => {
                        context.close_finish();
                        return;
                    }
                    result = panic::catch(future) => result,
                };

                if let Err(error) = result {
                    crate::foundation::telemetry::fail(&tracing::Span::current(), &error);
                    context.report(error);
                }

                if let Some(finish) = context.finish() {
                    tokio::select! {
                        biased;
                        () = &mut cut_off => {}
                        () = finish => {}
                    }
                }
            })
            .instrument(span),
    );
}
