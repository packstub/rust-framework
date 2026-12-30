use std::collections::VecDeque;
use std::fmt;
use std::io;
use std::sync::{Arc, Mutex, PoisonError};

use super::Invocation;
use crate::Result;
use crate::context::{Context, Internals};
use crate::str::Str;
use crate::testing::fake_stack::{FakeGuard, FakeStack};

/// Fake this application's processes, so that no process runs and the fake records each one.
///
/// Every process gets an empty, successful result unless a [`with`](ProcessFake::with) pattern
/// matches its command. Keep the returned handle alive while the test exercises the application.
/// Dropping the handle lets processes run again, or makes an enclosing fake active again. HTTP
/// requests, console commands, and application scopes in the same application share the fake, and
/// separate applications never share fake state.
///
/// # Panics
///
/// Panics if called outside a request, a command, or
/// [`Application::scope`](crate::Application::scope).
///
/// ```
/// use laravel::{Application, process};
///
/// let app = Application::configure()
///     .replace_env(laravel::config::Env::default())
///     .create();
///
/// laravel::testing::__run(app.scope(async || {
///     let processes = process::fake().with("git *", "main\n");
///
///     let branch = process::run(["git", "branch", "--show-current"]).await.unwrap();
///
///     assert_eq!(branch.output(), "main\n");
///     processes.assert_ran("git branch --show-current");
/// }));
/// ```
#[track_caller]
pub fn fake() -> ProcessFake {
    let context = Context::expect("laravel::process::fake()");

    ProcessFake {
        recording: context.part::<crate::process::Fakes>().push(),
    }
}

/// Build a faked process's result for [`ProcessFake::with`].
///
/// The result succeeds with no output unless you change it. A nonzero exit code makes the run's
/// result [failed](super::ProcessResult::failed), as it would for a real process.
///
/// ```
/// use laravel::process;
///
/// let failed = process::result()
///     .output("Importing users...\n")
///     .error_output("No such file\n")
///     .exit_code(1);
/// ```
pub fn result() -> FakeResult {
    FakeResult::default()
}

/// Build results for successive runs of a faked command, for [`ProcessFake::with`].
///
/// Running the command again after the last result returns an error.
///
/// ```
/// use laravel::process;
///
/// let results = process::sequence(["first\n", "second\n"]);
/// ```
pub fn sequence<I>(results: I) -> FakeSequence
where
    I: IntoIterator,
    I::Item: Into<FakeResult>,
{
    FakeSequence(Mutex::new(results.into_iter().map(Into::into).collect()))
}

/// An active process fake, with assertions about the processes that ran.
///
/// The handle isn't `Clone`, because its lifetime decides when the fake is active.
#[must_use = "bind the process fake to a name, as in `let processes = process::fake();`, because dropping it lets processes run, and `let _ = ..` drops it straight away"]
pub struct ProcessFake {
    recording: FakeGuard<Recording>,
}

impl ProcessFake {
    /// Fake commands matching a pattern, where `*` matches anything.
    ///
    /// Patterns match the [command line](Invocation::command), such as `git status` for
    /// `["git", "status"]`, and the first matching pattern wins. A fake is a string of output, a
    /// [`result`], a [`sequence`], or a closure that receives the [`Invocation`] and returns a
    /// result.
    ///
    /// Faked output reaches [`on_output`](super::Process::on_output) and
    /// [`chunks`](super::RunningProcess::chunks) one line per chunk, with standard output first, so
    /// tests see the same chunks on every run.
    ///
    /// ```
    /// use laravel::process::{self, Invocation};
    /// # let app = laravel::Application::configure().replace_env(laravel::config::Env::default()).create();
    /// # laravel::testing::__run(app.scope(async || {
    /// let processes = process::fake()
    ///     .with("git rev-parse *", "a1b2c3\n")
    ///     .with("bash import.sh", process::result().exit_code(1))
    ///     .with("ls *", process::sequence(["first\n", "second\n"]))
    ///     .with("cat *", |process: &Invocation| process::result().output(process.command()));
    /// # }));
    /// ```
    pub fn with(self, pattern: &str, fake: impl Into<FakeHandler>) -> Self {
        let handler = Handler {
            pattern: pattern.to_owned(),
            fake: fake.into(),
        };
        self.recording.lock().handlers.push(handler);

        self
    }

    /// Fail any process that no pattern matches, instead of giving it an empty result.
    pub fn prevent_stray_processes(self) -> Self {
        self.recording.lock().prevent_stray_processes = true;

        self
    }

    /// The processes that ran, in order.
    pub fn ran(&self) -> Vec<Invocation> {
        self.recording.lock().ran.clone()
    }

    /// Assert that a process with this exact command line ran.
    ///
    /// # Panics
    ///
    /// Panics if no such process ran. The message lists the commands that did run.
    #[track_caller]
    pub fn assert_ran(&self, command: &str) -> &Self {
        let ran = self.ran();
        assert!(
            ran.iter().any(|process| process.command == command),
            "expected `{command}` to run; ran: {:?}",
            commands(&ran),
        );

        self
    }

    /// Assert that a process satisfying the predicate ran.
    ///
    /// ```
    /// # use laravel::process;
    /// # let app = laravel::Application::configure().replace_env(laravel::config::Env::default()).create();
    /// # laravel::testing::__run(app.scope(async || {
    /// # let processes = process::fake();
    /// # process::Process::new(["bash", "import.sh"]).path("scripts").run().await.unwrap();
    /// processes.assert_ran_where(|process| {
    ///     process.command() == "bash import.sh" && process.path().ends_with("scripts")
    /// });
    /// # }));
    /// ```
    ///
    /// # Panics
    ///
    /// Panics if no process satisfies the predicate, or if the predicate panics.
    #[track_caller]
    pub fn assert_ran_where(&self, predicate: impl Fn(&Invocation) -> bool) -> &Self {
        let ran = self.ran();
        assert!(
            ran.iter().any(predicate),
            "expected a process matching the predicate to run; ran: {:?}",
            commands(&ran),
        );

        self
    }

    /// Assert how many times a process with this exact command line ran, including zero.
    ///
    /// # Panics
    ///
    /// Panics if the process ran a different number of times.
    #[track_caller]
    pub fn assert_ran_times(&self, command: &str, times: usize) -> &Self {
        let actual = self.ran().iter().filter(|process| process.command == command).count();
        assert_eq!(
            actual, times,
            "expected `{command}` to run {times} time(s), but it ran {actual} time(s)"
        );

        self
    }

    /// Assert that exactly these command lines ran, in this order.
    ///
    /// # Panics
    ///
    /// Panics if other commands ran, or if the commands ran in another order.
    #[track_caller]
    pub fn assert_ran_in_order<I>(&self, expected: I) -> &Self
    where
        I: IntoIterator,
        I::Item: AsRef<str>,
    {
        let expected: Vec<String> = expected
            .into_iter()
            .map(|command| command.as_ref().to_owned())
            .collect();
        let ran = self.ran();
        assert_eq!(commands(&ran), expected, "expected the processes to run in this order");

        self
    }

    /// Assert that no process with this exact command line ran.
    ///
    /// # Panics
    ///
    /// Panics if such a process ran.
    #[track_caller]
    pub fn assert_not_ran(&self, command: &str) -> &Self {
        self.assert_ran_times(command, 0)
    }

    /// Assert that no process ran.
    ///
    /// # Panics
    ///
    /// Panics if any process ran. The message lists the commands that ran.
    #[track_caller]
    pub fn assert_nothing_ran(&self) -> &Self {
        let ran = self.ran();
        assert!(
            ran.is_empty(),
            "expected no processes to run; ran: {:?}",
            commands(&ran)
        );

        self
    }
}

impl fmt::Debug for ProcessFake {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProcessFake")
            .field("ran", &commands(&self.ran()))
            .finish_non_exhaustive()
    }
}

/// A faked process's output and exit code, or the way it fails.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FakeResult {
    pub(super) output: Vec<u8>,
    pub(super) error_output: Vec<u8>,
    pub(super) exit_code: i32,
    failure: Option<Failure>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Failure {
    TimedOut,
    FailedToStart(io::ErrorKind),
}

impl FakeResult {
    /// Set what the process writes to standard output.
    #[must_use]
    pub fn output(mut self, output: impl Into<Vec<u8>>) -> Self {
        self.output = output.into();
        self
    }

    /// Set what the process writes to standard error.
    #[must_use]
    pub fn error_output(mut self, output: impl Into<Vec<u8>>) -> Self {
        self.error_output = output.into();
        self
    }

    /// Set the exit code, which defaults to `0`.
    #[must_use]
    pub fn exit_code(mut self, code: i32) -> Self {
        self.exit_code = code;
        self
    }

    /// Time out, as a process that ran too long would.
    ///
    /// Running the process returns a [`ProcessTimedOut`](super::ProcessTimedOut) error, whose
    /// result holds this fake's output.
    ///
    /// ```
    /// use laravel::process;
    ///
    /// let slow = process::result().output("Importing...\n").timed_out();
    /// ```
    #[must_use]
    pub fn timed_out(mut self) -> Self {
        self.failure = Some(Failure::TimedOut);
        self
    }

    /// Fail to start, as a process whose program is missing or can't run would.
    ///
    /// Running the process returns an [`io::Error`] of this kind, as it would for a real process.
    ///
    /// ```
    /// use laravel::process;
    /// use std::io;
    ///
    /// let missing = process::result().failed_to_start(io::ErrorKind::NotFound);
    /// ```
    #[must_use]
    pub fn failed_to_start(mut self, kind: io::ErrorKind) -> Self {
        self.failure = Some(Failure::FailedToStart(kind));
        self
    }

    fn start_failure(&self, process: &Invocation) -> Option<crate::Error> {
        match self.failure {
            Some(Failure::FailedToStart(kind)) => Some(super::failed_to_start(process, kind.into())),
            _ => None,
        }
    }

    pub(super) fn times_out(&self) -> bool {
        self.failure == Some(Failure::TimedOut)
    }
}

/// Standard output, for a successful process.
impl From<&str> for FakeResult {
    fn from(output: &str) -> Self {
        result().output(output)
    }
}

/// Standard output, for a successful process.
impl From<String> for FakeResult {
    fn from(output: String) -> Self {
        result().output(output)
    }
}

/// Successive results for a faked command, from [`sequence`].
#[derive(Debug)]
pub struct FakeSequence(Mutex<VecDeque<FakeResult>>);

/// A fake for [`ProcessFake::with`], made from a string of output, a [`result`], a [`sequence`],
/// or a closure that returns a result.
#[derive(Clone)]
pub struct FakeHandler(Arc<Fake>);

enum Fake {
    Result(FakeResult),
    Sequence(FakeSequence),
    Callback(Box<dyn Fn(&Invocation) -> FakeResult + Send + Sync>),
}

impl From<FakeResult> for FakeHandler {
    fn from(result: FakeResult) -> Self {
        Self(Arc::new(Fake::Result(result)))
    }
}

impl From<&str> for FakeHandler {
    fn from(output: &str) -> Self {
        FakeResult::from(output).into()
    }
}

impl From<String> for FakeHandler {
    fn from(output: String) -> Self {
        FakeResult::from(output).into()
    }
}

impl From<FakeSequence> for FakeHandler {
    fn from(sequence: FakeSequence) -> Self {
        Self(Arc::new(Fake::Sequence(sequence)))
    }
}

impl<F, R> From<F> for FakeHandler
where
    F: Fn(&Invocation) -> R + Send + Sync + 'static,
    R: Into<FakeResult>,
{
    fn from(callback: F) -> Self {
        Self(Arc::new(Fake::Callback(Box::new(move |process| {
            callback(process).into()
        }))))
    }
}

impl fmt::Debug for FakeHandler {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &*self.0 {
            Fake::Result(result) => f.debug_tuple("FakeHandler").field(result).finish(),
            Fake::Sequence(sequence) => f.debug_tuple("FakeHandler").field(sequence).finish(),
            Fake::Callback(_) => f.debug_tuple("FakeHandler").field(&"callback").finish(),
        }
    }
}

/// The application's active fakes.
#[derive(Debug, Default)]
pub struct Fakes(FakeStack<Recording>);

impl std::ops::Deref for Fakes {
    type Target = FakeStack<Recording>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Fakes {
    pub(super) fn intercept(&self, process: &Invocation) -> Option<Result<FakeResult>> {
        let recording = self.active()?;
        let (handler, prevent_stray_processes) = {
            let state = recording.lock();
            let handler = state
                .handlers
                .iter()
                .find(|handler| process.command.resembles(&handler.pattern))
                .map(|handler| (handler.pattern.clone(), handler.fake.clone()));
            (handler, state.prevent_stray_processes)
        };

        // Run callbacks outside the lock, since they may reenter the fake...
        let result = match handler {
            Some((pattern, fake)) => fake.resolve(&pattern, process),
            None if prevent_stray_processes => Err(crate::error::fail(format!(
                "attempted to run `{}` without a matching process fake",
                process.command
            ))),
            None => Ok(FakeResult::default()),
        };
        if result.is_ok() {
            recording.lock().ran.push(process.clone());
        }

        Some(result.and_then(|faked| match faked.start_failure(process) {
            Some(error) => Err(error),
            None => Ok(faked),
        }))
    }
}

impl FakeHandler {
    fn resolve(&self, pattern: &str, process: &Invocation) -> Result<FakeResult> {
        match &*self.0 {
            Fake::Result(result) => Ok(result.clone()),
            Fake::Callback(callback) => Ok(callback(process)),
            Fake::Sequence(sequence) => sequence
                .0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .pop_front()
                .ok_or_else(|| {
                    crate::error::fail(format!(
                        "the process fake sequence for `{pattern}` has no results left for `{}`",
                        process.command
                    ))
                }),
        }
    }
}

#[derive(Default)]
pub struct Recording(Mutex<State>);

impl std::fmt::Debug for Recording {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("Recording").finish_non_exhaustive()
    }
}

impl Recording {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[derive(Default)]
struct State {
    handlers: Vec<Handler>,
    prevent_stray_processes: bool,
    ran: Vec<Invocation>,
}

struct Handler {
    pattern: String,
    fake: FakeHandler,
}

fn commands(ran: &[Invocation]) -> Vec<&str> {
    ran.iter().map(Invocation::command).collect()
}
