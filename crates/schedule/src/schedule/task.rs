use std::ffi::OsString;
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use crate::tokio_process::Command;
use jiff::civil::{self, Time};
use jiff::tz::TimeZone;
use jiff::{Timestamp, ZonedDateTime, ZonedDateTimeArithmetic};
use sha2::{Digest, Sha256};
use tokio::time::Instant;

use super::expression::Expression;
use super::{Action, Call, Filter, FilterResult, Hook, TaskInfo, TaskOutput, TaskResult, callback};
use crate::Result;
use crate::config::Config;
use crate::console::{Commands, CommandsInternals as _, Console, ConsoleInternals as _, Invoke};
use crate::container::{Callback, CallbackResult, Requirement};
use crate::context::{Context, Internals};
use crate::errors::panic;
use crate::event::{Event, Listener};

/// One scheduled callback, application command, program, or shell command.
///
/// [`Schedule`](super::Schedule)'s methods return a `&mut Task`, which you chain to set the
/// task's frequency, constraints, locks, output, and hooks. An invalid task stops the application
/// from starting. Tasks run concurrently unless you mark them [`blocking`](Self::blocking), and
/// `schedule:run` waits for every task it starts, and for the task's hooks, before it exits.
pub struct Task {
    pub(super) description: String,
    pub(super) name: Option<String>,
    pub(super) fields: [String; 5],
    pub(super) invalid: Option<String>,
    pub(super) repeat_seconds: Option<u8>,
    pub(super) blocking: bool,
    pub(super) on_one_runner: bool,
    overlap_expiration: Option<Duration>,
    action: Action,
    arguments: Vec<OsString>,
    queue: Option<String>,
    connection: Option<String>,
    pub(super) environments: Vec<String>,
    windows: Vec<Window>,
    filters: Vec<Filter>,
    skips: Vec<Filter>,
    before: Vec<Call>,
    after: Vec<(HookOn, Hook)>,
    output: Option<(PathBuf, OutputMode)>,
    pub(super) dependencies: Vec<Requirement>,
}

/// The executions a completion hook runs after.
#[derive(Clone, Copy)]
enum HookOn {
    Completion,
    Success,
    Failure,
}

impl HookOn {
    const fn admits(self, succeeded: bool) -> bool {
        match self {
            Self::Completion => true,
            Self::Success => succeeded,
            Self::Failure => !succeeded,
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum OutputMode {
    Overwrite,
    Append,
}

impl fmt::Debug for Task {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Task")
            .field("description", &self.description)
            .field("name", &self.name)
            .field("fields", &self.fields)
            .field("arguments", &self.arguments)
            .field("queue", &self.queue)
            .field("connection", &self.connection)
            .field("environments", &self.environments)
            .field("blocking", &self.blocking)
            .field("on_one_runner", &self.on_one_runner)
            .field("overlap_expiration", &self.overlap_expiration)
            .field("output", &self.output)
            .finish_non_exhaustive()
    }
}

impl Task {
    pub(super) fn new(description: String, action: Action) -> Self {
        Self {
            description,
            name: None,
            action,
            fields: std::array::from_fn(|_| "*".to_owned()),
            invalid: None,
            repeat_seconds: None,
            blocking: false,
            on_one_runner: false,
            overlap_expiration: None,
            arguments: Vec::new(),
            queue: None,
            connection: None,
            environments: Vec::new(),
            windows: Vec::new(),
            filters: Vec::new(),
            skips: Vec::new(),
            before: Vec::new(),
            after: Vec::new(),
            output: None,
            dependencies: Vec::new(),
        }
    }

    /// Name the task for `schedule:list`, events, and error messages.
    ///
    /// A callback task needs a name before it can use [`on_one_runner`](Self::on_one_runner) or
    /// [`without_overlapping`](Self::without_overlapping).
    pub fn name(&mut self, name: impl Into<String>) -> &mut Self {
        let name = name.into();
        self.description.clone_from(&name);
        self.name = Some(name);
        self
    }

    /// Dispatch a scheduled [job](super::Schedule::job) onto this queue instead of the job's or
    /// connection's default queue.
    ///
    /// Setting `on_queue` on a task that isn't a job stops the application from starting.
    pub fn on_queue(&mut self, queue: impl Into<String>) -> &mut Self {
        self.queue = Some(queue.into());
        self
    }

    /// Dispatch a scheduled [job](super::Schedule::job) onto this queue connection instead of the
    /// default connection.
    ///
    /// Setting `on_connection` on a task that isn't a job stops the application from starting.
    pub fn on_connection(&mut self, connection: impl Into<String>) -> &mut Self {
        self.connection = Some(connection.into());
        self
    }

    /// Finish this task and its hooks before starting the tasks scheduled after it.
    ///
    /// A blocking task doesn't wait for tasks scheduled before it that are still running.
    ///
    /// ```
    /// laravel::Application::configure().with_schedule(|schedule, _| {
    ///     schedule.call(|| async {}).hourly().blocking();
    /// });
    /// ```
    pub const fn blocking(&mut self) -> &mut Self {
        self.blocking = true;
        self
    }

    /// Run the task, and its sub-minute repeats, on only one server each minute.
    ///
    /// The task needs a shared [cache store](super::Schedule::use_cache) that supports atomic
    /// locks, and a callback task needs a [name](Self::name). This method doesn't stop a run from
    /// overlapping the next minute's run. To prevent that, also call
    /// [`without_overlapping`](Self::without_overlapping).
    ///
    /// The first invocation to reach the task claims the minute with a cache lock that lasts an
    /// hour and isn't released when the task finishes. The others skip the task and dispatch
    /// `ScheduledTaskSkipped`. When a task's constraints skip it, the task doesn't claim the
    /// minute. If the store is missing, doesn't support locks, or fails, the task doesn't run and
    /// dispatches `ScheduledTaskFailed`.
    ///
    /// Invocations identify a task by its name, cron expression, repeat interval, kind, and exact
    /// command and arguments, so give callbacks with different parameters different names. Every
    /// server needs the same store, cache prefix, and schedule, and their clocks must be
    /// synchronized. The `memory` store coordinates only within one process, and a `failover`
    /// store over independent backends can let two servers claim the same minute.
    ///
    /// ```
    /// laravel::Application::configure().with_schedule(|schedule, _| {
    ///     schedule.use_cache("database");
    ///     schedule.call(|| async {}).name("heartbeat").every_ten_seconds().on_one_runner();
    /// });
    /// ```
    pub const fn on_one_runner(&mut self) -> &mut Self {
        self.on_one_runner = true;
        self
    }

    /// Skip a run while an earlier run of the task still holds its overlap lock.
    ///
    /// The lock expires after 24 hours if nothing releases it. A callback task needs a
    /// [name](Self::name).
    ///
    /// The lock uses the same store and task identity as [`on_one_runner`](Self::on_one_runner).
    /// If the scheduler crashes, the lock stays in place until it expires or until
    /// `schedule:clear-cache` releases it. A run that the lock skips dispatches
    /// `ScheduledTaskSkipped` and runs no hooks. If the cache fails, the task fails instead of
    /// running without the lock.
    ///
    /// ```
    /// laravel::Application::configure().with_schedule(|schedule, _| {
    ///     schedule.call(|| async {}).name("sync").without_overlapping();
    /// });
    /// ```
    pub fn without_overlapping(&mut self) -> &mut Self {
        self.without_overlapping_for(Duration::from_hours(24))
    }

    /// Skip a run while an earlier run holds the overlap lock, with a lock that expires after
    /// `duration`.
    ///
    /// `duration` is a span such as `10.minutes()` or a `std::time::Duration`. The task holds the
    /// lock until its hooks finish, then releases it. The scheduler doesn't renew the lock, so if
    /// the lock expires while the task is still running, another run can start.
    ///
    /// ```
    /// use laravel::time::ToSpan;
    ///
    /// laravel::Application::configure().with_schedule(|schedule, _| {
    ///     schedule.call(|| async {}).name("sync").without_overlapping_for(10.minutes());
    /// });
    /// ```
    pub fn without_overlapping_for(&mut self, duration: impl Into<ZonedDateTimeArithmetic>) -> &mut Self {
        self.overlap_expiration = Some(crate::clock::exact_duration(duration));
        self
    }

    /// Add arguments to an application command or a program, passed exactly as given.
    ///
    /// The scheduler doesn't quote, expand, or split the arguments, so they're safe for values the
    /// application computes. Arguments on a callback or a shell command stop the application from
    /// starting.
    ///
    /// ```
    /// laravel::Application::configure().with_schedule(|schedule, config| {
    ///     let team = format!("--team={}", config.app.name);
    ///     schedule.command("reports:send").args([team]).weekly();
    /// });
    /// ```
    pub fn args<I, S>(&mut self, arguments: I) -> &mut Self
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        self.arguments.extend(arguments.into_iter().map(Into::into));
        self
    }

    /// Run only in these application environments, such as `["production"]`.
    ///
    /// An empty list, the default, runs the task in every environment.
    pub fn environments<I, S>(&mut self, environments: I) -> &mut Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.environments = environments.into_iter().map(Into::into).collect();
        self
    }

    /// Run only between two UTC `HH:MM` times, inclusive.
    ///
    /// A window may cross midnight, such as `between("22:00", "02:00")`. The scheduler compares
    /// the window with the minute `schedule:run` started in, so `between("08:00", "17:00")`
    /// includes the `17:00` run and its sub-minute repeats. An invalid time stops the application
    /// from starting.
    ///
    /// ```
    /// laravel::Application::configure().with_schedule(|schedule, _| {
    ///     schedule.command("inspire").hourly().between("08:00", "17:00");
    /// });
    /// ```
    pub fn between(&mut self, start: impl AsRef<str>, end: impl AsRef<str>) -> &mut Self {
        self.window(start.as_ref(), end.as_ref(), true)
    }

    /// Skip runs between two UTC `HH:MM` times, inclusive.
    ///
    /// The scheduler reads the times the same way as [`between`](Self::between).
    pub fn unless_between(&mut self, start: impl AsRef<str>, end: impl AsRef<str>) -> &mut Self {
        self.window(start.as_ref(), end.as_ref(), false)
    }

    fn window(&mut self, start: &str, end: &str, inside: bool) -> &mut Self {
        match (parse_time(start), parse_time(end)) {
            (Ok(start), Ok(end)) => self.windows.push(Window { start, end, inside }),
            (Err(error), _) | (_, Err(error)) => self.invalid = Some(error),
        }
        self
    }

    /// Run the task only when an async predicate returns `true`.
    ///
    /// The predicate returns `bool` or `laravel::Result<bool>`. It may take `Inject<T>` services
    /// and `Section<T>` config sections, which Laravel resolves when the scheduler checks the
    /// task. Every `when` predicate must return `true` for the task to run, and an error from a
    /// predicate fails the task.
    ///
    /// ```
    /// laravel::Application::configure().with_schedule(|schedule, _| {
    ///     schedule.call(|| async {}).when(|| async { true }).daily();
    /// });
    /// ```
    pub fn when<H, Args>(&mut self, filter: H) -> &mut Self
    where
        H: Callback<Args>,
        H::Output: FilterResult,
    {
        self.dependencies.extend(H::dependencies());
        self.filters.push(callback::boxed_filter(filter));
        self
    }

    /// Skip the task when an async predicate returns `true`.
    ///
    /// `skip` takes the same predicates as [`when`](Self::when). Every `when` predicate runs before
    /// any `skip` predicate.
    pub fn skip<H, Args>(&mut self, filter: H) -> &mut Self
    where
        H: Callback<Args>,
        H::Output: FilterResult,
    {
        self.dependencies.extend(H::dependencies());
        self.skips.push(callback::boxed_filter(filter));
        self
    }

    /// Run an async callback before the task.
    ///
    /// If the callback returns an error, the task doesn't run and fails.
    pub fn before<H, Args>(&mut self, callback: H) -> &mut Self
    where
        H: Callback<Args>,
        H::Output: CallbackResult,
    {
        self.dependencies.extend(H::dependencies());
        self.before.push(crate::container::boxed(callback));
        self
    }

    /// Run a hook after the task runs, whether it succeeds or fails, including when a `before`
    /// callback fails.
    ///
    /// The hook takes `Event<TaskResult>`, then any `Inject<T>` services and `Section<T>` config
    /// sections. Hooks run in the order you add them, and an error from one hook doesn't stop the
    /// next.
    ///
    /// ```
    /// use laravel::{event::Event, schedule::TaskResult};
    ///
    /// laravel::Application::configure().with_schedule(|schedule, _| {
    ///     schedule.call(|| async {}).after(|result: Event<TaskResult>| async move {
    ///         tracing::info!(success = result.succeeded(), "task complete");
    ///     });
    /// });
    /// ```
    pub fn after<H, Args>(&mut self, hook: H) -> &mut Self
    where
        H: Listener<TaskResult, Args>,
    {
        self.hook(HookOn::Completion, hook)
    }

    /// Run a hook after the task succeeds.
    ///
    /// The hook takes the same arguments as an [`after`](Self::after) hook. An error from another
    /// hook doesn't stop it.
    pub fn on_success<H, Args>(&mut self, hook: H) -> &mut Self
    where
        H: Listener<TaskResult, Args>,
    {
        self.hook(HookOn::Success, hook)
    }

    /// Run a hook after the task fails.
    ///
    /// The hook takes the same arguments as an [`after`](Self::after) hook. Only the task's own
    /// outcome triggers it, so an error from another hook doesn't.
    pub fn on_failure<H, Args>(&mut self, hook: H) -> &mut Self
    where
        H: Listener<TaskResult, Args>,
    {
        self.hook(HookOn::Failure, hook)
    }

    fn hook<H, Args>(&mut self, on: HookOn, hook: H) -> &mut Self
    where
        H: Listener<TaskResult, Args>,
    {
        let hook = Arc::new(hook);
        self.after.push((
            on,
            Box::new(move |result| {
                let hook = Arc::clone(&hook);
                Box::pin(async move { hook.call(result).await })
            }),
        ));
        self
    }

    /// Write a process's standard output and standard error to a file, replacing its contents.
    ///
    /// A relative path resolves against the application's base path. Without an output file, the
    /// scheduler discards the output. A callback has no process output, so an output file on a
    /// callback task stops the application from starting. Log from the callback instead.
    pub fn send_output_to(&mut self, path: impl Into<PathBuf>) -> &mut Self {
        self.output = Some((path.into(), OutputMode::Overwrite));
        self
    }

    /// Append a process's standard output and standard error to a file.
    ///
    /// The path resolves the same way as in [`send_output_to`](Self::send_output_to), but the
    /// scheduler keeps the file's existing contents.
    pub fn append_output_to(&mut self, path: impl Into<PathBuf>) -> &mut Self {
        self.output = Some((path.into(), OutputMode::Append));
        self
    }

    pub(super) fn validate(&self, commands: &Commands) -> Result<(), String> {
        if let Some(error) = &self.invalid {
            return Err(error.clone());
        }
        if self.uses_locks() && matches!(self.action, Action::Call(_)) && self.name.as_deref().is_none_or(str::is_empty)
        {
            return Err("coordinated callbacks require a nonempty explicit name".to_owned());
        }
        if self.overlap_expiration.is_some_and(|duration| duration.is_zero()) {
            return Err("the overlap lock duration must be longer than zero".to_owned());
        }
        if matches!(self.action, Action::Call(_) | Action::Job(_) | Action::Shell(_)) && !self.arguments.is_empty() {
            return Err("`args` is only supported for application commands and external programs".to_owned());
        }
        if !matches!(self.action, Action::Job(_)) && (self.queue.is_some() || self.connection.is_some()) {
            return Err("`on_queue` and `on_connection` are only supported for scheduled jobs".to_owned());
        }
        if matches!(self.action, Action::Call(_) | Action::Job(_)) && self.output.is_some() {
            return Err(
                "output files are only supported for processes; callbacks and jobs use application logging".to_owned(),
            );
        }
        if let Action::Command(name) = &self.action {
            let definition = commands.definition();
            let command = definition
                .find_subcommand(name)
                .ok_or_else(|| format!("application command `{name}` isn't registered"))?;
            if matches!(
                command.get_name(),
                "schedule:run" | "schedule:work" | "schedule:list" | "schedule:clear-cache" | "schedule:interrupt"
            ) {
                return Err("scheduler commands can't schedule themselves".to_owned());
            }
        }
        Expression::parse(&self.fields).map(drop)
    }

    pub(super) fn info(&self) -> TaskInfo {
        TaskInfo {
            name: self.description.clone(),
            command: match &self.action {
                Action::Call(_) | Action::Job(_) => None,
                Action::Command(command) | Action::Shell(command) => Some(command.clone()),
                Action::Exec(program) => Some(program.to_string_lossy().into_owned()),
            },
            arguments: self
                .arguments
                .iter()
                .map(|argument| argument.to_string_lossy().into_owned())
                .collect(),
            expression: self.fields.join(" "),
        }
    }

    pub(super) fn command_line(&self) -> Option<String> {
        let mut command = match &self.action {
            Action::Call(_) | Action::Job(_) => return None,
            Action::Command(command) => format!("app {command}"),
            Action::Exec(program) => program.to_string_lossy().into_owned(),
            Action::Shell(command) => return Some(command.clone()),
        };
        for argument in &self.arguments {
            command.push_str(" '");
            command.push_str(&argument.to_string_lossy().replace('\'', "'\\''"));
            command.push('\'');
        }
        Some(command)
    }

    pub(super) fn is_due(&self, timestamp: Timestamp, config: &Config) -> bool {
        (self.environments.is_empty() || self.environments.iter().any(|env| env == config.app.env.as_str()))
            && self.expression().matches(timestamp)
    }

    pub(super) fn next_run(&self, timestamp: Timestamp) -> Option<ZonedDateTime> {
        let expression = self.expression();
        if let Some(seconds) = self.repeat_seconds
            && expression.matches(timestamp)
        {
            let seconds = i64::from(seconds);
            let next = (timestamp.as_second().div_euclid(seconds) + 1) * seconds;
            return Timestamp::from_second(next)
                .ok()
                .map(|time| time.to_zoned_datetime(TimeZone::UTC));
        }
        expression.next(timestamp)
    }

    fn expression(&self) -> Expression {
        Expression::parse(&self.fields).expect("task expression was validated")
    }

    pub(super) const fn uses_locks(&self) -> bool {
        self.on_one_runner || self.overlap_expiration.is_some()
    }

    pub(super) async fn claim_minute(&self, minute: Timestamp, store: Option<&str>) -> Result<bool> {
        let key = format!("{}:{}", self.mutex_name(), minute.as_second().div_euclid(60));

        // Keep the claim after completion so late invocations cannot win the same minute...
        cache_store(store)?.lock(&key, Duration::from_hours(1)).acquire().await
    }

    pub(super) fn overlap_lock(&self, store: Option<&str>) -> Result<Option<crate::cache::Lock>> {
        let Some(duration) = self.overlap_expiration else {
            return Ok(None);
        };

        let key = format!("{}:overlap", self.mutex_name());
        Ok(Some(cache_store(store)?.lock(&key, duration)))
    }

    fn mutex_name(&self) -> String {
        let mut hash = Sha256::new();
        let mut field = |value: &[u8]| {
            hash.update((value.len() as u64).to_be_bytes());
            hash.update(value);
        };
        field(self.fields.join(" ").as_bytes());
        field(&[self.repeat_seconds.unwrap_or(0)]);
        field(self.name.as_deref().unwrap_or_default().as_bytes());
        match &self.action {
            Action::Call(_) => field(b"callback"),
            Action::Job(job) => {
                field(b"job");
                field(job.name.as_bytes());
                field(self.connection.as_deref().unwrap_or_default().as_bytes());
                field(self.queue.as_deref().unwrap_or_default().as_bytes());
            }
            Action::Command(command) => {
                field(b"command");
                field(command.as_bytes());
            }
            Action::Exec(program) => {
                field(b"exec");
                field(program.as_encoded_bytes());
            }
            Action::Shell(script) => {
                field(b"shell");
                field(script.as_bytes());
            }
        }
        for argument in &self.arguments {
            field(argument.as_encoded_bytes());
        }
        format!("framework/schedule-{}", hex::encode(hash.finalize()))
    }

    pub(super) async fn filters_pass(&self, minute: Timestamp) -> Result<bool> {
        if !self.windows.iter().all(|window| window.admits(minute)) {
            return Ok(false);
        }
        for filter in &self.filters {
            if !filter().await? {
                return Ok(false);
            }
        }
        for skip in &self.skips {
            if skip().await? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub(super) async fn execute(&self, invoke: &Invoke, captured: bool) -> TaskResult {
        let started = Instant::now();
        let outcome = panic::catch(async {
            for before in &self.before {
                before().await?;
            }
            self.run_action(invoke, captured).await
        })
        .await;

        let mut result = TaskResult {
            task: self.info(),
            exit_code: None,
            error: None,
            duration: started.elapsed().into(),
            output: self
                .output
                .as_ref()
                .map(|(path, _)| TaskOutput::new(crate::config().app.base_path.join(path))),
        };
        match outcome {
            Ok(code) => {
                result.exit_code = code;
                if code != Some(0) {
                    let error = crate::Error::from(ProcessExited(code));
                    Context::expect("scheduled process failure").report_rendered(&error);
                    result.error = Some(error);
                }
            }
            Err(error) => {
                result.error = Some(error.clone());
                Context::expect("scheduled task failure").report_rendered(&error);
            }
        }

        let succeeded = result.succeeded();
        let completion = Event::__new(Arc::new(result.clone()));
        for (on, hook) in &self.after {
            if on.admits(succeeded)
                && let Err(error) = panic::catch(hook(completion.clone())).await
            {
                result.error.get_or_insert_with(|| error.clone());
                Context::expect("scheduled hook failure").report(error);
            }
        }

        result
    }

    async fn run_action(&self, invoke: &Invoke, captured: bool) -> Result<Option<i32>> {
        let base_path = &crate::config().app.base_path;
        let mut command = match &self.action {
            Action::Call(callback) => {
                callback().await?;
                return Ok(Some(0));
            }
            Action::Job(job) => {
                (job.dispatch)(self.connection.as_deref(), self.queue.as_deref()).await?;
                return Ok(Some(0));
            }
            Action::Command(name) if captured => return self.run_command_in_process(name, invoke).await,
            Action::Command(name) => {
                let mut command = Command::new(std::env::current_exe()?);
                command.arg("--no-interaction").arg(name).args(&self.arguments);
                command
            }
            Action::Exec(program) => {
                let mut command = Command::new(program);
                command.args(&self.arguments);
                command
            }
            Action::Shell(script) => crate::process::shell(script),
        };

        command
            .current_dir(base_path)
            .stdin(Stdio::null())
            .envs(crate::foundation::telemetry::trace_env(&tracing::Span::current()))
            .kill_on_drop(true);
        if let Some((path, mode)) = &self.output {
            let file = output_file(&base_path.join(path), *mode).await?.into_std().await;
            command.stderr(file.try_clone()?).stdout(file);
        } else if let Some(stream) = cloud_output() {
            command
                .stderr(stream.try_clone()?.into_stdio()?)
                .stdout(stream.into_stdio()?);
        } else if matches!(self.action, Action::Command(_)) {
            // The application's own command writes its log lines to stderr, so keep them in the scheduler's logs...
            command.stdout(Stdio::null()).stderr(Stdio::inherit());
        } else {
            command.stdout(Stdio::null()).stderr(Stdio::null());
        }

        let status = command.status().await.map_err(|error| {
            crate::Error::from(error).context(format!("failed to start `{}`", self.command_line().unwrap_or_default()))
        })?;
        Ok(status.code())
    }

    /// Run an application command in this process, as tests do, with its output captured.
    async fn run_command_in_process(&self, name: &str, invoke: &Invoke) -> Result<Option<i32>> {
        let file = match &self.output {
            Some((path, mode)) => Some(output_file(&crate::config().app.base_path.join(path), *mode).await?),
            None => None,
        };
        let mut console = Console::captured();
        let arguments = [OsString::from("--no-interaction"), OsString::from(name)]
            .into_iter()
            .chain(self.arguments.iter().cloned())
            .collect();
        let code = (invoke.0)(arguments, &mut console).await;
        let (stdout, stderr) = console.into_output();
        if let Some(mut file) = file {
            use tokio::io::AsyncWriteExt;

            file.write_all(stdout.as_bytes()).await?;
            file.write_all(stderr.as_bytes()).await?;
            file.flush().await?;
        } else {
            let config = crate::config();
            if config.app.laravel_cloud {
                // Laravel Cloud's Logs page shows what a task writes...
                let socket = crate::foundation::cloud::Socket::new(&config.cloud.socket);
                let _ = socket.send(format!("{stdout}{stderr}").as_bytes());
            }
        }

        Ok(Some(i32::from(code)))
    }
}

/// On Laravel Cloud, a stream to its socket, where a task's process writes what it outputs for
/// the Logs page. When the socket can't be reached, the output is discarded.
fn cloud_output() -> Option<crate::foundation::cloud::Stream> {
    let config = crate::config();
    if !config.app.laravel_cloud {
        return None;
    }

    crate::foundation::cloud::Socket::new(&config.cloud.socket)
        .connect()
        .ok()
}

struct Window {
    start: Time,
    end: Time,
    inside: bool,
}

impl Window {
    fn admits(&self, minute: Timestamp) -> bool {
        let time = minute.to_zoned_datetime(TimeZone::UTC).time();
        let time = civil::time(time.hour(), time.minute(), 0, 0);
        let within = if self.start <= self.end {
            self.start <= time && time <= self.end
        } else {
            time >= self.start || time <= self.end
        };
        within == self.inside
    }
}

pub(super) fn cache_store(store: Option<&str>) -> Result<crate::cache::Repository> {
    match store {
        Some(store) => crate::cache::store(store),
        None => crate::cache::manager().default_store(),
    }
}

pub(super) fn parse_time(value: &str) -> Result<Time, String> {
    let (hour, minute) = value
        .split_once(':')
        .ok_or_else(|| format!("invalid time `{value}`; expected `HH:MM`"))?;
    let hour = hour.parse::<i8>().map_err(|_| format!("invalid hour in `{value}`"))?;
    let minute = minute
        .parse::<i8>()
        .map_err(|_| format!("invalid minute in `{value}`"))?;
    Time::new(hour, minute, 0, 0).map_err(|error| error.to_string())
}

async fn output_file(path: &Path, mode: OutputMode) -> Result<tokio::fs::File> {
    let append = matches!(mode, OutputMode::Append);
    tokio::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .append(append)
        .truncate(!append)
        .open(path)
        .await
        .map_err(|error| crate::Error::from(error).context(format!("can't open the output file `{}`", path.display())))
}

/// A scheduled process that exited with a failing status, or with `None` when a signal killed it.
#[derive(Debug)]
struct ProcessExited(Option<i32>);

impl fmt::Display for ProcessExited {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Some(code) => write!(f, "the process exited with status {code}"),
            None => f.write_str("the process exited with a signal"),
        }
    }
}

impl std::error::Error for ProcessExited {}

inventory::submit! {
    crate::foundation::telemetry::Summarizer(|error| {
        use crate::foundation::telemetry::Summary;

        Some(match error.downcast_ref::<ProcessExited>()?.0 {
            Some(code) => Summary::exit_code(i64::from(code)),
            None => Summary::new("signal", "the process exited with a signal"),
        })
    })
}
