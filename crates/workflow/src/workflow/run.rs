use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::future::{Future, IntoFuture};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use futures_util::future::BoxFuture;
use jiff::{Timestamp, ZonedDateTimeArithmetic};
use serde::Serialize;
use serde::de::DeserializeOwned;
use tracing::Instrument;

use super::ErasedStore;
use super::advance::now;
use super::store::{Entry, EntryStatus, Kind, Lease, Waited};
use super::{RunId, Token};
use crate::errors::panic;
use crate::time::Moment;
use crate::time::MomentInternals as _;
use crate::{Error, Result};

/// How many times a step runs before it fails for good, unless it sets [`Step::tries`].
const TRIES: u32 = 3;

/// How long a step waits before each retry, unless it sets [`Step::backoff`]. The last repeats.
const BACKOFF: [Duration; 2] = [Duration::from_secs(10), Duration::from_secs(60)];

/// How many times a run may read one inbox. Every read replays on every advance.
const INBOX_READS: u32 = 1000;

/// One advance of a workflow run, which the workflow's `handle` method receives.
///
/// Every durable operation is a method on the run: [`step`](Self::step), [`sleep`](Self::sleep),
/// [`sleep_until`](Self::sleep_until), [`wait_for`](Self::wait_for), [`wait`](Self::wait),
/// [`inbox_for`](Self::inbox_for), and [`inbox`](Self::inbox).
///
/// Each advance calls `handle` from the top. An operation that the run already recorded returns
/// its recorded result at once, and the first operation that isn't recorded does its work. When
/// the run must wait for a sleep, a token, or a step's retry, it suspends. The current advance
/// ends, and a later advance continues from there.
pub struct Run {
    id: RunId,
    lease: Lease,
    started_at: Timestamp,
    store: Arc<dyn ErasedStore>,
    workflow: &'static str,
    replacements: HashMap<String, String>,
    state: Mutex<State>,
    attributes: Mutex<BTreeMap<String, String>>,
}

#[derive(Default)]
pub(super) struct State {
    journal: HashMap<(Kind, String), Entry>,
    /// The operations this advance has reached, to catch a name used twice.
    reached: HashSet<(Kind, String)>,
    /// How many unnamed sleeps this advance has reached, which numbers them.
    sleeps: u32,
    /// How many waits and inboxes without a token this advance has made, which numbers their
    /// tokens.
    waits: u32,
    /// How many operations are doing work or talking to the store.
    active: usize,
    /// An unnamed sleep can't overlap another operation.
    unnamed_sleeping: bool,
    /// Whether an operation suspended the run.
    suspended: bool,
    /// The earliest time an operation that suspended the run has something to do.
    wake_at: Option<Timestamp>,
    /// The last operation that returned, which an error names.
    passed: Option<String>,
    pub(super) ending: Option<Ending>,
}

/// Why an advance must end however `handle` goes on.
#[derive(Debug)]
pub(super) enum Ending {
    /// The run broke a rule the runtime checks, or its journal doesn't decode: it fails.
    Broken(Error),
    /// The store couldn't be read or written: the advance fails, and the queue retries it.
    Store(Error),
    /// The advance lost its lease, because the run was cancelled or another worker claimed it.
    Lost,
}

impl Run {
    #[expect(clippy::too_many_arguments, reason = "internal constructor for one claimed advance")]
    pub(super) fn new(
        id: RunId,
        lease: Lease,
        workflow: &'static str,
        started_at: Timestamp,
        store: Arc<dyn ErasedStore>,
        entries: Vec<Entry>,
        attributes: BTreeMap<String, String>,
        replacements: HashMap<String, String>,
    ) -> Self {
        let journal = entries
            .into_iter()
            .map(|entry| ((entry.kind, entry.name.clone()), entry))
            .collect();

        Self {
            id,
            lease,
            started_at,
            store,
            workflow,
            replacements,
            state: Mutex::new(State {
                journal,
                ..State::default()
            }),
            attributes: Mutex::new(attributes),
        }
    }

    /// The run's labels, set with [`PendingStart::attribute`](super::PendingStart::attribute) and
    /// [`set_attribute`](Self::set_attribute).
    #[must_use]
    pub fn attributes(&self) -> BTreeMap<String, String> {
        self.attributes.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// Label the run, such as with the phase it has reached.
    ///
    /// `workflow:list --attribute` finds runs by their labels, and `workflow:show` shows them. When
    /// you set the same name twice, the last value wins.
    ///
    /// The run saves its attributes when the advance ends, whether the run suspends, completes, or
    /// fails. A replay sets each attribute again in the same order, so it ends with the same values
    /// and writes nothing.
    ///
    /// ```no_run
    /// # use laravel::workflow::Run;
    /// # fn example(run: &Run) {
    /// run.set_attribute("phase", "shipping");
    /// # }
    /// ```
    pub fn set_attribute(&self, name: impl Into<String>, value: impl Into<String>) {
        let (name, value) = (name.into(), value.into());
        self.attributes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(name, value);
    }

    /// The run's ID, which [`start`](super::Workflow::start) returned.
    ///
    /// The ID is the same in every advance, so together with a step's name it makes a stable
    /// idempotency key.
    #[must_use]
    pub const fn id(&self) -> RunId {
        self.id
    }

    /// When the run started, which is the same in every advance.
    #[must_use]
    pub const fn started_at(&self) -> Timestamp {
        self.started_at
    }

    /// Run `work` once and record its result under `name`.
    ///
    /// The work is any future that returns a `laravel::Result<T>`, where `T` serializes, such as
    /// an async method call or an async block. Pass the future without `.await`. The run awaits it
    /// only when the journal has no result for the step, and otherwise returns the recorded result.
    ///
    /// A step that fails runs again, for up to three tries. It waits 10 seconds before the second
    /// try and a minute before the third, unless the error sets another time with [`retry_after`].
    /// A step that returns [`fatal`] or runs out of tries fails with a [`StepFailed`] error. A
    /// panic in the step counts as a failed try.
    ///
    /// ```no_run
    /// # use laravel::workflow::Run;
    /// # async fn charge() -> laravel::Result<String> { Ok(String::new()) }
    /// use laravel::time::ToSpan;
    ///
    /// # async fn example(run: &Run) -> laravel::Result<()> {
    /// let receipt = run
    ///     .step("charge card", charge())
    ///     .tries(5)
    ///     .backoff([10.seconds(), 1.minutes()])
    ///     .timeout(30.seconds())
    ///     .await?;
    /// # Ok(()) }
    /// ```
    pub fn step<W>(&self, name: impl Into<String>, work: W) -> Step<'_, W> {
        Step {
            run: self,
            name: name.into(),
            work,
            tries: TRIES,
            backoff: BACKOFF.to_vec(),
            timeout: None,
        }
    }

    /// Suspend the run for `span`, such as `3.days()`.
    ///
    /// No worker holds the run while it sleeps. The run numbers its sleeps in the order it reaches
    /// them. A sleep that overlaps another operation, such as inside `task::try_join!`, needs a
    /// name, as in `run.sleep(1.hours()).named("cooling off")`.
    pub fn sleep(&self, span: impl Into<ZonedDateTimeArithmetic>) -> Sleep<'_> {
        Sleep {
            run: self,
            until: Until::After(crate::clock::exact_duration(span)),
            name: None,
        }
    }

    /// Suspend the run until `time`, which is a [`Timestamp`] or a
    /// [`ZonedDateTime`](crate::time::ZonedDateTime).
    pub fn sleep_until(&self, time: impl Into<Timestamp>) -> Sleep<'_> {
        Sleep {
            run: self,
            until: Until::At(time.into()),
            name: None,
        }
    }

    /// Suspend the run until [`workflow::resume`](super::resume) gives `token` a value, then
    /// return the value.
    ///
    /// The token identifies the wait, so a run waits for each token once. The token is a string,
    /// or a [`Token<T>`](super::Token) that names the value's type for the code that resumes it.
    ///
    /// Reaching the wait claims the token, so the run owns it until the run completes, fails, or
    /// is cancelled, and [`workflow::resume`](super::resume) gives its values only to this run.
    /// If another unfinished run owns the token, the run fails with an error that names the
    /// owner. To keep the values resumed before the run reaches the wait, claim the token when the
    /// run starts with [`PendingStart::claim`](super::PendingStart::claim).
    /// To stop waiting after a while, add [`Wait::timeout`], which returns `None` when the time
    /// passes.
    pub fn wait_for<T>(&self, token: impl Into<Token<T>>) -> Wait<'_, T> {
        let token = token.into();

        Wait {
            run: self,
            kind: Kind::Wait,
            name: token.as_str().to_owned(),
            token,
            number: 1,
        }
    }

    /// Wait for a token that the run generates, so a [resume URL](Wait::resume_url) needs no token
    /// of your own.
    ///
    /// Build the URL from the wait, send it in a step, and then await the wait:
    ///
    /// ```no_run
    /// # use laravel::workflow::Run;
    /// # #[derive(serde::Serialize, serde::Deserialize)] enum Decision { Approved, Rejected }
    /// # async fn email(approve: String, reject: String) -> laravel::Result<()> { Ok(()) }
    /// use laravel::time::ToSpan;
    ///
    /// # async fn example(run: &Run) -> laravel::Result<()> {
    /// let decision = run.wait::<Decision>();
    /// let approve = decision.resume_url(Decision::Approved)?.to_string();
    /// let reject = decision.resume_url(Decision::Rejected)?.to_string();
    ///
    /// run.step("email the manager", email(approve, reject)).await?;
    ///
    /// let decision = decision.timeout(3.days()).await?;
    /// # Ok(()) }
    /// ```
    ///
    /// The token is the run's ID and a number, such as `0193b1a2-….1`, so every advance generates
    /// the same token. The run numbers waits and [inboxes](Self::inbox) without a token together,
    /// in the order it makes them. If you add a new wait before an existing one, the existing wait's
    /// token changes, and a URL that a run in progress already sent no longer reaches it. When that
    /// matters, use [`wait_for`](Self::wait_for) with a token of your own. Making a wait while
    /// another operation is running, such as inside `task::try_join!`, fails the run, because the
    /// order could change on a replay.
    pub fn wait<T>(&self) -> Wait<'_, T> {
        self.wait_for(self.generate_token("a wait", "wait_for"))
    }

    /// Open an inbox for `token`, which is a wait that takes many values.
    ///
    /// Each call to [`next`](Inbox::next) suspends the run until a value arrives, and the inbox
    /// returns the values in the order they arrived. A run can loop over approvals, replies, or
    /// webhook deliveries this way:
    ///
    /// ```no_run
    /// # use std::collections::HashSet;
    /// # use laravel::workflow::Run;
    /// # #[derive(serde::Serialize, serde::Deserialize)] struct Vote { approver_id: i64, approve: bool }
    /// use laravel::time::ToSpan;
    ///
    /// # async fn example(run: &Run, expense_id: i64) -> laravel::Result<bool> {
    /// let mut votes = run.inbox_for::<Vote>(format!("expenses.{expense_id}.votes"));
    /// let mut approvers = HashSet::new();
    ///
    /// while let Some(vote) = votes.next().timeout(5.days()).await? {
    ///     if !vote.approve {
    ///         return Ok(false);
    ///     }
    ///
    ///     approvers.insert(vote.approver_id);
    ///
    ///     if approvers.len() == 2 {
    ///         return Ok(true);
    ///     }
    /// }
    ///
    /// Ok(false)
    /// # }
    /// ```
    ///
    /// [`workflow::resume`](super::resume) adds a value to the token's inbox. The first read
    /// claims the token for the run, as [`wait_for`](Self::wait_for) does, and the inbox returns
    /// every value that arrived after the run claimed it, including values that arrived while the
    /// run wasn't reading. A run may read one inbox at most 1,000 times.
    pub fn inbox_for<T>(&self, token: impl Into<Token<T>>) -> Inbox<'_, T> {
        Inbox {
            run: self,
            token: token.into(),
            reads: 0,
            received: 0,
        }
    }

    /// Open an inbox for a token that the run generates, as [`wait`](Self::wait) does for a single
    /// value.
    ///
    /// Build the inbox's [resume URLs](Inbox::resume_url) before its first read, and send them in
    /// a step.
    pub fn inbox<T>(&self) -> Inbox<'_, T> {
        self.inbox_for(self.generate_token("an inbox", "inbox_for"))
    }

    /// The next generated token. Fails the run when another operation is running, since the
    /// order could change on a replay.
    fn generate_token<T>(&self, what: &str, method: &str) -> Token<T> {
        let mut state = self.state();
        if state.has_pending_operation() {
            let error = crate::error::fail(format!(
                "the workflow `{}` makes {what} without a token while another operation is running: \
                     give it a token, as in `run.{method}::<T>(\"..\")`",
                self.workflow
            ));
            state.ending.get_or_insert(Ending::Broken(error));
        }
        state.waits += 1;

        Token::new(format!("{}.{}", self.id, state.waits))
    }

    /// Resolve the workflow's services, which the generated `handle` awaits before the user's.
    #[doc(hidden)]
    pub async fn __prepare<T>(&self, resolve: impl Future<Output = Result<T>>) -> Result<T> {
        let _active = self.activate();

        resolve.await
    }

    pub(super) fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Mark an operation as busy until the guard drops, so the executor waits for it.
    fn activate(&self) -> Active<'_> {
        self.state().active += 1;

        Active(Some(self))
    }

    /// Check the operation's name and return what the journal holds for it. Fails the run when
    /// the name was already used, or an unnamed sleep overlaps another operation. Halts without
    /// returning if the advance has already lost its lease or hit a store error.
    async fn reach(&self, kind: Kind, name: &str, unnamed_sleep: bool) -> Result<Option<Entry>> {
        let recorded = {
            let mut state = self.state();
            match &state.ending {
                Some(Ending::Broken(error)) => return Err(error.clone()),
                Some(Ending::Lost | Ending::Store(_)) => None,
                None => {
                    if state.unnamed_sleeping || (unnamed_sleep && state.has_pending_operation()) {
                        let error = crate::error::fail(format!(
                            "the workflow `{}` has a sleep that overlaps another operation: name it, as in \
                                 `run.sleep(..).named(\"..\")`",
                            self.workflow
                        ));
                        return Err(state.break_with(error));
                    }
                    if !state.reached.insert((kind, name.to_owned())) {
                        let what = match kind {
                            Kind::Step => format!("the step `{name}` runs twice: give each step its own name"),
                            Kind::Sleep => format!("the sleep `{name}` is reached twice: give each sleep its own name"),
                            Kind::Wait => {
                                format!("the token `{name}` is waited for twice: give each wait its own token")
                            }
                            Kind::Inbox => {
                                format!("the inbox read `{name}` is reached twice: read each token's inbox once")
                            }
                        };
                        let error = crate::error::fail(format!("the workflow `{}` {what}", self.workflow));
                        return Err(state.break_with(error));
                    }

                    Some(state.journal.get(&(kind, name.to_owned())).cloned())
                }
            }
        };

        match recorded {
            Some(entry) => Ok(entry),
            None => std::future::pending().await,
        }
    }

    /// Note that an operation returned, for errors that name the last one.
    fn pass(&self, kind: Kind, name: &str) {
        self.state().passed = Some(format!("{} `{name}`", kind.as_str()));
    }

    pub(super) fn passed(&self) -> Option<String> {
        self.state().passed.clone()
    }

    /// Fail the run for a rule violation, and return the error for `handle` to see.
    fn break_with(&self, error: Error) -> Error {
        self.state().break_with(error)
    }

    /// Suspend the run until `wake_at`, or until a resume when it's `None`, and never return.
    async fn suspend<T>(&self, wake_at: Option<Timestamp>, unnamed_sleep: bool) -> T {
        {
            let mut state = self.state();
            state.suspended = true;
            state.unnamed_sleeping |= unnamed_sleep;
            if let Some(wake_at) = wake_at {
                state.wake_at = Some(state.wake_at.map_or(wake_at, |earliest| earliest.min(wake_at)));
            }
        }

        std::future::pending().await
    }
}

impl State {
    fn break_with(&mut self, error: Error) -> Error {
        self.ending.get_or_insert(Ending::Broken(error.clone()));

        error
    }

    fn is_halted(&self) -> bool {
        matches!(self.ending, Some(Ending::Lost | Ending::Store(_)))
    }

    fn has_pending_operation(&self) -> bool {
        self.is_busy() || self.suspended
    }

    /// Whether `handle` is waiting on an operation that is doing work.
    pub(super) const fn is_busy(&self) -> bool {
        self.active > 0
    }

    pub(super) const fn suspension(&self) -> Option<Option<Timestamp>> {
        if self.suspended { Some(self.wake_at) } else { None }
    }
}

impl fmt::Debug for Run {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Run")
            .field("id", &self.id)
            .field("workflow", &self.workflow)
            .finish_non_exhaustive()
    }
}

struct Active<'a>(Option<&'a Run>);

impl Active<'_> {
    fn deactivate(&mut self) {
        if let Some(run) = self.0.take() {
            run.state().active -= 1;
        }
    }

    /// End the advance without returning to `handle`. Any sibling operation still active finishes
    /// first, and then `drive` stops polling `handle`.
    async fn halt<T>(&mut self, ending: Ending) -> T {
        if let Some(run) = self.0.take() {
            let mut state = run.state();
            state.active -= 1;
            state.ending.get_or_insert(ending);
        }

        std::future::pending().await
    }

    /// Save an entry. Halts the advance when the store fails or the advance lost its lease.
    async fn record(&mut self, entry: Entry) {
        let Some(run) = self.0 else {
            return std::future::pending().await;
        };
        if matches!(run.state().ending, Some(Ending::Lost)) {
            self.deactivate();
            return std::future::pending().await;
        }
        let written = run.store.record(run.id, &run.lease, entry.clone()).await;
        self.leased(written).await;
        let halted = {
            let mut state = run.state();
            state.journal.insert((entry.kind, entry.name.clone()), entry);
            state.is_halted()
        };
        if halted {
            self.deactivate();
            std::future::pending().await
        }
    }

    /// Check a write under the run's lease. Halts the advance when the store failed or the advance
    /// lost its lease.
    async fn leased(&mut self, written: Result<bool>) {
        match written {
            Ok(true) => {}
            Ok(false) => self.halt(Ending::Lost).await,
            Err(error) => self.halt(Ending::Store(error)).await,
        }
    }
}

impl Drop for Active<'_> {
    fn drop(&mut self) {
        self.deactivate();
    }
}

fn later(time: Timestamp, after: Duration) -> Timestamp {
    time.checked_add(after).unwrap_or(Timestamp::MAX)
}

fn entry(kind: Kind, name: &str, status: EntryStatus, started_at: Timestamp) -> Entry {
    Entry {
        kind,
        name: name.to_owned(),
        status,
        tries: 0,
        output: None,
        error: None,
        wake_at: None,
        started_at,
        finished_at: None,
    }
}

/// A step's work, name, and options, built by [`Run::step`].
///
/// Await the step to run the work, or to return the result that the run recorded for it.
#[must_use = "a step does nothing unless awaited"]
pub struct Step<'r, W> {
    run: &'r Run,
    name: String,
    work: W,
    tries: u32,
    backoff: Vec<Duration>,
    timeout: Option<Duration>,
}

impl<W> fmt::Debug for Step<'_, W> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Step")
            .field("name", &self.name)
            .field("tries", &self.tries)
            .finish_non_exhaustive()
    }
}

impl<W> Step<'_, W> {
    /// Set how many times the step may run, which is at least one and defaults to three.
    pub fn tries(mut self, tries: u32) -> Self {
        self.tries = tries.max(1);
        self
    }

    /// Set how long to wait before each retry, in order.
    ///
    /// The last delay repeats once the list runs out. The default is 10 seconds, then a minute.
    pub fn backoff(mut self, delays: impl IntoIterator<Item = impl Into<ZonedDateTimeArithmetic>>) -> Self {
        self.backoff = delays.into_iter().map(crate::clock::exact_duration).collect();
        self
    }

    /// Set how long one try may run. A try that runs longer fails.
    pub fn timeout(mut self, timeout: impl Into<ZonedDateTimeArithmetic>) -> Self {
        self.timeout = Some(crate::clock::exact_duration(timeout));
        self
    }
}

impl<'r, W, T> IntoFuture for Step<'r, W>
where
    W: IntoFuture<Output = Result<T>> + Send + 'r,
    W::IntoFuture: Send + 'r,
    T: Serialize + DeserializeOwned + Send + 'r,
{
    type Output = Result<T>;
    type IntoFuture = BoxFuture<'r, Result<T>>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(self.run())
    }
}

impl<'r, W, T> Step<'r, W>
where
    W: IntoFuture<Output = Result<T>> + Send + 'r,
    W::IntoFuture: Send + 'r,
    T: Serialize + DeserializeOwned + Send + 'r,
{
    async fn run(self) -> Result<T> {
        let Self {
            run,
            name,
            work,
            tries: max_tries,
            backoff,
            timeout,
        } = self;
        let recorded = run.reach(Kind::Step, &name, false).await?;
        let mut tried = 0;
        if let Some(recorded) = &recorded {
            match recorded.status {
                EntryStatus::Completed => {
                    run.pass(Kind::Step, &name);
                    return decode(run, &name, recorded.output.as_deref().unwrap_or("null"));
                }
                EntryStatus::Failed => {
                    run.pass(Kind::Step, &name);
                    return Err(StepFailed::new(&name, recorded.error.clone().unwrap_or_default()).into());
                }
                EntryStatus::Pending => match recorded.wake_at {
                    Some(wake_at) if wake_at > now() => return run.suspend(Some(wake_at), false).await,
                    _ => tried = recorded.tries,
                },
            }
        }
        let started_at = recorded.as_ref().map_or_else(now, |recorded| recorded.started_at);

        let mut active = run.activate();
        let tries = tried + 1;
        let (output, tries) = match run.replacements.get(&name) {
            Some(replacement) => (decode(run, &name, replacement), tried),
            None => (attempt(run, &name, tries, timeout, work).await, tries),
        };
        let mut entry = entry(Kind::Step, &name, EntryStatus::Completed, started_at);
        entry.tries = tries;
        match output {
            Ok(value) => {
                entry.output = Some(serde_json::to_string(&value)?);
                entry.finished_at = Some(now());
                active.record(entry).await;
                run.pass(Kind::Step, &name);

                Ok(value)
            }
            Err(error) => {
                let message = format!("{error:#}");
                entry.error = Some(message.clone());
                if error.is::<Fatal>() || tries >= max_tries {
                    entry.status = EntryStatus::Failed;
                    entry.finished_at = Some(now());
                    active.record(entry).await;
                    run.pass(Kind::Step, &name);

                    return Err(StepFailed::new(&name, message).into());
                }

                let wake_at = match error.downcast_ref::<RetryAfter>() {
                    Some(RetryAfter { at, .. }) => Timestamp::try_from(at.time()).unwrap_or(Timestamp::MAX),
                    None => later(now(), backoff_after(&backoff, tries)),
                };
                entry.status = EntryStatus::Pending;
                entry.wake_at = Some(wake_at);
                active.record(entry).await;
                crate::foundation::telemetry::logging(&error, || {
                    tracing::warn!(
                        target: crate::foundation::telemetry::WORKFLOW_TARGET,
                        run = %run.id,
                        workflow = run.workflow,
                        step = %name,
                        attempt = tries,
                        error = %message,
                        "A workflow step failed, and will be tried again",
                    )
                });
                drop(active);

                run.suspend(Some(wake_at), false).await
            }
        }
    }
}

/// The wait before the retry after `tries` tries: the last delay repeats once the list runs out.
fn backoff_after(backoff: &[Duration], tries: u32) -> Duration {
    let index = usize::try_from(tries.saturating_sub(1)).unwrap_or(usize::MAX);

    backoff
        .get(index)
        .or_else(|| backoff.last())
        .copied()
        .unwrap_or_default()
}

/// Try a step's work once, within its timeout, counting a panic as a failed try.
async fn attempt<W, T>(run: &Run, name: &str, tries: u32, timeout: Option<Duration>, work: W) -> Result<T>
where
    W: IntoFuture<Output = Result<T>>,
{
    let span = tracing::info_span!(
        target: crate::foundation::telemetry::WORKFLOW_TARGET,
        "step",
        workflow.run = %run.id,
        workflow.name = run.workflow,
        workflow.step = %name,
        workflow.attempt = i64::from(tries),
        otel.name = %format_args!("step {name}"),
        sentry.name = %format_args!("step {name}"),
        sentry.op = "workflow.step",
        otel.status_code = tracing::field::Empty,
    );
    let current = CurrentStep {
        key: format!("{}:{name}", run.id),
        name: name.to_owned(),
        attempt: tries,
    };
    let work = CURRENT_STEP.scope(current, work.into_future());
    let limited = async move {
        match timeout {
            Some(limit) => tokio::time::timeout(limit, work).await.unwrap_or_else(|_| {
                Err(crate::error::fail(format!(
                    "the step ran longer than its timeout of {}",
                    crate::time::ExactDuration::from(limit)
                )))
            }),
            None => work.await,
        }
    };

    let output = panic::catch(limited).instrument(span.clone()).await;
    if let Err(error) = &output {
        crate::foundation::telemetry::fail(&span, error);
    }

    output
}

tokio::task_local! {
    static CURRENT_STEP: CurrentStep;
}

/// The step whose work is running, as [`current_step`] returns it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CurrentStep {
    key: String,
    name: String,
    attempt: u32,
}

impl CurrentStep {
    /// A key that is the same on every try of the step and differs between steps and runs.
    ///
    /// The key is the run's ID and the step's name, as in `0193b1a2-…:charge card`. Pass it as an
    /// API's idempotency key, so a try that runs again after a crash doesn't repeat the call.
    #[must_use]
    pub fn key(&self) -> &str {
        &self.key
    }

    /// The step's name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The number of this try, counting from 1.
    #[must_use]
    pub const fn attempt(&self) -> u32 {
        self.attempt
    }
}

/// Return the step whose work is running.
///
/// The step has a stable [`key`](CurrentStep::key) to use as an API's idempotency key, and the
/// try's [`attempt`](CurrentStep::attempt) number.
///
/// ```no_run
/// # struct Stripe;
/// # impl Stripe { async fn charge(&self, cents: i64, key: &str) -> laravel::Result<String> { Ok(String::new()) } }
/// use laravel::workflow;
///
/// async fn charge(stripe: &Stripe, cents: i64) -> laravel::Result<String> {
///     let step = workflow::current_step();
///
///     stripe.charge(cents, step.key()).await
/// }
/// ```
///
/// # Panics
///
/// Panics if called outside a step's work, such as in `handle` itself.
#[must_use]
#[track_caller]
pub fn current_step() -> CurrentStep {
    CURRENT_STEP
        .try_with(Clone::clone)
        .unwrap_or_else(|_| panic!("laravel::workflow::current_step() is called outside a workflow step's work"))
}

fn decode<T: DeserializeOwned>(run: &Run, name: &str, output: &str) -> Result<T> {
    serde_json::from_str(output).map_err(|error| {
        run.break_with(crate::error::fail(format!(
            "the step `{name}` of the workflow `{}` recorded a value that doesn't decode as `{}`: {error}",
            run.workflow,
            std::any::type_name::<T>()
        )))
    })
}

#[derive(Debug, Clone, Copy)]
enum Until {
    After(Duration),
    At(Timestamp),
}

/// A sleep, built by [`Run::sleep`] or [`Run::sleep_until`].
///
/// Await the sleep to suspend the run until the time comes.
#[derive(Debug)]
#[must_use = "a sleep does nothing unless awaited"]
pub struct Sleep<'r> {
    run: &'r Run,
    until: Until,
    name: Option<String>,
}

impl Sleep<'_> {
    /// Name the sleep, so `workflow:show` lists it by name.
    ///
    /// A sleep that overlaps another operation needs a name.
    pub fn named(mut self, name: impl Into<String>) -> Self {
        self.name = Some(name.into());
        self
    }

    async fn run(self) -> Result<()> {
        let run = self.run;
        let unnamed = self.name.is_none();
        let name = self.name.unwrap_or_else(|| {
            let mut state = run.state();
            state.sleeps += 1;
            format!("sleep {}", state.sleeps)
        });
        let recorded = run.reach(Kind::Sleep, &name, unnamed).await?;

        let mut active = run.activate();
        let wake_at = match &recorded {
            Some(recorded) if recorded.status == EntryStatus::Completed => {
                run.pass(Kind::Sleep, &name);
                return Ok(());
            }
            Some(recorded) => recorded.wake_at.unwrap_or_else(now),
            None => {
                let started_at = now();
                let wake_at = match self.until {
                    Until::After(duration) => later(started_at, duration),
                    Until::At(time) => time,
                };
                let mut entry = entry(Kind::Sleep, &name, EntryStatus::Pending, started_at);
                entry.wake_at = Some(wake_at);
                active.record(entry).await;
                wake_at
            }
        };
        if wake_at > now() {
            drop(active);
            return run.suspend(Some(wake_at), unnamed).await;
        }

        let started_at = recorded.map_or(wake_at, |recorded| recorded.started_at);
        let mut entry = entry(Kind::Sleep, &name, EntryStatus::Completed, started_at);
        entry.wake_at = Some(wake_at);
        entry.finished_at = Some(now());
        active.record(entry).await;
        run.pass(Kind::Sleep, &name);

        Ok(())
    }
}

impl<'r> IntoFuture for Sleep<'r> {
    type Output = Result<()>;
    type IntoFuture = BoxFuture<'r, Result<()>>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(self.run())
    }
}

/// A wait for a token's value, built by [`Run::wait_for`], [`Run::wait`], or [`Inbox::next`].
///
/// Await the wait to suspend the run until [`workflow::resume`](super::resume) gives the token a
/// value.
#[derive(Debug)]
#[must_use = "a wait does nothing unless awaited"]
pub struct Wait<'r, T> {
    run: &'r Run,
    token: Token<T>,
    /// The journal entry: a wait's token, or an inbox's token and the read's number.
    kind: Kind,
    name: String,
    /// Which of the token's values the wait reads, counting from 1.
    number: u32,
}

impl<'r, T> Wait<'r, T> {
    /// The token that the wait is for, which [`workflow::resume`](super::resume) resumes with a
    /// `T`.
    #[must_use]
    pub const fn token(&self) -> &Token<T> {
        &self.token
    }

    /// Build a [resume URL](super::resume_url) that resumes this wait with `value`.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`workflow::resume_url`](super::resume_url).
    #[track_caller]
    pub fn resume_url(&self, value: impl Into<T>) -> Result<super::ResumeUrl>
    where
        T: Serialize,
    {
        super::resume_url(&self.token, value.into())
    }

    /// Build a [webhook URL](super::webhook_url) that resumes this wait with a request's JSON
    /// body.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`workflow::webhook_url`](super::webhook_url).
    #[track_caller]
    pub fn webhook_url(&self) -> Result<super::ResumeUrl> {
        super::webhook_url(&self.token)
    }

    /// Stop waiting after `span`, such as `11.days()`.
    ///
    /// The wait returns `Some(value)` if a resume comes first, and `None` if the time passes
    /// first.
    pub fn timeout(self, span: impl Into<ZonedDateTimeArithmetic>) -> TimedWait<'r, T> {
        TimedWait {
            wait: self,
            timeout: crate::clock::exact_duration(span),
        }
    }
}

impl<'r, T: DeserializeOwned + Send + 'r> IntoFuture for Wait<'r, T> {
    type Output = Result<T>;
    type IntoFuture = BoxFuture<'r, Result<T>>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(async move {
            let value = wait(&self, None).await?;
            let value = value.ok_or_else(|| crate::error::fail("the wait has no timeout, but timed out"))?;

            decode_value(self.run, &self.name, &value)
        })
    }
}

/// A wait with a timeout, built by [`Wait::timeout`].
///
/// Awaiting it returns `Some(value)` if a resume comes first, or `None` if the time passes
/// first.
#[derive(Debug)]
#[must_use = "a wait does nothing unless awaited"]
pub struct TimedWait<'r, T> {
    wait: Wait<'r, T>,
    timeout: Duration,
}

impl<'r, T: DeserializeOwned + Send + 'r> IntoFuture for TimedWait<'r, T> {
    type Output = Result<Option<T>>;
    type IntoFuture = BoxFuture<'r, Result<Option<T>>>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(async move {
            match wait(&self.wait, Some(self.timeout)).await? {
                Some(value) => decode_value(self.wait.run, &self.wait.name, &value).map(Some),
                None => Ok(None),
            }
        })
    }
}

/// Wait for the token's value, as JSON, or `None` once the timeout has passed.
async fn wait<T>(wait: &Wait<'_, T>, timeout: Option<Duration>) -> Result<Option<String>> {
    let Wait {
        run,
        token,
        kind,
        name,
        number,
    } = wait;
    let (run, kind) = (*run, *kind);
    let recorded = run.reach(kind, name, false).await?;
    if let Some(Entry {
        status: EntryStatus::Completed,
        output,
        ..
    }) = recorded
    {
        run.pass(kind, name);
        return Ok(output);
    }

    let mut active = run.activate();
    let (started_at, wake_at) = match recorded {
        Some(recorded) => (recorded.started_at, recorded.wake_at),
        None => {
            let started_at = now();
            let wake_at = timeout.map(|timeout| later(started_at, timeout));
            let mut entry = entry(kind, name, EntryStatus::Pending, started_at);
            entry.wake_at = wake_at;
            active.record(entry).await;
            (started_at, wake_at)
        }
    };

    let token = token.as_str();
    let value = match run.store.wait(run.id, &run.lease, token, *number).await {
        Ok(Waited::Value(value)) => Some(value),
        Ok(Waited::Waiting) if wake_at.is_none_or(|wake_at| wake_at > now()) => {
            drop(active);
            return run.suspend(wake_at, false).await;
        }
        Ok(Waited::Waiting) => {
            active
                .leased(run.store.stop_waiting(run.id, &run.lease, token).await)
                .await;
            None
        }
        Ok(Waited::Lost) => return active.halt(Ending::Lost).await,
        Ok(Waited::Taken(owner)) => {
            let error = crate::error::fail(format!(
                "the workflow `{}` waits for the token `{token}`, which the unfinished run `{owner}` owns: \
                     give each run its own token, such as one with the record's ID",
                run.workflow
            ));
            return Err(run.break_with(error));
        }
        Err(error) => return active.halt(Ending::Store(error)).await,
    };

    let mut entry = entry(kind, name, EntryStatus::Completed, started_at);
    entry.output = value.clone();
    entry.wake_at = wake_at;
    entry.finished_at = Some(now());
    active.record(entry).await;
    run.pass(kind, name);

    Ok(value)
}

/// A token that takes many values, built by [`Run::inbox_for`] or [`Run::inbox`].
///
/// Read the values in the order they arrived with [`next`](Self::next).
#[derive(Debug)]
pub struct Inbox<'r, T> {
    run: &'r Run,
    token: Token<T>,
    /// How many times the run has read the inbox.
    reads: u32,
    /// How many of those reads returned a value, rather than timing out.
    received: u32,
}

impl<'r, T> Inbox<'r, T> {
    /// The inbox's token, which [`workflow::resume`](super::resume) resumes with a `T`.
    #[must_use]
    pub const fn token(&self) -> &Token<T> {
        &self.token
    }

    /// Build a [resume URL](super::resume_url) that adds `value` to the inbox on each request.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`workflow::resume_url`](super::resume_url).
    #[track_caller]
    pub fn resume_url(&self, value: impl Into<T>) -> Result<super::ResumeUrl>
    where
        T: Serialize,
    {
        super::resume_url(&self.token, value.into())
    }

    /// Build a [webhook URL](super::webhook_url) that adds each request's JSON body to the inbox.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`workflow::webhook_url`](super::webhook_url).
    #[track_caller]
    pub fn webhook_url(&self) -> Result<super::ResumeUrl> {
        super::webhook_url(&self.token)
    }

    /// Wait for the inbox's next value.
    ///
    /// Await the wait for the value, or add [`timeout`](Wait::timeout) to get `None` when no value
    /// arrives in time. A value that arrives after a read timed out goes to the next read.
    ///
    /// The run records each read as the token and the read's number, as in `expenses.7.votes #2`.
    /// Reading an inbox more than 1,000 times fails the run, so hand a long conversation to a new
    /// run instead.
    #[expect(
        clippy::should_implement_trait,
        reason = "a read is a durable wait to await, which may time out, not an iterator's item"
    )]
    pub fn next(&mut self) -> Wait<'r, T> {
        if self.reads > 0 {
            let previous = (Kind::Inbox, read_name(self.token.as_str(), self.reads));
            let state = self.run.state();
            if state
                .journal
                .get(&previous)
                .is_some_and(|read| read.status == EntryStatus::Completed && read.output.is_some())
            {
                self.received += 1;
            }
        }
        self.reads += 1;
        if self.reads > INBOX_READS {
            let error = crate::error::fail(format!(
                "the workflow `{}` reads the inbox `{}` more than {INBOX_READS} times",
                self.run.workflow, self.token
            ));
            self.run.state().ending.get_or_insert(Ending::Broken(error));
        }

        Wait {
            run: self.run,
            token: self.token.clone(),
            kind: Kind::Inbox,
            name: read_name(self.token.as_str(), self.reads),
            number: self.received + 1,
        }
    }
}

/// The journal name of an inbox's `read`th read.
fn read_name(token: &str, read: u32) -> String {
    format!("{token} #{read}")
}

fn decode_value<T: DeserializeOwned>(run: &Run, token: &str, value: &str) -> Result<T> {
    serde_json::from_str(value).map_err(|error| {
        crate::error::fail(format!(
            "the value resumed for the token `{token}` of the workflow `{}` doesn't decode as `{}`: {error}",
            run.workflow,
            std::any::type_name::<T>()
        ))
    })
}

/// Mark a step's error as final, so the step fails without another try.
///
/// Use it for errors that a retry can't fix, such as a card the bank declined.
///
/// ```no_run
/// # #[derive(Debug, thiserror::Error)] #[error("the card was declined")] struct Declined;
/// # async fn charge() -> Result<String, Declined> { Ok(String::new()) }
/// use laravel::workflow;
///
/// async fn charge_card() -> laravel::Result<String> {
///     charge().await.map_err(workflow::fatal)
/// }
/// ```
pub fn fatal(error: impl Into<Error>) -> Error {
    let error = error.into();
    let status = error.status();

    Error::new(status, Fatal(format!("{error:#}")))
}

/// A step's error that [`fatal`] marked, so the step fails without another try.
#[derive(Debug, Clone, thiserror::Error)]
#[error("{0}")]
struct Fatal(String);

/// Mark a step's error with the time to try the step again, in place of its backoff.
///
/// Use it when an API's rate limit says when to come back. `when` is a span from now, such as
/// `30.seconds()`, or a [`Timestamp`]. The failed try still counts against the step's
/// [`tries`](Step::tries).
///
/// ```no_run
/// # #[derive(Debug, thiserror::Error)] #[error("rate limited")] struct RateLimited { retry_after: u32 }
/// # async fn sync() -> Result<(), RateLimited> { Ok(()) }
/// use laravel::time::ToSpan;
/// use laravel::workflow;
///
/// async fn sync_contacts() -> laravel::Result<()> {
///     sync().await.map_err(|error| {
///         let wait = i64::from(error.retry_after).seconds();
///
///         workflow::retry_after(wait, error)
///     })
/// }
/// ```
pub fn retry_after(when: impl Into<Moment>, error: impl Into<Error>) -> Error {
    let error = error.into();
    let status = error.status();

    Error::new(
        status,
        RetryAfter {
            at: when.into(),
            message: format!("{error:#}"),
        },
    )
}

/// A step's error that [`retry_after`] marked with when to try again.
#[derive(Debug, Clone, thiserror::Error)]
#[error("{message}")]
struct RetryAfter {
    at: Moment,
    message: String,
}

/// The error when a step fails for good, because it ran out of tries or returned [`fatal`].
///
/// `run.step(..).await` returns this error on the advance where the step fails and on every later
/// advance, so code that branches on it takes the same branch in each replay.
///
/// ```no_run
/// # use laravel::workflow::{Run, StepFailed};
/// # async fn book_hotel() -> laravel::Result<()> { Ok(()) }
/// # async fn example(run: &Run) -> laravel::Result<()> {
/// if let Err(error) = run.step("book hotel", book_hotel()).await
///     && let Some(failed) = error.downcast_ref::<StepFailed>()
/// {
///     tracing::warn!(step = failed.step(), error = failed.error(), "the hotel couldn't be booked");
/// }
/// # Ok(()) }
/// ```
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("the step `{step}` failed: {error}")]
pub struct StepFailed {
    step: String,
    error: String,
}

impl StepFailed {
    fn new(step: &str, error: String) -> Self {
        Self {
            step: step.to_owned(),
            error,
        }
    }

    /// The step's name.
    #[must_use]
    pub fn step(&self) -> &str {
        &self.step
    }

    /// The error message from the step's last try.
    #[must_use]
    pub fn error(&self) -> &str {
        &self.error
    }
}
