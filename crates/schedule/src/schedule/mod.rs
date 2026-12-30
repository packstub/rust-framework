//! `laravel::schedule`, which the `laravel-rust` package documents.

mod callback;
#[doc(hidden)]
pub mod commands;
pub mod events;
mod expression;
mod frequencies;
mod task;

pub use crate::time::Weekday;
pub use callback::FilterResult;
pub use task::Task;

use std::collections::HashSet;
use std::ffi::OsString;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;

use bytes::Bytes;
use futures_util::Stream;
use futures_util::future::BoxFuture;
use serde::Serialize;
use tokio::io::AsyncReadExt;

use crate::Result;
use crate::config::Config;
use crate::container::{self, Callback, CallbackResult};
use crate::context::App;
use crate::event::Event;
use crate::time::ExactDuration;

type Call = container::BoxedCall;
type Filter = Box<dyn Fn() -> BoxFuture<'static, Result<bool>> + Send + Sync>;
type Hook = Box<dyn Fn(Event<TaskResult>) -> BoxFuture<'static, Result<()>> + Send + Sync>;

type JobDispatch = Box<dyn Fn(Option<&str>, Option<&str>) -> BoxFuture<'static, Result<()>> + Send + Sync>;

struct ScheduledJob {
    name: &'static str,
    dispatch: JobDispatch,
}

enum Action {
    Call(Call),
    Job(ScheduledJob),
    Command(String),
    Exec(OsString),
    Shell(String),
}

/// The tasks that service providers and the application register, in the order they register
/// them.
///
/// Each call adds a new task, so you may schedule the same command twice with different options.
/// A new task runs every minute, concurrently with other tasks, until you set its frequency or
/// mark it [`blocking`](Task::blocking). The scheduler reads all times in UTC.
#[derive(Default)]
pub struct Schedule {
    pub(super) tasks: Vec<Task>,
    pub(super) cache_store: Option<String>,
    discovered_crates: HashSet<String>,
}

/// Mark the function that defines a crate's scheduled tasks. It takes the [`Schedule`], and
/// optionally the final [`Config`]:
///
/// ```
/// use laravel::schedule::{self, Schedule};
///
/// #[schedule::tasks]
/// fn schedule(schedule: &mut Schedule) {
///     schedule.command("inspire").hourly();
/// }
/// ```
///
/// Laravel discovers these functions in the application's `app` library crate, so the
/// application doesn't register them. They run after every provider's tasks and before any
/// [`with_schedule`](crate::foundation::ApplicationBuilder::with_schedule) callbacks. A package
/// opts in to discovery with [`Registrar::discover`](crate::container::Registrar::discover).
///
/// The function must not be `async`:
///
/// ```compile_fail
/// #[laravel::schedule::tasks]
/// async fn schedule(schedule: &mut laravel::schedule::Schedule) {}
/// ```
pub use laravel_rust_macros::schedule_tasks as tasks;

/// A function that [`macro@tasks`] registers for discovery.
#[doc(hidden)]
#[derive(Debug)]
pub struct __Registration {
    pub crate_name: &'static str,
    pub name: fn() -> &'static str,
    pub define: fn(&mut Schedule, &Config),
}
inventory::collect!(__Registration);

/// What Laravel's own crates discover and validate on a [`Schedule`].
///
/// The `laravel` crate doesn't export this trait, so applications can't call these methods.
pub trait ScheduleInternals {
    /// Add the tasks of a crate's [`macro@tasks`] functions, once per crate.
    fn discover(&mut self, crate_name: &str, config: &Config);

    /// Validate all scheduled tasks and their injected dependencies against `app`.
    ///
    /// # Errors
    ///
    /// Returns an error describing the first invalid task or missing service dependency.
    fn check(&self, app: &App) -> Result<(), String>;
}

impl ScheduleInternals for Schedule {
    fn discover(&mut self, crate_name: &str, config: &Config) {
        if !self.discovered_crates.insert(crate_name.to_owned()) {
            return;
        }

        let mut functions: Vec<_> = inventory::iter::<__Registration>
            .into_iter()
            .filter(|function| function.crate_name == crate_name)
            .collect();
        functions.sort_unstable_by_key(|function| (function.name)());
        for function in functions {
            (function.define)(self, config);
        }
    }

    fn check(&self, app: &App) -> Result<(), String> {
        for task in &self.tasks {
            task.validate(app.part::<crate::console::Commands>())
                .map_err(|error| format!("scheduled task `{}`: {error}", task.description))?;
            app.services.require(
                &task.dependencies,
                &format!("the scheduled task `{}`", task.description),
            )?;
        }
        Ok(())
    }
}

impl Schedule {
    /// Choose the cache store that holds the overlap locks of [`Task::without_overlapping`], the
    /// claims of [`Task::on_one_runner`], and the signal of `schedule:interrupt`.
    ///
    /// The scheduler uses the application's default cache store unless you choose another. Every
    /// server that runs the scheduler must use the same shared store and cache prefix.
    ///
    /// ```
    /// laravel::Application::configure().with_schedule(|schedule, _| {
    ///     schedule.use_cache("database");
    ///     schedule.call(|| async {}).name("heartbeat").on_one_runner();
    /// });
    /// ```
    pub fn use_cache(&mut self, store: impl Into<String>) -> &mut Self {
        self.cache_store = Some(store.into());
        self
    }

    /// Schedule an async callback.
    ///
    /// The callback may take `Inject<T>` services and `Section<T>` config sections, and it returns
    /// `()` or `laravel::Result<()>`. It runs in the scheduler's own process, so it can't write to
    /// a task's output file.
    ///
    /// ```
    /// laravel::Application::configure().with_schedule(|schedule, _| {
    ///     schedule.call(|| async { tracing::info!("heartbeat"); }).every_five_minutes();
    /// });
    /// ```
    ///
    /// `schedule:list` shows a function by its path and a closure by the place that schedules it,
    /// such as `Closure at: src/console/mod.rs:12`.
    #[track_caller]
    pub fn call<H, Args>(&mut self, callback: H) -> &mut Task
    where
        H: Callback<Args>,
        H::Output: CallbackResult,
    {
        let description = container::describe::<H>(std::panic::Location::caller());
        let task = self.push(description, Action::Call(container::boxed(callback)));
        task.dependencies = H::dependencies();
        task
    }

    /// Schedule a queued [job](crate::queue::Job) to be dispatched on a recurring basis.
    ///
    /// Each run dispatches a fresh copy of the job onto the queue. Chain
    /// [`on_queue`](Task::on_queue) or [`on_connection`](Task::on_connection) to override where
    /// the job is dispatched.
    ///
    /// ```no_run
    /// # #[derive(laravel::queue::Queueable)]
    /// # pub struct SendWeeklyDigest;
    /// # #[laravel::queue::job]
    /// # impl SendWeeklyDigest { async fn handle(self) {} }
    /// use laravel::schedule::Weekday;
    ///
    /// laravel::Application::configure().with_schedule(|schedule, _| {
    ///     schedule
    ///         .job(SendWeeklyDigest)
    ///         .on_queue("emails")
    ///         .weekly_on(Weekday::Monday, "08:00");
    /// });
    /// ```
    #[track_caller]
    pub fn job<J: crate::queue::Job>(&mut self, job: J) -> &mut Task {
        let caller = std::panic::Location::caller();
        let action = Action::Job(ScheduledJob {
            name: J::NAME,
            dispatch: Box::new(move |connection, queue| {
                let fut = crate::queue::dispatch_borrowed(&job, connection, queue, caller);
                Box::pin(async move {
                    fut.await?;
                    Ok(())
                })
            }),
        });
        self.push(J::NAME.to_owned(), action)
    }

    /// Schedule one of the application's registered commands.
    ///
    /// `schedule:run` starts a new process of the application's binary in the base path and runs
    /// the command there with `--no-interaction`. Tests run the command in the test's own process
    /// instead.
    ///
    /// Laravel splits the command line into words as a POSIX shell would, without environment
    /// expansion or command substitution. The first word names the command, and the rest are its
    /// arguments, which come before any [`Task::args`]. A word that starts with `#` starts a
    /// comment, so quote it, as in `"slack:post '#deploys'"`. The task's description is the
    /// command line as written, with surrounding whitespace trimmed.
    ///
    /// ```
    /// laravel::Application::configure().with_schedule(|schedule, _| {
    ///     schedule.command("emails:send Taylor --force").daily();
    /// });
    /// ```
    ///
    /// The application doesn't start if the command line is empty, has an unmatched quote or
    /// escape, names an unregistered command, or names one of the scheduler's own `schedule:*` commands.
    pub fn command(&mut self, command: impl Into<String>) -> &mut Task {
        let command = command.into().trim().to_owned();
        let words = shlex::split(&command);
        let invalid = match &words {
            None => Some("the command line has an unmatched quote or escape"),
            Some(words) if words.is_empty() => Some("the command line is empty"),
            Some(_) => None,
        };
        let mut arguments = words.unwrap_or_default().into_iter();
        let name = arguments.next().unwrap_or_default();

        let task = self.push(command, Action::Command(name));
        task.args(arguments);
        task.invalid = invalid.map(str::to_owned);
        task
    }

    /// Schedule another program, run without a shell, with arguments from [`Task::args`].
    ///
    /// The program runs in the base path with empty standard input. The scheduler discards its
    /// output unless you send the output to a file with [`Task::send_output_to`].
    ///
    /// ```
    /// laravel::Application::configure().with_schedule(|schedule, _| {
    ///     schedule.exec("node").args(["scripts/report.js"]).hourly();
    /// });
    /// ```
    pub fn exec(&mut self, program: impl Into<OsString>) -> &mut Task {
        let program = program.into();
        self.push(program.to_string_lossy().into_owned(), Action::Exec(program))
    }

    /// Schedule a command line run by the system's shell: `sh -c` on Unix, `cmd /C` on Windows.
    ///
    /// Use a shell command for pipes, redirects, and globs, and never interpolate untrusted input
    /// into it. The command runs in the base path. The scheduler discards its output unless you
    /// send the output to a file with [`Task::send_output_to`].
    ///
    /// ```
    /// laravel::Application::configure().with_schedule(|schedule, _| {
    ///     schedule.shell("node scripts/report.js > storage/report.txt").daily();
    /// });
    /// ```
    pub fn shell(&mut self, command: impl Into<String>) -> &mut Task {
        let command = command.into();
        self.push(command.clone(), Action::Shell(command))
    }

    fn push(&mut self, description: String, action: Action) -> &mut Task {
        self.tasks.push_mut(Task::new(description, action))
    }
}

impl fmt::Debug for Schedule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list()
            .entries(self.tasks.iter().map(|task| &task.description))
            .finish()
    }
}

/// What a scheduled task runs, as [`events`] and [`TaskResult`] report it.
#[derive(Clone, Debug, Serialize)]
#[non_exhaustive]
pub struct TaskInfo {
    /// The name given with [`Task::name`], or else the callback's path or the command line.
    pub name: String,
    /// The application command's name, the program, or the shell script, or `None` for a
    /// callback.
    pub command: Option<String>,
    /// The arguments after the command or program, with invalid UTF-8 replaced.
    pub arguments: Vec<String>,
    /// The five-field cron expression.
    pub expression: String,
}

/// How a scheduled task ended, for its `after`, `on_success`, and `on_failure` hooks.
///
/// A hook takes `Event<TaskResult>`, then any `Inject<T>` services and `Section<T>` config
/// sections.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct TaskResult {
    /// The task that ran.
    pub task: TaskInfo,
    /// The process's exit code, or `0` for a callback that succeeded.
    ///
    /// The code is `None` when a signal killed the process or when a callback failed.
    pub exit_code: Option<i32>,
    /// The error from running the task, or from its hooks in a finished event.
    ///
    /// Check what failed with [`Error::is`](crate::Error::is).
    pub error: Option<crate::Error>,
    /// How long the `before` hooks and the task took, not counting the hooks that run after.
    pub duration: ExactDuration,
    /// The task's output file, if the task sets one with [`Task::send_output_to`] or
    /// [`Task::append_output_to`].
    pub output: Option<TaskOutput>,
}

impl TaskResult {
    /// Whether the task ran without an error and exited with code `0`.
    ///
    /// In a hook, the result describes only the task. In a finished event, a hook that failed also
    /// makes the result unsuccessful.
    #[must_use]
    pub fn succeeded(&self) -> bool {
        self.error.is_none() && self.exit_code == Some(0)
    }
}

/// The output file of a scheduled task that uses [`Task::send_output_to`] or
/// [`Task::append_output_to`].
///
/// Use [`text`](Self::text) or [`bytes`](Self::bytes) to read the whole file into memory, and
/// [`stream`](Self::stream) to read it in chunks, such as for a storage disk's `write_stream`.
/// Use [`path`](Self::path) to pass the file's path on, such as to a mail attachment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskOutput {
    path: PathBuf,
}

impl TaskOutput {
    pub(super) const fn new(path: PathBuf) -> Self {
        Self { path }
    }

    /// The path to the output file, resolved against the application's base path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Read the output file as UTF-8 text, replacing any invalid UTF-8 sequences.
    ///
    /// # Errors
    ///
    /// Returns an error if the output file can't be read.
    pub async fn text(&self) -> Result<String> {
        let bytes = tokio::fs::read(&self.path).await?;

        Ok(String::from_utf8(bytes).unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned()))
    }

    /// Read the output file's raw bytes into memory.
    ///
    /// # Errors
    ///
    /// Returns an error if the output file can't be read.
    pub async fn bytes(&self) -> Result<Vec<u8>> {
        Ok(tokio::fs::read(&self.path).await?)
    }

    /// Open the output file and return a stream of byte chunks.
    ///
    /// Pass the stream to `storage::disk(..).write_stream(..)` to upload large output without
    /// reading the whole file into memory.
    ///
    /// # Errors
    ///
    /// Returns an error if the output file can't be opened. The stream yields an `io::Error` if a
    /// read fails partway through the file.
    pub async fn stream(&self) -> Result<Pin<Box<dyn Stream<Item = io::Result<Bytes>> + Send>>> {
        let file = tokio::fs::File::open(&self.path).await?;

        Ok(Box::pin(futures_util::stream::try_unfold(
            (file, vec![0_u8; 64 * 1024]),
            |(mut file, mut buffer)| async move {
                let count = file.read(&mut buffer).await?;
                if count == 0 {
                    return Ok(None);
                }

                let chunk = Bytes::copy_from_slice(&buffer[..count]);
                Ok(Some((chunk, (file, buffer))))
            },
        )))
    }
}

impl AsRef<Path> for TaskOutput {
    fn as_ref(&self) -> &Path {
        &self.path
    }
}
