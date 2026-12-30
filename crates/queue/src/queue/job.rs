use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::str::FromStr;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use futures_util::future::BoxFuture;
use jiff::ZonedDateTimeArithmetic;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{Attempt, MiddlewareGroup, Queueable};
use crate::time::ExactDuration;
use crate::{Error, Result};

/// A [`Queueable`] struct with a handler, which the queue keeps and runs later.
///
/// Implement this trait with [`#[job]`](macro@super::job) on the struct's `impl` block. The
/// attribute names the job, reads its options, and resolves the handler's services. The struct's
/// fields are the job's data, which the queue stores until the job runs.
pub trait Job: Queueable {
    /// The name that the queue stores the job under and finds it by.
    ///
    /// The name defaults to the type's path, so moving or renaming the type leaves jobs that are
    /// already queued without a handler. Set `#[job(name = "..")]` to keep the name stable. Names
    /// must be unique, and an application with two jobs of the same name, including jobs from
    /// packages, doesn't start.
    const NAME: &'static str;

    /// The job's queue, retries, and timeout. Defaults to [`JobOptions::new`].
    #[must_use]
    fn options() -> JobOptions {
        JobOptions::new()
    }

    /// The middleware that wraps `handle` on each attempt, with the first middleware outermost.
    ///
    /// The worker calls this method before each attempt, so the middleware can depend on the job's
    /// data. Defaults to no middleware.
    #[must_use]
    fn middleware(&self) -> MiddlewareGroup {
        MiddlewareGroup::new()
    }

    /// The ID that separates unique dispatches of this job. By default, all dispatches of the
    /// same job share one lock. Set `unique` or `unique_for` to enable it.
    #[must_use]
    fn unique_id(&self) -> String {
        String::new()
    }

    /// The ID that tells this job's debounced dispatches apart.
    ///
    /// Of the dispatches with the same ID, only the latest runs. The queue uses the ID only when
    /// the job sets `debounce_for`. Defaults to an empty ID, so every dispatch of the job shares
    /// one ID.
    ///
    /// The queue records each ID's latest dispatch in the default cache store. Dispatching fails
    /// when the cache can't be written, and the job runs when the worker can't read the cache. A
    /// job may therefore run more often than it should, but it's never lost. Before each run,
    /// including retries and runs after a release, and before the job's middleware, the queue
    /// removes a job that a later dispatch replaced, with the outcome
    /// [`JobOutcome::Debounced`](super::events::JobOutcome). A replaced job's chain doesn't run.
    ///
    /// A dispatch's own `delay` replaces `debounce_for`. A dispatch inside a transaction replaces
    /// earlier dispatches when the transaction commits. When the connection refuses a dispatch,
    /// every earlier waiting dispatch runs. A dispatch made `max_wait` after a wait started runs,
    /// and the next dispatch starts a new wait. A job that starts its `handle` also ends the wait. A
    /// debounced job later in a chain claims its ID when the job before it finishes. `queue:retry`
    /// doesn't make a job the latest dispatch. The `sync` connection, `dispatch_sync`, and test
    /// attempts don't debounce.
    #[must_use]
    fn debounce_id(&self) -> String {
        String::new()
    }

    /// Run the job.
    ///
    /// An error fails the attempt. The worker retries the job after its backoff, or fails it for
    /// good once it has no tries left. A [`TooManyAttempts`](crate::rate_limit::TooManyAttempts)
    /// error instead releases the job until the rate limit allows it, or fails the job for good when
    /// that time falls after its `retry_for`.
    fn handle(self, attempt: &Attempt) -> impl Future<Output = Result<()>> + Send;

    /// Clean up after the job has failed for good.
    ///
    /// This method receives a copy of the job restored from its payload, with its models read
    /// again, so changes that `handle` made to its own copy are gone. A job that the worker can't
    /// restore fails without calling this method. The worker reports any error this method returns.
    fn failed(self, error: &Error, attempt: &Attempt) -> impl Future<Output = Result<()>> + Send {
        let _ = (error, attempt);
        async { Ok(()) }
    }
}

/// A job's queue, retries, and timeout, from the options of [`#[job(..)]`](macro@super::job).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct JobOptions {
    /// The queue the job joins when its dispatch doesn't name another.
    pub queue: Option<&'static str>,
    /// How many times the job may run, counting releases, or `None` for the worker's default.
    /// The worker ignores this limit when `retry_for` is set.
    pub tries: Option<u32>,
    /// How many of the job's runs may fail before it fails for good, or `None` for no limit
    /// other than `tries`.
    ///
    /// A run that stops its worker counts as a failed run. The worker counts errors in the default
    /// cache store for a day. When the worker can't reach the cache, it doesn't count the error.
    pub max_errors: Option<u32>,
    /// How long to wait before each retry, in order. The last delay repeats once the list runs out.
    pub backoff: Vec<ExactDuration>,
    /// How long one attempt may run, or `None` for the worker's default.
    pub timeout: Option<ExactDuration>,
    /// How long after dispatch the job may still be retried, or `None` for no limit.
    pub retry_for: Option<ExactDuration>,
    /// How long duplicate dispatches are suppressed, or `None` for ordinary jobs.
    pub unique_for: Option<ExactDuration>,
    /// How long each dispatch waits before it may run, or `None` to not debounce the job.
    ///
    /// Of the waiting dispatches with the same [debounce ID](Job::debounce_id), only the latest
    /// runs.
    pub debounce_for: Option<ExactDuration>,
    /// How long the first of a debounced job's waiting dispatches may wait before a dispatch runs
    /// without waiting, or `None` for no limit. The queue ignores this limit without
    /// `debounce_for`.
    pub max_wait: Option<ExactDuration>,
    /// Whether to fail the job for good, rather than delete it, when the row of one of its models
    /// is gone.
    pub fail_when_missing_models: bool,
}

impl JobOptions {
    /// Create options with nothing set, so the worker's defaults apply.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Join this queue when the dispatch doesn't name another.
    #[must_use]
    pub const fn queue(mut self, queue: &'static str) -> Self {
        self.queue = Some(queue);
        self
    }

    /// Run the job at most this many times, counting releases. The value must be at least one.
    #[must_use]
    pub fn tries(mut self, tries: u32) -> Self {
        self.tries = Some(tries.max(1));
        self
    }

    /// Fail the job for good once this many runs have failed. The value must be at least one.
    #[must_use]
    pub fn max_errors(mut self, errors: u32) -> Self {
        self.max_errors = Some(errors.max(1));
        self
    }

    /// Wait this long before each retry, in order.
    #[must_use]
    pub fn backoff(mut self, delays: impl IntoIterator<Item = impl Into<ZonedDateTimeArithmetic>>) -> Self {
        self.backoff = delays
            .into_iter()
            .map(|delay| crate::clock::exact_duration(delay).into())
            .collect();
        self
    }

    /// Stop an attempt that runs longer than this.
    #[must_use]
    pub fn timeout(mut self, timeout: impl Into<ZonedDateTimeArithmetic>) -> Self {
        self.timeout = Some(crate::clock::exact_duration(timeout).into());
        self
    }

    /// Keep retrying the job for at most this long after dispatch, however many runs that takes.
    #[must_use]
    pub fn retry_for(mut self, lifetime: impl Into<ZonedDateTimeArithmetic>) -> Self {
        self.retry_for = Some(crate::clock::exact_duration(lifetime).into());
        self
    }

    /// Ignore duplicate dispatches until the job finishes or fails for good. A lost job can
    /// leave the lock held, so prefer [`unique_for`](Self::unique_for) to bound the wait.
    #[must_use]
    pub fn unique(mut self) -> Self {
        self.unique_for = Some(Duration::MAX.into());
        self
    }

    /// Ignore duplicate dispatches until the job finishes, fails for good, or this time passes.
    #[must_use]
    pub fn unique_for(mut self, lifetime: impl Into<ZonedDateTimeArithmetic>) -> Self {
        self.unique_for = Some(crate::clock::exact_duration(lifetime).into());
        self
    }

    /// Hold each dispatch this long, and run only the latest dispatch with the same debounce ID.
    #[must_use]
    pub fn debounce_for(mut self, delay: impl Into<ZonedDateTimeArithmetic>) -> Self {
        self.debounce_for = Some(crate::clock::exact_duration(delay).into());
        self
    }

    /// Run a dispatch immediately once the first waiting dispatch has waited this long.
    #[must_use]
    pub fn max_wait(mut self, wait: impl Into<ZonedDateTimeArithmetic>) -> Self {
        self.max_wait = Some(crate::clock::exact_duration(wait).into());
        self
    }

    /// Fail the job for good with a [`MissingModels`](super::MissingModels) error, rather than
    /// delete it, when the row of one of its models is gone.
    ///
    /// Without this option, the worker deletes the job without running it, the jobs after it in a
    /// chain don't run, and a batch counts them as skipped.
    #[must_use]
    pub const fn fail_when_missing_models(mut self) -> Self {
        self.fail_when_missing_models = true;
        self
    }
}

/// A dispatched job's unique ID, which is a time-ordered UUID.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct JobId(uuid::Uuid);

impl JobId {
    pub(crate) fn generate() -> Self {
        Self(crate::str::uuid7())
    }

    pub(crate) const fn into_uuid(self) -> uuid::Uuid {
        self.0
    }
}

impl fmt::Display for JobId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.hyphenated().fmt(f)
    }
}

impl FromStr for JobId {
    type Err = ParseIdError;

    fn from_str(id: &str) -> Result<Self, Self::Err> {
        id.parse().map(Self).map_err(ParseIdError)
    }
}

/// The error from parsing text that isn't a UUID as a [`JobId`] or [`BatchId`](super::BatchId).
///
/// ```
/// use laravel::queue::{BatchId, JobId, ParseIdError};
///
/// let error: ParseIdError = "not-an-id".parse::<JobId>().unwrap_err();
/// assert_eq!(error.to_string(), "the ID isn't a UUID");
/// assert!("not-an-id".parse::<BatchId>().is_err());
/// ```
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("the ID isn't a UUID")]
pub struct ParseIdError(
    #[source]
    #[doc(hidden)]
    pub uuid::Error,
);

/// The error for a job that ran longer than its `timeout` and was stopped.
///
/// The attempt counts as a failure, so the worker retries the job while it has tries left. Its
/// message names the job, so a report of the failure says which job ran too long.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub struct JobTimedOut {
    job: String,
    after: Duration,
}

impl JobTimedOut {
    pub(crate) fn new(job: impl Into<String>, after: Duration) -> Self {
        Self { job: job.into(), after }
    }

    /// The name of the job that ran too long, as the worker lists it.
    #[must_use]
    pub fn job(&self) -> &str {
        &self.job
    }

    /// How long the attempt was allowed to run.
    #[must_use]
    pub fn after(&self) -> ExactDuration {
        self.after.into()
    }
}

impl fmt::Display for JobTimedOut {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "`{}` ran longer than its timeout of {}", self.job, self.after())
    }
}

/// A return type that a job's `handle` and `failed` methods and a callback's methods support.
///
/// The supported types are `()` and `laravel::Result<()>`.
#[diagnostic::on_unimplemented(
    message = "`{Self}` isn't a job or callback method's return type",
    label = "return `()` or `laravel::Result<()>`",
    note = "`?` converts other errors into a `laravel::Error`, and the method ends with `Ok(())`"
)]
pub trait JobResult: sealed::Result {
    /// Convert the method's return value into a `Result`.
    #[doc(hidden)]
    fn __into_result(self) -> Result<()>;
}

impl JobResult for () {
    fn __into_result(self) -> Result<()> {
        Ok(())
    }
}

impl JobResult for Result<()> {
    fn __into_result(self) -> Result<()> {
        self
    }
}

mod sealed {
    pub trait Result {}
    impl Result for () {}
    impl Result for crate::Result<()> {}
}

/// Restore a job from its data, then return the future that runs it.
type Run = fn(Value, Arc<Attempt>) -> BoxFuture<'static, Result<BoxFuture<'static, Result<()>>>>;
type Failed = for<'a> fn(Value, &'a Error, &'a Attempt) -> BoxFuture<'a, Result<BoxFuture<'a, Result<()>>>>;

/// A job type the queue can run from a payload, registered by [`#[job]`](macro@super::job).
#[doc(hidden)]
#[derive(Debug)]
pub struct __Registration {
    name: &'static str,
    type_name: fn() -> &'static str,
    options: fn() -> JobOptions,
    run: Run,
    failed: Failed,
}

impl __Registration {
    #[must_use]
    pub const fn new<J: Job>() -> Self {
        Self {
            name: J::NAME,
            type_name: std::any::type_name::<J>,
            options: J::options,
            run: run::<J>,
            failed: failed::<J>,
        }
    }

    pub(crate) fn find(name: &str) -> Result<&'static Self> {
        registry().get(name).copied().ok_or_else(|| {
            crate::error::fail(format!(
                "no job named `{name}` is registered: was it renamed, or removed, after it was dispatched?"
            ))
        })
    }

    pub(crate) const fn name(&self) -> &'static str {
        self.name
    }

    pub(crate) fn options(&self) -> JobOptions {
        (self.options)()
    }

    /// Restore the job from `data`, then return the future that runs it.
    pub(crate) fn run(
        &self,
        data: Value,
        attempt: Arc<Attempt>,
    ) -> BoxFuture<'static, Result<BoxFuture<'static, Result<()>>>> {
        (self.run)(data, attempt)
    }

    /// Restore the job from `data`, then return the future that runs its `failed` hook.
    pub(crate) fn failed<'a>(
        &self,
        data: Value,
        error: &'a Error,
        attempt: &'a Attempt,
    ) -> BoxFuture<'a, Result<BoxFuture<'a, Result<()>>>> {
        (self.failed)(data, error, attempt)
    }
}

inventory::collect!(__Registration);

fn run<J: Job>(data: Value, attempt: Arc<Attempt>) -> BoxFuture<'static, Result<BoxFuture<'static, Result<()>>>> {
    Box::pin(async move {
        let job = restore::<J>(data).await?;

        Ok(Box::pin(async move {
            let middleware = job.middleware();
            let handle = {
                let attempt = Arc::clone(&attempt);
                Box::pin(async move {
                    if let Some(id) = attempt.debounce_id() {
                        super::debounce::running(J::NAME, id).await;
                    }
                    job.handle(&attempt).await
                })
            };

            middleware.run(attempt, handle).await
        }) as BoxFuture<'static, Result<()>>)
    })
}

fn failed<'a, J: Job>(
    data: Value,
    error: &'a Error,
    attempt: &'a Attempt,
) -> BoxFuture<'a, Result<BoxFuture<'a, Result<()>>>> {
    Box::pin(async move {
        let job = restore::<J>(data).await?;

        Ok(Box::pin(job.failed(error, attempt)) as BoxFuture<'a, Result<()>>)
    })
}

async fn restore<J: Job>(data: Value) -> Result<J> {
    J::__restore(data)
        .await
        .map_err(|error| super::queueable::restore_error("job", J::NAME, error))
}

fn registry() -> &'static HashMap<&'static str, &'static __Registration> {
    static REGISTRY: LazyLock<HashMap<&'static str, &'static __Registration>> = LazyLock::new(|| {
        inventory::iter::<__Registration>
            .into_iter()
            .map(|registration| (registration.name, registration))
            .collect()
    });

    &REGISTRY
}

pub(crate) fn check_names() -> Result<(), String> {
    duplicate_names(
        "jobs",
        "#[job(name = \"..\")]",
        inventory::iter::<__Registration>
            .into_iter()
            .map(|registration| (registration.name, (registration.type_name)())),
    )
}

/// Check that no two registered items share a name.
///
/// # Errors
///
/// Returns an error listing every duplicate name and the types that share it.
pub fn duplicate_names<'a>(
    kind: &str,
    rename: &str,
    types: impl Iterator<Item = (&'a str, &'a str)>,
) -> Result<(), String> {
    let mut named: HashMap<&str, Vec<&str>> = HashMap::new();
    for (name, ty) in types {
        named.entry(name).or_default().push(ty);
    }

    let mut duplicates: Vec<_> = named.into_iter().filter(|(_, types)| types.len() > 1).collect();
    duplicates.sort_unstable();
    match duplicates.first() {
        None => Ok(()),
        Some((name, types)) => Err(format!(
            "the {kind} {} are all named `{name}`: give each its own `{rename}`",
            types
                .iter()
                .map(|ty| format!("`{ty}`"))
                .collect::<Vec<_>>()
                .join(" and "),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_shared_by_several_jobs_are_rejected() {
        let rename = "#[job(name = \"..\")]";
        assert_eq!(
            duplicate_names("jobs", rename, [("a", "app::A"), ("b", "app::B")].into_iter()),
            Ok(())
        );

        let error = duplicate_names(
            "jobs",
            rename,
            [("send", "app::Send"), ("ship", "app::Ship"), ("send", "billing::Send")].into_iter(),
        )
        .unwrap_err();
        assert_eq!(
            error,
            "the jobs `app::Send` and `billing::Send` are all named `send`: give each its own `#[job(name = \"..\")]`"
        );
    }
}
