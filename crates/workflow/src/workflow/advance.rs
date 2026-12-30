//! Advancing a run: claim its lease, replay `handle` until it returns or suspends, then save how
//! the advance ended and queue the next one.

use std::collections::HashMap;
use std::future::{Future, poll_fn};
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Poll, Wake, Waker};
use std::time::Duration;

use futures_util::future::BoxFuture;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tracing::Instrument;

use super::ErasedStore;
use super::events::{RunCancelled, RunCompleted, RunFailed};
use super::registration::__Registration;
use super::run::{Ending, Run};
use super::store::{Claim, Lease, Outcome, RunRecord};
use super::{Manager, RunId, Status};
use crate::context::{Context, Internals, Values};
use crate::errors::panic;
use crate::event::emit;
use crate::queue::{Attempt, Job, JobOptions, QueueManager, QueueManagerInternals as _};
use crate::{Error, Result};

/// How long an advance holds its run before another may take it, unless the advance renews it.
const LEASE: Duration = Duration::from_secs(60);

/// How long a wake-up waits before trying again when another advance holds the run.
const HELD_RETRY: Duration = Duration::from_secs(10);

/// How one advance of a run ended.
#[derive(Debug)]
pub enum Advanced {
    /// Another advance holds the run.
    Held,
    /// The run had already ended, or doesn't exist.
    Ended,
    /// The run suspended.
    Waiting {
        /// When it next has something to do, or `None` until a resume.
        wake_at: Option<Timestamp>,
        /// Whether the advance must queue the wake-up, because no earlier one is queued for it.
        schedule: bool,
        workflow: String,
        connection: String,
        queue: String,
    },
    /// The workflow returned.
    Completed,
    /// The run failed for good, with this error.
    Failed(Error),
    /// The advance lost its lease while advancing, because the run was cancelled or another
    /// worker claimed it.
    Lost,
}

/// Advance a run once.
///
/// `replacements` are step outputs, as JSON, that a test gives in place of running the steps.
///
/// # Errors
///
/// Returns an error if loading, claiming, executing, or persisting the workflow run fails.
pub async fn advance(id: RunId, replacements: HashMap<String, String>) -> Result<Advanced> {
    advance_run(id, None, replacements).await
}

async fn advance_run(
    id: RunId,
    scheduled_for: Option<Timestamp>,
    replacements: HashMap<String, String>,
) -> Result<Advanced> {
    let context = Context::expect("a workflow advance");
    let store = Manager::of(context.services()).store()?;
    let (record, entries, lease) = match store.claim(id, LEASE).await? {
        Claim::Claimed { run, entries, lease } => (*run, entries, lease),
        Claim::Held => return Ok(Advanced::Held),
        Claim::Ended => return Ok(Advanced::Ended),
    };

    // Every advance runs with the context values the run was started with...
    let advancing = context.fresh();
    let values: Values = serde_json::from_str(&record.context).unwrap_or_default();
    advancing.restore_values(Arc::new(values));

    let span = tracing::info_span!(
        target: crate::foundation::telemetry::WORKFLOW_TARGET,
        "workflow",
        workflow.run = %id,
        workflow.name = %record.workflow,
        otel.name = %format_args!("workflow {}", record.workflow),
        sentry.name = %format_args!("workflow {}", record.workflow),
        sentry.op = "workflow",
        otel.status_code = tracing::field::Empty,
    );
    let advanced = advancing
        .run_work(advance_claimed(
            store,
            record,
            entries,
            lease,
            scheduled_for,
            replacements,
        ))
        .instrument(span.clone())
        .await;
    if let Err(error) | Ok(Advanced::Failed(error)) = &advanced {
        crate::foundation::telemetry::fail(&span, error);
    }

    advanced
}

async fn advance_claimed(
    store: Arc<dyn ErasedStore>,
    record: RunRecord,
    entries: Vec<super::store::Entry>,
    lease: Lease,
    scheduled_for: Option<Timestamp>,
    replacements: HashMap<String, String>,
) -> Result<Advanced> {
    let id = record.id;
    let registration = match __Registration::find(&record.workflow) {
        Ok(registration) => registration,
        Err(error) => return fail(&*store, &record, &lease, None, error).await,
    };
    let input: Value = match serde_json::from_str(&record.input) {
        Ok(input) => input,
        Err(error) => {
            let error = crate::error::fail(format!("the run's input isn't JSON: {error}"));
            return fail(&*store, &record, &lease, Some(registration), error).await;
        }
    };

    let run = Arc::new(Run::new(
        id,
        lease.clone(),
        registration.name(),
        record.created_at,
        Arc::clone(&store),
        entries,
        record.attributes.clone(),
        replacements,
    ));
    let handle = match registration.advance(input, Arc::clone(&run)).await {
        Ok(handle) => handle,
        Err(error) => return fail(&*store, &record, &lease, Some(registration), error).await,
    };

    let Some(driven) = renewing(&*store, &run, &lease, drive(&run, handle)).await else {
        return Ok(Advanced::Lost);
    };
    let mut driven = match run.state().ending.take() {
        Some(ending) => Driven::Ended(ending),
        None => driven,
    };
    let now = now();
    let attributes = run.attributes();
    if attributes != record.attributes && !matches!(driven, Driven::Ended(Ending::Store(_) | Ending::Lost)) {
        match store.set_attributes(id, &lease, attributes).await {
            Ok(true) => {}
            Ok(false) => driven = Driven::Ended(Ending::Lost),
            Err(error) => driven = Driven::Ended(Ending::Store(error)),
        }
    }
    match driven {
        Driven::Ended(Ending::Store(error)) => {
            // Give up the lease, so the queue's retry of this advance can take the run...
            let _ = store
                .release(id, &lease, Outcome::Waiting { wake_at: Some(now) }, now)
                .await;

            Err(error)
        }
        Driven::Ended(Ending::Lost) => Ok(Advanced::Lost),
        Driven::Ended(Ending::Broken(error)) | Driven::Returned(Err(error)) => {
            fail(&*store, &record, &lease, Some(registration), error).await
        }
        Driven::Returned(Ok(output)) => {
            if !store.release(id, &lease, Outcome::Completed { output }, now).await? {
                return Ok(Advanced::Lost);
            }
            emit(RunCompleted {
                run_id: id,
                workflow: record.workflow,
            })
            .await;

            Ok(Advanced::Completed)
        }
        Driven::Suspended(wake_at) => {
            if !store.release(id, &lease, Outcome::Waiting { wake_at }, now).await? {
                return Ok(Advanced::Lost);
            }
            // Skip queueing when an earlier wake-up is still pending, unless this job is that wake-up arriving early...
            let queued = record.wake_at == wake_at
                && wake_at.is_some_and(|wake_at| wake_at > now && scheduled_for.is_none_or(|at| at < wake_at));

            Ok(Advanced::Waiting {
                wake_at,
                schedule: wake_at.is_some() && !queued,
                workflow: record.workflow,
                connection: record.connection,
                queue: record.queue,
            })
        }
        Driven::Outside => {
            let after = run.passed().map_or_else(
                || "before its first operation".to_owned(),
                |passed| format!("after the {passed}"),
            );
            let error = crate::error::fail(format!(
                "the workflow `{}` awaited something outside a step {after}: do I/O inside `run.step(..)`",
                record.workflow
            ));

            fail(&*store, &record, &lease, Some(registration), error).await
        }
    }
}

/// Fail the run for good, then run the workflow's `failed` hook and dispatch [`RunFailed`].
async fn fail(
    store: &dyn ErasedStore,
    record: &RunRecord,
    lease: &Lease,
    registration: Option<&__Registration>,
    error: Error,
) -> Result<Advanced> {
    let message = format!("{error:#}");
    if !store
        .release(record.id, lease, Outcome::Failed { error: message }, now())
        .await?
    {
        return Ok(Advanced::Lost);
    }

    let context = Context::expect("a workflow advance");
    context.report(error.clone());
    if let Some(registration) = registration {
        let input = serde_json::from_str(&record.input).unwrap_or(Value::Null);
        if let Err(error) = panic::catch(registration.failed(input, &error)).await {
            context.report(error);
        }
    }
    emit(RunFailed {
        run_id: record.id,
        workflow: record.workflow.clone(),
        error: error.clone(),
    })
    .await;

    Ok(Advanced::Failed(error))
}

pub(super) async fn retry(store: &dyn ErasedStore, run: &RunRecord) -> Result<bool> {
    if !store.retry(run.id, now()).await? {
        return Ok(false);
    }
    schedule(run.id, &run.workflow, &run.connection, &run.queue, None).await?;

    Ok(true)
}

/// Cancel a run and dispatch [`RunCancelled`], returning whether the run was cancelled.
pub(super) async fn cancel(context: &Context, id: RunId, reason: Option<String>) -> Result<bool> {
    let store = Manager::of(context.services()).store()?;
    if !store.cancel(id, reason.clone(), now()).await? {
        return Ok(false);
    }
    let workflow = store.find(id).await?.map(|run| run.workflow).unwrap_or_default();
    emit(RunCancelled {
        run_id: id,
        workflow,
        reason,
    })
    .await;

    Ok(true)
}

/// Run `future`, renewing the run's lease until it finishes or the lease is lost.
///
/// When the run was cancelled, the operations that are running finish, and none starts after them.
/// When another worker claimed the run, it runs them again, so `future` stops at once.
async fn renewing<F: Future>(store: &dyn ErasedStore, run: &Run, lease: &Lease, future: F) -> Option<F::Output> {
    let mut future = pin!(future);
    let period = LEASE / 3;
    let mut renewals = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
    loop {
        tokio::select! {
            output = &mut future => return Some(output),
            _ = renewals.tick() => {
                match store.renew(run.id(), lease, LEASE).await {
                    Ok(true) => {}
                    Ok(false) => {
                        let cancelled = match store.find(run.id()).await {
                            Ok(Some(record)) => record.status == Status::Cancelled,
                            Ok(None) => false,
                            Err(error) => {
                                Context::expect("a workflow advance").report(error);
                                false
                            }
                        };
                        if !cancelled {
                            return None;
                        }
                        run.state().ending.get_or_insert(Ending::Lost);
                        return Some(future.await);
                    }
                    Err(error) => Context::expect("a workflow advance").report(error),
                }
            }
        }
    }
}

/// How polling `handle` ended.
enum Driven {
    /// `handle` returned.
    Returned(Result<String>),
    /// Every operation `handle` waits on suspended the run.
    Suspended(Option<Timestamp>),
    /// The advance ended because a rule failed, the lease was lost, or a store write failed.
    Ended(Ending),
    /// `handle` waits on something that is neither an operation nor ready.
    Outside,
}

/// Poll `handle` until it returns, or until it is pending with no operation doing work. It has
/// then ended, suspended, or awaited something outside a step.
fn drive<'a>(run: &'a Run, mut handle: BoxFuture<'static, Result<String>>) -> impl Future<Output = Driven> + Send + 'a {
    poll_fn(move |cx| {
        loop {
            let flag = Arc::new(Flag {
                woken: AtomicBool::new(false),
                waker: cx.waker().clone(),
            });
            let waker = Waker::from(Arc::clone(&flag));
            if let Poll::Ready(output) = handle.as_mut().poll(&mut std::task::Context::from_waker(&waker)) {
                return Poll::Ready(Driven::Returned(output));
            }

            let mut state = run.state();
            if state.is_busy() {
                return Poll::Pending;
            }
            // A future that woke itself while it was polled, such as a yield, is polled again...
            if flag.woken.load(Ordering::Acquire) {
                continue;
            }

            return Poll::Ready(if let Some(ending) = state.ending.take() {
                Driven::Ended(ending)
            } else if let Some(wake_at) = state.suspension() {
                Driven::Suspended(wake_at)
            } else {
                Driven::Outside
            });
        }
    })
}

/// A waker that notes whether it was woken, then wakes the executor's own.
struct Flag {
    woken: AtomicBool,
    waker: Waker,
}

impl Wake for Flag {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.woken.store(true, Ordering::Release);
        self.waker.wake_by_ref();
    }
}

/// Queue an advance of the run, at `at` or straight away. On a connection that runs jobs as
/// they're sent, a later advance waits for the test or `workflow:recover`, since the connection
/// can't delay it.
pub(super) async fn schedule(
    id: RunId,
    workflow: &str,
    connection: &str,
    queue: &str,
    at: Option<Timestamp>,
) -> Result<()> {
    enqueue(id, workflow, connection, queue, at, at).await
}

async fn enqueue(
    id: RunId,
    workflow: &str,
    connection: &str,
    queue: &str,
    at: Option<Timestamp>,
    wake_at: Option<Timestamp>,
) -> Result<()> {
    let context = Context::expect("a workflow wake-up");
    let due = at.filter(|at| *at > now());
    if due.is_some() && QueueManager::of(context.services()).runs_inline(connection)? {
        return Ok(());
    }

    let mut dispatch = crate::queue::dispatch(Advance { run_id: id, wake_at })
        .on_connection(connection)
        .on_queue(queue)
        .display_name(format!("workflow {}", crate::console::theme::type_label(workflow)));
    if let Some(at) = due {
        dispatch = dispatch.delay(at);
    }
    dispatch.await?;

    Ok(())
}

/// The time on the application's clock, which runs keep their times by.
pub(super) fn now() -> Timestamp {
    Timestamp::try_from(crate::clock::system_now()).unwrap_or(Timestamp::UNIX_EPOCH)
}

/// Encode the context values a run starts with, as its store keeps them.
pub(super) fn encode_context(context: &Context) -> Result<String> {
    Ok(serde_json::to_string(&*context.values())?)
}

/// The queued job that advances a run once.
#[derive(Serialize, Deserialize)]
pub(super) struct Advance {
    pub(super) run_id: RunId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) wake_at: Option<Timestamp>,
}

crate::queue::__queueable::serde_queueable!(Advance);

impl Job for Advance {
    const NAME: &'static str = "laravel.workflow.advance.v1";

    fn options() -> JobOptions {
        // A step may run as long as its own timeout allows, and the lease keeps other advances out...
        JobOptions::new().tries(10).timeout(Duration::from_hours(1)).backoff([
            Duration::from_secs(1),
            Duration::from_secs(10),
            Duration::from_secs(60),
        ])
    }

    async fn handle(self, attempt: &Attempt) -> Result<()> {
        match advance_run(self.run_id, self.wake_at, HashMap::new()).await? {
            Advanced::Waiting {
                wake_at,
                schedule: true,
                workflow,
                connection,
                queue,
            } => schedule(self.run_id, &workflow, &connection, &queue, wake_at).await,
            Advanced::Held => {
                let store = Manager::of(Context::expect("a workflow advance").services()).store()?;
                let Some(run) = store.find(self.run_id).await? else {
                    return Ok(());
                };
                let at = Timestamp::try_from(crate::clock::system_now() + HELD_RETRY).ok();

                enqueue(
                    self.run_id,
                    &run.workflow,
                    &run.connection,
                    &run.queue,
                    at,
                    self.wake_at,
                )
                .await
            }
            // The run reported its failure, and `workflow:retry` retries it, so the queue mustn't...
            Advanced::Failed(error) => {
                attempt.fail_settled(error);
                Ok(())
            }
            _ => Ok(()),
        }
    }
}

inventory::submit! { crate::queue::__Registration::new::<Advance>() }
