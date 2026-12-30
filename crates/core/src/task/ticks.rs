use std::fmt;
use std::panic::Location;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use jiff::ZonedDateTimeArithmetic;
use tokio::task::JoinHandle;
use tracing::Instrument;

use crate::Result;
use crate::container::{self, BoxedCall, Callback, CallbackResult, Requirement};
use crate::context::{App, Context, Internals};
use crate::errors::cloud::{self, Execution};
use crate::errors::panic;
use crate::foundation::Host;
use crate::time::ExactDuration;

/// The ticks that the application runs in its long-lived processes.
///
/// A tick is a callback that repeats at an interval in each process, such as flushing counters
/// buffered in memory or refreshing feature flags. Define ticks with
/// [`ApplicationBuilder::with_ticks`](crate::foundation::ApplicationBuilder::with_ticks) or
/// [`Registrar::ticks`](crate::container::Registrar::ticks). The server, each `queue:work`
/// worker, and each command with the `with_ticks` option of [`command`](crate::console::command) run
/// them. A tick's [`when`](Tick::when) condition limits it to some of those processes. Other
/// console commands and tests don't run ticks, but a test may run one tick with
/// [`Application::tick`](crate::Application::tick).
///
/// Each tick runs in a context of its own, where `resolve`, `config`, and `once` work as they do
/// in a request. Its log lines carry a `tick` span with the tick's name, whatever the log level.
/// Creating the application fails with `StartupError::Ticks` when a tick has a zero interval, a
/// jitter as long as its interval, an empty name, or an unregistered service, and when two ticks
/// share a name.
///
/// When the process stops, it stops starting ticks and waits for the requests or jobs,
/// background work, and ticks in progress. Then it runs the
/// [`run_on_shutdown`](Tick::run_on_shutdown) ticks. At the shutdown deadline, the process cuts
/// off any tick that is still running.
///
/// ```
/// use laravel::container::Inject;
/// use laravel::time::ToSpan;
/// # pub struct ViewCounts;
/// # impl ViewCounts { async fn flush(&self) -> laravel::Result<()> { Ok(()) } }
///
/// async fn flush_view_counts(counts: Inject<ViewCounts>) -> laravel::Result<()> {
///     counts.flush().await
/// }
///
/// laravel::Application::configure().with_ticks(|ticks, _| {
///     ticks.every(10.seconds(), flush_view_counts).name("flush-view-counts").run_on_shutdown();
/// });
/// ```
#[derive(Default)]
pub struct Ticks {
    ticks: Vec<Tick>,
}

/// A callback that repeats at an interval in the application's long-lived processes, added with
/// [`Ticks::every`].
pub struct Tick {
    name: Option<String>,
    description: String,
    interval: Duration,
    jitter: Duration,
    immediately: bool,
    run_on_shutdown: bool,
    condition: Option<Condition>,
    dependencies: Vec<Requirement>,
    call: BoxedCall,
}

type Condition = Box<dyn Fn(&Host) -> bool + Send + Sync>;

impl Ticks {
    /// Runs a callback every `interval`, such as `10.seconds()` with
    /// [`ToSpan`](crate::time::ToSpan) in scope.
    ///
    /// The interval counts from when the previous tick finishes, so ticks never overlap. The
    /// callback is an async function or closure that returns `()` or `laravel::Result<()>`. It may
    /// take `Inject<T>` services and `Section<T>` config sections, which the container resolves
    /// on each tick. The error handler reports the callback's errors and panics, and the next
    /// tick runs as usual.
    ///
    /// Returns the [`Tick`], so you can name and configure it.
    #[track_caller]
    pub fn every<H, Args>(&mut self, interval: impl Into<ZonedDateTimeArithmetic>, callback: H) -> &mut Tick
    where
        H: Callback<Args>,
        H::Output: CallbackResult,
    {
        self.ticks.push_mut(Tick {
            name: None,
            description: container::describe::<H>(Location::caller()),
            interval: crate::clock::exact_duration(interval),
            jitter: Duration::ZERO,
            immediately: false,
            run_on_shutdown: false,
            condition: None,
            dependencies: H::dependencies(),
            call: container::boxed(callback),
        })
    }

    fn named(&self, name: &str) -> Option<&Tick> {
        self.ticks.iter().find(|tick| tick.name.as_deref() == Some(name))
    }
}

impl Tick {
    /// Names the tick, for its log lines and for [`Application::tick`](crate::Application::tick).
    ///
    /// Without a name, a function tick is named by the function's path, and a closure tick by
    /// where it's added. Two ticks with the same name stop the application from starting, so a
    /// package should start its ticks' names with the package's name, as in `flags:refresh`.
    pub fn name(&mut self, name: impl Into<String>) -> &mut Self {
        self.name = Some(name.into());
        self
    }

    /// Runs the first tick as soon as the process starts, rather than one interval later.
    ///
    /// The server takes requests, and a worker takes jobs, without waiting for the first tick to
    /// finish.
    pub const fn immediately(&mut self) -> &mut Self {
        self.immediately = true;
        self
    }

    /// Varies each wait between ticks by a random amount up to `jitter`, longer or shorter than
    /// the interval, so processes started together don't all tick at once.
    ///
    /// The jitter must be shorter than the interval.
    pub fn jitter(&mut self, jitter: impl Into<ZonedDateTimeArithmetic>) -> &mut Self {
        self.jitter = crate::clock::exact_duration(jitter);
        self
    }

    /// Runs the tick once more when the process stops, so the data that requests or jobs
    /// buffered isn't lost.
    ///
    /// This last tick runs after the requests or jobs in progress and their background work
    /// finish. The `server` section's `shutdown_timeout` limits how long it may run.
    pub const fn run_on_shutdown(&mut self) -> &mut Self {
        self.run_on_shutdown = true;
        self
    }

    /// Runs the tick only when `condition` returns `true` for the process's [`Host`].
    ///
    /// The condition runs before each tick, including the last one that
    /// [`run_on_shutdown`](Self::run_on_shutdown) adds, in the tick's context, so `config()` works
    /// inside it. When it returns `false`, the tick waits one more interval. Calling `when` again
    /// replaces the condition. [`Application::tick`](crate::Application::tick) runs the tick
    /// without checking it.
    ///
    /// ```
    /// use laravel::foundation::Host;
    /// use laravel::time::ToSpan;
    ///
    /// laravel::Application::configure().with_ticks(|ticks, _| {
    ///     ticks.every(10.seconds(), || async {}).name("flush-view-counts").when(|host| host.is_server());
    ///     ticks
    ///         .every(10.seconds(), || async {})
    ///         .name("flush-priority-metrics")
    ///         .when(|host| matches!(host, Host::Worker { queues, .. } if queues.iter().any(|queue| queue == "high")));
    /// });
    /// ```
    pub fn when(&mut self, condition: impl Fn(&Host) -> bool + Send + Sync + 'static) -> &mut Self {
        self.condition = Some(Box::new(condition));
        self
    }

    fn label(&self) -> &str {
        self.name.as_deref().unwrap_or(&self.description)
    }

    fn validate(&self) -> Result<(), String> {
        if self.name.as_deref() == Some("") {
            return Err("its name must not be empty".to_owned());
        }
        if self.interval.is_zero() {
            return Err("its interval must be longer than zero".to_owned());
        }
        if self.jitter >= self.interval {
            return Err(format!(
                "its jitter of {} must be shorter than its interval of {}",
                ExactDuration::from(self.jitter),
                ExactDuration::from(self.interval)
            ));
        }
        Ok(())
    }

    fn wait(&self) -> Duration {
        let jitter = u64::try_from(self.jitter.as_millis()).unwrap_or(u64::MAX);
        if jitter == 0 {
            return self.interval;
        }

        let offset = getrandom::u64().unwrap_or_default() % (2 * jitter + 1);
        self.interval
            .saturating_add(Duration::from_millis(offset))
            .saturating_sub(self.jitter)
    }

    async fn run(&self, app: &Arc<App>) -> Result<()> {
        let span = self.span();
        let outcome = Context::new(Arc::clone(app), None)
            .run_work(panic::catch((self.call)()))
            .instrument(span.clone())
            .await;
        if let Err(error) = &outcome {
            crate::foundation::telemetry::fail(&span, error);
        }

        outcome
    }

    async fn run_and_report(&self, app: &Arc<App>, host: &Host, execution: Option<&Arc<Execution>>) {
        let context = Context::new(Arc::clone(app), None);
        // The tick's own context doesn't know the command that hosts it...
        if let Some(execution) = execution {
            let _ = context.local::<cloud::Running>().0.set(Arc::clone(execution));
        }
        let span = self.span();

        context
            .clone()
            .run_work(async {
                let run = panic::catch(async {
                    if self.condition.as_ref().is_none_or(|condition| condition(host)) {
                        (self.call)().await
                    } else {
                        Ok(())
                    }
                });
                if let Err(error) = run.await {
                    crate::foundation::telemetry::fail(&tracing::Span::current(), &error);
                    context.report(error);
                }
            })
            .instrument(span)
            .await;
    }

    fn span(&self) -> tracing::Span {
        let label = self.label();
        tracing::info_span!(
            target: crate::foundation::telemetry::TICK_TARGET,
            "tick",
            tick = label,
            otel.name = label,
            sentry.name = label,
            sentry.op = "tick",
            otel.status_code = tracing::field::Empty,
        )
    }
}

impl fmt::Debug for Ticks {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(&self.ticks).finish()
    }
}

impl fmt::Debug for Tick {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Tick")
            .field("name", &self.label())
            .field("interval", &self.interval)
            .field("jitter", &self.jitter)
            .field("immediately", &self.immediately)
            .field("run_on_shutdown", &self.run_on_shutdown)
            .field("when", &self.condition.is_some())
            .finish_non_exhaustive()
    }
}

fn registered(app: &App) -> Arc<Ticks> {
    app.services
        .built::<Ticks>()
        .expect("the application registers its ticks")
}

pub fn validate(ticks: &Ticks) -> Result<(), String> {
    for (index, tick) in ticks.ticks.iter().enumerate() {
        tick.validate()
            .map_err(|error| format!("tick `{}`: {error}", tick.label()))?;

        if let Some(name) = &tick.name
            && ticks.ticks[..index]
                .iter()
                .any(|other| other.name.as_ref() == Some(name))
        {
            return Err(format!("two ticks are named `{name}`: give each a name of its own"));
        }
    }
    Ok(())
}

pub fn check_dependencies(app: &App) -> Result<(), String> {
    for tick in &registered(app).ticks {
        app.services
            .require(&tick.dependencies, &format!("the tick `{}`", tick.label()))?;
    }
    Ok(())
}

/// The application's tick loops, once its process starts them, which the application holds as
/// a part.
#[derive(Debug, Default)]
pub struct Ticking(Mutex<Option<Running>>);

impl Ticking {
    /// Stops the tick loops, then runs the shutdown ticks once the process has started any.
    pub async fn finish(&self, app: &Arc<App>) {
        let running = self.0.lock().unwrap_or_else(PoisonError::into_inner).take();
        if let (Some(running), Some(host)) = (running, app.host.get()) {
            let last = running.ticks.ticks.iter().filter(|tick| tick.run_on_shutdown);
            futures_util::future::join_all(last.map(|tick| tick.run_and_report(app, host, running.execution.as_ref())))
                .await;
        }
    }
}

#[derive(Debug)]
struct Running {
    ticks: Arc<Ticks>,
    execution: Option<Arc<Execution>>,
    loops: Vec<JoinHandle<()>>,
}

/// Records `host` as the kind of process that runs `context`'s application and starts its ticks.
/// `Application::run` and the server run the shutdown ticks once they finish.
///
/// An application starts its ticks once, so a worker that a scheduled task starts inside another
/// host leaves that host's ticks alone.
pub fn start(context: &Context, host: Host) {
    let app = context.app();
    if app.host.set(host).is_err() {
        return;
    }
    let ticks = registered(app);
    let execution = Execution::current();
    let loops = (0..ticks.ticks.len())
        .map(|index| tokio::spawn(repeat(Arc::clone(&ticks), index, Arc::clone(app), execution.clone())))
        .collect();

    *app.part::<Ticking>().0.lock().unwrap_or_else(PoisonError::into_inner) = Some(Running {
        ticks,
        execution,
        loops,
    });
}

impl Drop for Running {
    fn drop(&mut self) {
        for repeating in &self.loops {
            repeating.abort();
        }
    }
}

async fn repeat(ticks: Arc<Ticks>, index: usize, app: Arc<App>, execution: Option<Arc<Execution>>) {
    let tick = &ticks.ticks[index];
    let host = app.host.get().expect("the host is set before ticks start").clone();
    let stopping = app.shutdown.begun();
    tokio::pin!(stopping);

    let mut wait = if tick.immediately { Duration::ZERO } else { tick.wait() };
    loop {
        tokio::select! {
            biased;
            () = &mut stopping => return,
            () = tokio::time::sleep(wait) => {}
        }

        let Some(_work) = app.shutdown.background() else {
            return;
        };
        tokio::select! {
            biased;
            () = app.shutdown.cutting_off() => return,
            () = tick.run_and_report(&app, &host, execution.as_ref()) => {}
        }

        wait = tick.wait();
    }
}

pub async fn run_named(app: &Arc<App>, name: &str) -> Option<Result<()>> {
    let ticks = registered(app);
    let tick = ticks.named(name)?;

    Some(tick.run(app).await)
}
