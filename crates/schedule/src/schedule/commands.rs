use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use comfy_table::Cell;
use futures_util::stream::{FuturesUnordered, StreamExt};
use jiff::{Timestamp, Unit, ZonedDateTime};
use serde::Serialize;
use tokio::sync::OnceCell;
use tokio::time::Instant;
use tracing::Instrument;

use super::events::{ScheduledTaskFailed, ScheduledTaskFinished, ScheduledTaskSkipped, ScheduledTaskStarting};
use super::task::cache_store;
use super::{Schedule, Task, TaskResult};
use crate::Result;
use crate::cache::Lock;
use crate::config::cache::StoreConfig;
use crate::console::markup::clean;
use crate::console::theme::elapsed;
use crate::console::{Commands, Console, ConsoleInternals as _, Invoke, clap, trap_stop};
use crate::container::Inject;
use crate::context::{Context, Internals};
use crate::errors::panic;
use crate::event;
use crate::foundation::telemetry::untraced;

pub fn register(commands: &mut Commands) {
    commands
        .add::<Run>()
        .add::<List>()
        .add::<Work>()
        .add::<ClearCache>()
        .add::<Interrupt>();
}

const INTERRUPT: &str = "laravel:schedule-interrupt";

/// How often a run with sub-minute tasks checks for `schedule:interrupt`'s signal.
const INTERRUPT_POLL: Duration = Duration::from_secs(1);

/// How long the signal stays in the cache, well past the end of every run it interrupts.
const INTERRUPT_KEPT_FOR: Duration = Duration::from_hours(1);

/// Interrupt the current scheduler run.
#[derive(clap::Parser)]
#[command(name = "schedule:interrupt")]
struct Interrupt;

#[crate::console::command]
impl Interrupt {
    async fn handle(self, schedule: Inject<Schedule>, console: &mut Console) -> Result<()> {
        let cache = &crate::config().cache;
        let name = schedule.cache_store.as_deref().unwrap_or(&cache.default);
        match cache.stores.get(name) {
            Some(StoreConfig::Discard) => {
                return Err(crate::error::fail(format!(
                    "the cache store `{name}` keeps nothing, so no scheduler would see this; set `CACHE_STORE` to \
                     a shared store, such as `database` or `redis`, or call `use_cache` with one"
                )));
            }
            Some(StoreConfig::Memory) => console.warn(format!(
                "Cache store `{name}` only reaches this process. Set `CACHE_STORE` to a shared store, such as \
                 `database`, or call `use_cache` with one."
            )),
            _ => {}
        }

        cache_store(schedule.cache_store.as_deref())?
            .put(INTERRUPT, crate::str::uuid7().to_string(), INTERRUPT_KEPT_FOR)
            .await?;
        console.success("Interrupt signal sent.");
        Ok(())
    }
}

/// `schedule:interrupt`'s signal, as one run sees it: a new value since the run first read it.
struct InterruptSignal {
    store: Option<String>,
    /// The value at the run's first successful read, or `None` before it.
    started_with: Option<Option<String>>,
    received: bool,
}

impl InterruptSignal {
    const fn new(store: Option<String>) -> Self {
        Self {
            store,
            started_with: None,
            received: false,
        }
    }

    async fn check(&mut self) {
        let read = panic::catch(async { cache_store(self.store.as_deref())?.get::<String>(INTERRUPT).await }).await;
        match (read, &self.started_with) {
            (Ok(value), None) => self.started_with = Some(value),
            // Only a new signal interrupts, not one that expired or `cache:clear` removed...
            (Ok(value), Some(started_with)) => self.received |= value.is_some() && value != *started_with,
            (Err(error), _) => crate::foundation::telemetry::logging(&error, || {
                tracing::warn!(
                    target: crate::foundation::telemetry::SCHEDULE_TARGET,
                    %error,
                    "The scheduler couldn't read the interrupt signal from the cache"
                )
            }),
        }
    }
}

/// Run due scheduled tasks.
#[derive(clap::Parser)]
#[command(name = "schedule:run")]
struct Run {
    /// Say nothing when no task is due, as `schedule:work` runs it every minute.
    #[arg(long, hide = true)]
    silent_when_idle: bool,
}

#[crate::console::command]
impl Run {
    async fn handle(self, schedule: Inject<Schedule>, console: &mut Console) -> Result<u8> {
        let context = Context::expect("the `schedule:run` command");
        let mut stop = trap_stop(console)?;
        let now = crate::now().timestamp();
        let deadline = Instant::now() + remaining_minute(now);

        let due: Vec<_> = schedule
            .tasks
            .iter()
            .enumerate()
            .filter_map(|(index, task)| task.is_due(now, context.config()).then_some(index))
            .collect();
        if due.is_empty() && !self.silent_when_idle {
            console.info("No scheduled tasks are due.");
        }

        let invocation = Invocation {
            invoke: Invoke::current(),
            context: context.clone(),
            schedule: schedule.clone(),
            elections: schedule.tasks.iter().map(|_| OnceCell::new()).collect(),
            minute: now,
            captured: console.is_captured(),
        };

        let mut running = FuturesUnordered::new();
        let mut active = vec![false; schedule.tasks.len()];
        let mut repeats = vec![None; schedule.tasks.len()];
        let has_repeats = due.iter().any(|index| schedule.tasks[*index].repeat_seconds.is_some());
        let mut initial = 0;
        let mut repeat_cursor = 0;
        let mut blocking = None;
        let mut failed = false;
        let mut output_error = None;
        let mut interrupt = InterruptSignal::new(schedule.cache_store.clone());
        let mut polls = tokio::time::interval(INTERRUPT_POLL);
        polls.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        loop {
            let now = Instant::now();
            let finished = *stop.borrow()
                || output_error.is_some()
                || (initial == due.len() && (!has_repeats || now >= deadline || interrupt.received));
            if finished && running.is_empty() {
                break;
            }
            let candidate = if finished || blocking.is_some() {
                None
            } else if initial < due.len() {
                Some((initial, due[initial]))
            } else {
                let ready = (0..due.len())
                    .map(|offset| (repeat_cursor + offset) % due.len())
                    .map(|position| (position, due[position]))
                    .find(|(_, index)| repeats[*index].is_some_and(|next| next <= now));
                if ready.is_none() {
                    repeat_cursor = 0;
                }
                ready
            };
            let next = repeats
                .iter()
                .flatten()
                .copied()
                .min()
                .unwrap_or(deadline)
                .min(deadline);
            tokio::select! {
                biased;
                Ok(()) = stop.changed() => {}
                // The first tick reads the signal before any task starts...
                _ = polls.tick(), if has_repeats && !finished => {
                    interrupt.check().instrument(untraced()).await;
                }
                Some(completion) = running.next(), if !running.is_empty() => {
                    let (index, result): (usize, Result<AttemptOutcome>) = completion;
                    active[index] = false;
                    if blocking == Some(index) {
                        blocking = None;
                    }
                    let progress = match result {
                        Ok(outcome) => {
                            failed |= outcome.failed;
                            outcome.progress
                        }
                        Err(error) => {
                            failed = true;
                            Context::expect("scheduled execution failure").report_rendered(&error);
                            Some(Progress::Failed {
                                name: schedule.tasks[index].description.clone(),
                                duration: None,
                                error: Some(error.to_string()),
                            })
                        }
                    };
                    if let Some(progress) = progress
                        && let Err(error) = write_progress(progress, console)
                    {
                        output_error.get_or_insert(error);
                    }
                }
                () = std::future::ready(()), if candidate.is_some() => {
                    let (position, index) = candidate.expect("eligible task");
                    let task = &schedule.tasks[index];
                    let checked = Instant::now();
                    if *stop.borrow() {
                        continue;
                    }
                    if initial < due.len() {
                        initial += 1;
                    } else if checked >= deadline {
                        continue;
                    } else {
                        repeat_cursor = (position + 1) % due.len();
                    }
                    repeats[index] = task.repeat_seconds.map(|seconds| checked + Duration::from_secs(u64::from(seconds)));
                    if active[index] {
                        continue;
                    }
                    active[index] = true;
                    if task.blocking {
                        blocking = Some(index);
                    }
                    let invocation = invocation.clone();
                    let handle = crate::task::spawn(async move { panic::catch(invocation.attempt(index)).await });
                    running.push(async move { (index, handle.await.map_err(crate::Error::from).flatten()) });
                }
                () = tokio::time::sleep_until(next), if !finished && blocking.is_none() && initial == due.len() => {}
            }
        }

        if let Some(error) = output_error {
            return Err(error);
        }
        Ok(u8::from(failed))
    }
}

struct AttemptOutcome {
    progress: Option<Progress>,
    failed: bool,
}

enum Progress {
    Finished {
        name: String,
        duration: Duration,
    },
    Failed {
        name: String,
        duration: Option<Duration>,
        error: Option<String>,
    },
}

fn write_progress(message: Progress, console: &mut Console) -> Result<()> {
    match message {
        Progress::Finished { name, duration } => {
            let duration = console.muted(&elapsed(duration));
            console.success(format!("{name}  {duration}"));
        }
        Progress::Failed { name, duration, error } => {
            let mut line = format!("{name} failed");
            if let Some(duration) = duration {
                line.push_str("  ");
                line.push_str(&console.muted(&elapsed(duration)));
            }
            if let Some(error) = error {
                line.push('\n');
                line.push_str(&clean(&error));
            }
            console.error(line);
        }
    }

    Ok(console.ensure_written()?)
}

#[derive(Clone)]
struct Invocation {
    /// Runs a task's command in the application.
    invoke: Invoke,
    /// The command's context, whose application each task gets a context of.
    context: Context,
    schedule: Inject<Schedule>,
    elections: Arc<[OnceCell<bool>]>,
    minute: Timestamp,
    captured: bool,
}

enum Admission {
    Skipped,
    Admitted(Option<Lock>),
}

impl Invocation {
    /// Run one task, returning its progress line and whether the task or a listener failed.
    async fn attempt(self, index: usize) -> Result<AttemptOutcome> {
        let task = &self.schedule.tasks[index];
        let task_span = || {
            tracing::info_span!(
                target: crate::foundation::telemetry::SCHEDULE_TARGET,
                "scheduled_task",
                task = %task.description,
                otel.name = %task.description,
                sentry.name = %task.description,
                sentry.op = "schedule.task",
                otel.status_code = tracing::field::Empty,
            )
        };

        let attempt_context = self.context.of_application();
        attempt_context
            .clone()
            .run_work(async {
                let overlap = match panic::catch(self.admit(index)).await {
                    Ok(Admission::Admitted(overlap)) => overlap,
                    Ok(Admission::Skipped) => {
                        return Ok(AttemptOutcome {
                            progress: None,
                            failed: emit(ScheduledTaskSkipped { task: task.info() }).await,
                        });
                    }
                    Err(error) => {
                        let span = task_span();
                        crate::foundation::telemetry::fail(&span, &error);
                        let result = TaskResult {
                            task: task.info(),
                            exit_code: None,
                            error: Some(error.clone()),
                            duration: crate::time::ExactDuration::default(),
                            output: None,
                        };
                        return async {
                            Context::expect("scheduled filter failure").report_rendered(&error);
                            Ok(task_failed(result).await)
                        }
                        .instrument(span)
                        .await;
                    }
                };

                async {
                    let span = tracing::Span::current();
                    let outcome = panic::catch(async {
                        let failed = emit(ScheduledTaskStarting { task: task.info() }).await;
                        Ok((failed, task.execute(&self.invoke, self.captured).await))
                    })
                    .await;
                    if let Some(finish) = attempt_context.finish() {
                        finish.await;
                    }
                    let released = release(overlap).instrument(untraced()).await;
                    let (mut failed, mut result) =
                        outcome.inspect_err(|error| crate::foundation::telemetry::fail(&span, error))?;
                    if let Err(error) = released {
                        result.error.get_or_insert(error);
                    }
                    failed |= attempt_context
                        .clone()
                        .with_own_finish()
                        .run_work(emit(ScheduledTaskFinished { result: result.clone() }))
                        .await;
                    if let Some(error) = &result.error {
                        crate::foundation::telemetry::fail(&span, error);
                        return Ok(task_failed(result).await);
                    }
                    if failed {
                        crate::foundation::telemetry::fail(
                            &span,
                            &crate::foundation::telemetry::Summary::new("_OTHER", "a listener of the task failed"),
                        );
                    }

                    let progress = Progress::Finished {
                        name: result.task.name,
                        duration: result.duration.into(),
                    };
                    Ok(AttemptOutcome {
                        progress: Some(progress),
                        failed,
                    })
                }
                .instrument(task_span())
                .await
            })
            .await
    }

    async fn admit(&self, index: usize) -> Result<Admission> {
        let task = &self.schedule.tasks[index];
        let store = self.schedule.cache_store.as_deref();
        if !task.filters_pass(self.minute).await? {
            return Ok(Admission::Skipped);
        }
        let overlap = task.overlap_lock(store)?;

        // The scheduler's own locks and claims aren't the application's work, unlike its filters...
        if let Some(lock) = &overlap
            && lock.is_locked().instrument(untraced()).await?
        {
            return Ok(Admission::Skipped);
        }

        if task.on_one_runner
            && !*self.elections[index]
                .get_or_try_init(|| task.claim_minute(self.minute, store).instrument(untraced()))
                .await?
        {
            return Ok(Admission::Skipped);
        }

        if let Some(lock) = &overlap
            && !lock.acquire().instrument(untraced()).await?
        {
            return Ok(Admission::Skipped);
        }
        Ok(Admission::Admitted(overlap))
    }
}

async fn task_failed(result: TaskResult) -> AttemptOutcome {
    let progress = Progress::Failed {
        name: result.task.name.clone(),
        duration: Some(result.duration.into()),
        error: result.error.as_ref().map(ToString::to_string),
    };
    emit(ScheduledTaskFailed { result }).await;

    AttemptOutcome {
        progress: Some(progress),
        failed: true,
    }
}

async fn release(overlap: Option<Lock>) -> Result<()> {
    let Some(lock) = overlap else {
        return Ok(());
    };
    panic::catch(lock.release()).await.map(drop).inspect_err(|error| {
        Context::expect("scheduled overlap lock release").report(error.clone());
    })
}

/// List scheduled tasks.
#[derive(clap::Parser)]
#[command(name = "schedule:list")]
struct List {
    /// Print the tasks as JSON.
    #[arg(long)]
    json: bool,
}

#[crate::console::command]
impl List {
    async fn handle(self, schedule: Inject<Schedule>, console: &mut Console) -> Result<()> {
        let now = crate::now().timestamp();
        if schedule.tasks.iter().any(Task::uses_locks) {
            let cache = &crate::config().cache;
            let name = schedule.cache_store.as_deref().unwrap_or(&cache.default);
            if matches!(cache.stores.get(name), Some(StoreConfig::Memory)) {
                console.warn(format!(
                    "Cache store `{name}` keeps its locks in one process, so `without_overlapping` and \
                     `on_one_runner` can't see the other runs of the scheduler. Set `CACHE_STORE=database`, or call \
                     `use_cache` with a shared store."
                ));
            }
        }

        let mut tasks = Vec::with_capacity(schedule.tasks.len());
        for task in &schedule.tasks {
            let locked = match task.overlap_lock(schedule.cache_store.as_deref())? {
                Some(lock) => lock.is_locked().await?,
                None => false,
            };
            tasks.push((task, locked));
        }

        if self.json {
            let tasks = tasks
                .into_iter()
                .map(|(task, has_mutex)| JsonListing::new(task, now, has_mutex))
                .collect::<Result<Vec<_>>>()?;
            console.line(serde_json::to_string(&tasks)?);
        } else if tasks.is_empty() {
            console.info("No scheduled tasks found.");
        } else {
            let verbose = console.is_verbose();
            let repeats = schedule.tasks.iter().any(|task| task.repeat_seconds.is_some());
            let mut headers = vec!["Task"];
            if verbose {
                headers.push("Command");
            }
            headers.push("Schedule");
            if repeats {
                headers.push("Repeat");
            }
            headers.push("Next run (UTC)");

            console.listing(
                headers,
                tasks.into_iter().map(|(task, locked)| {
                    let label = if locked {
                        format!("{} [locked]", task.description)
                    } else {
                        task.description.clone()
                    };
                    let mut row = vec![Cell::new(label)];
                    if verbose {
                        row.push(Cell::new(task.command_line().unwrap_or_default()));
                    }
                    row.push(Cell::new(task.fields.join(" ")));
                    if repeats {
                        row.push(Cell::new(
                            task.repeat_seconds
                                .map_or(String::new(), |seconds| format!("{seconds}s")),
                        ));
                    }
                    row.push(Cell::new(task.next_run(now).map_or_else(
                        || "No occurrence within four years".to_owned(),
                        |next| next.strftime("%Y-%m-%d %H:%M:%S").to_string(),
                    )));
                    row
                }),
            );
        }
        Ok(())
    }
}

#[derive(Serialize)]
struct JsonListing<'a> {
    expression: String,
    command: String,
    description: Option<&'a str>,
    next_due_date: String,
    next_due_date_human: String,
    timezone: &'static str,
    has_mutex: bool,
    repeat_seconds: Option<u8>,
    environments: &'a [String],
    on_one_server: bool,
}

impl<'a> JsonListing<'a> {
    fn new(task: &'a Task, now: Timestamp, has_mutex: bool) -> Result<Self> {
        let next = task.next_run(now).ok_or_else(|| {
            crate::error::fail(format!(
                "scheduled task `{}` has no occurrence within four years",
                task.description
            ))
        })?;
        Ok(Self {
            expression: task.fields.join(" "),
            command: task.command_line().unwrap_or_else(|| task.description.clone()),
            description: task.name.as_deref(),
            next_due_date: next.strftime("%Y-%m-%d %H:%M:%S %:z").to_string(),
            next_due_date_human: from_now(now, &next)?,
            timezone: "UTC",
            has_mutex,
            repeat_seconds: task.repeat_seconds,
            environments: &task.environments,
            on_one_server: task.on_one_runner,
        })
    }
}

fn from_now(now: Timestamp, next: &ZonedDateTime) -> Result<String> {
    let current = now.to_zoned_datetime(jiff::tz::TimeZone::UTC);
    let months = (i64::from(next.year()) - i64::from(current.year())) * 12 + i64::from(next.month())
        - i64::from(current.month())
        - i64::from((next.day(), next.time()) < (current.day(), current.time()));
    let seconds = now.until((Unit::Second, next.timestamp()))?.get_seconds();
    let (count, unit) = [
        (months / 12, "year"),
        (months, "month"),
        (seconds / (7 * 86_400), "week"),
        (seconds / 86_400, "day"),
        (seconds / 3_600, "hour"),
        (seconds / 60, "minute"),
        (seconds, "second"),
    ]
    .into_iter()
    .find(|(count, _)| *count > 0)
    .unwrap_or((0, "second"));
    let plural = if count == 1 { "" } else { "s" };
    Ok(format!("{count} {unit}{plural} from now"))
}

/// Clear scheduled task overlap locks.
#[derive(clap::Parser)]
#[command(name = "schedule:clear-cache")]
struct ClearCache;

#[crate::console::command]
impl ClearCache {
    async fn handle(self, schedule: Inject<Schedule>, console: &mut Console) -> Result<()> {
        let mut cleared = false;
        for task in &schedule.tasks {
            if let Some(lock) = task.overlap_lock(schedule.cache_store.as_deref())?
                && lock.is_locked().await?
            {
                lock.force_release().await?;
                console.success(format!("Overlap lock cleared for `{}`.", task.description));
                cleared = true;
            }
        }
        if !cleared {
            console.info("No overlap locks found.");
        }
        Ok(())
    }
}

/// Run the scheduler every minute.
#[derive(clap::Parser)]
#[command(name = "schedule:work")]
struct Work;

#[crate::console::command(long_running)]
impl Work {
    async fn handle(self, console: &mut Console) -> Result<u8> {
        if console.is_captured() {
            console.error("the `schedule:work` command requires the application's binary; use `schedule:run` to test scheduled tasks in-process");
            return Ok(1);
        }
        let mut stop = trap_stop(console)?;
        console.info("Running scheduled tasks every minute. Press Ctrl+C to stop.");
        let mut runs = FuturesUnordered::new();
        let timer = tokio::time::sleep(until_next_minute());
        tokio::pin!(timer);
        let mut last_minute = None;
        loop {
            if *stop.borrow() {
                break;
            }
            tokio::select! {
                biased;
                Ok(()) = stop.changed() => break,
                result = runs.next(), if !runs.is_empty() => {
                    if let Some(Err(error)) = result {
                        console.error(format!("failed to wait for the scheduler process: {error}"));
                    }
                }
                () = &mut timer => {
                    let minute = crate::now().timestamp().as_second().div_euclid(60);
                    if last_minute != Some(minute) {
                        let mut child = spawn_run(console.is_quiet())?;
                        runs.push(async move { child.wait().await });
                        last_minute = Some(minute);
                    }
                    timer.as_mut().reset(tokio::time::Instant::now() + until_next_minute());
                }
            }
        }
        while let Some(result) = runs.next().await {
            result?;
        }
        Ok(0)
    }
}

fn spawn_run(quiet: bool) -> std::io::Result<crate::tokio_process::Child> {
    let mut command = crate::tokio_process::Command::new(std::env::current_exe()?);
    command
        .arg("schedule:run")
        .arg("--no-interaction")
        .arg("--silent-when-idle")
        .current_dir(&crate::config().app.base_path)
        .stdin(Stdio::null())
        .kill_on_drop(true);
    if quiet {
        command.arg("--quiet");
    }

    command.spawn()
}

fn until_next_minute() -> Duration {
    remaining_minute(crate::now().timestamp())
}

fn remaining_minute(now: Timestamp) -> Duration {
    let nanos = now.as_nanosecond().rem_euclid(60_000_000_000);
    Duration::from_nanos((60_000_000_000 - nanos) as u64)
}

async fn emit<E: Send + Sync + 'static>(event: E) -> bool {
    let Err(error) = panic::catch(event::dispatch(event)).await else {
        return false;
    };
    Context::expect("scheduler event failure").report(error);
    true
}
