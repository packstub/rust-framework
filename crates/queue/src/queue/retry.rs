use std::time::Duration;

use futures_util::future::BoxFuture;

use super::batch::is_cancelled;
use super::database::{Failed, FailedJob};
use super::fake::RecordOutcome;
use super::payload::{Payload, unix_now};
use super::{JobId, QueueManager};
use crate::Result;

/// Retry a failed job from application code, as `queue:retry` does.
///
/// Laravel pushes the job back onto its original connection and queue with the same ID, all of its
/// tries, and a fresh `retry_for`, then deletes it from the failed jobs. Returns `false` when no
/// failed job has the ID, such as after someone else retried it. The ID is the one that
/// [`dispatch`](super::dispatch) returned, which the `failed_jobs` table keeps in its `job_id`
/// column.
///
/// Inside a database transaction, this function returns `true` for a job that exists, and Laravel
/// retries the job once the transaction commits. Under a [queue fake](super::fake), the fake
/// records the job instead of pushing it.
///
/// Laravel Cloud keeps the failed jobs of its managed queues itself, so this function returns
/// `false` for them.
///
/// ```no_run
/// use laravel::http::Redirect;
/// use laravel::queue::{self, JobId};
/// use laravel::routing::Params;
///
/// pub async fn retry(Params(id): Params<JobId>) -> laravel::Result<Redirect> {
///     if !queue::retry(id).await? {
///         return Err(laravel::abort(404));
///     }
///
///     Ok(Redirect::back())
/// }
/// ```
///
/// # Errors
///
/// Fails when failed jobs aren't kept, the failed jobs table can't be read or written, the job's
/// connection isn't defined anymore or can't accept the job, another dispatch holds the job's
/// unique lock, or the job's batch was cancelled, because a worker skips the jobs of a cancelled
/// batch. The failed job stays in the table when this function fails. A job on the `sync`
/// connection runs as soon as it's pushed, so this function also returns the job's own error.
///
/// # Panics
///
/// Panics outside a request, a command, or an [`Application::scope`](crate::Application::scope).
pub async fn retry(id: JobId) -> Result<bool> {
    let manager = crate::container::built::<QueueManager>("laravel::queue::retry()");
    let Some(failed) = manager.failed()? else {
        return Err(not_kept());
    };
    let Some(job) = failed.find(id).await? else {
        return Ok(false);
    };
    if let Some(batch) = Payload::decode(&job.payload)?.batch
        && is_cancelled(batch).await?
    {
        return Err(crate::error::fail(format!(
            "batch `{batch}` was cancelled, so its failed jobs can't be retried"
        )));
    }

    super::after_commit(move || async move { retry_job(&manager, &failed, &job).await }).await?;
    Ok(true)
}

// Boxed so the drivers it reaches compile once, in this crate, rather than in every crate that retries...
pub(super) fn retry_job<'a>(
    manager: &'a QueueManager,
    failed: &'a Failed,
    job: &'a FailedJob,
) -> BoxFuture<'a, Result<()>> {
    Box::pin(async move {
        requeue(manager, &job.connection, &job.queue, &job.payload).await?;
        failed.forget(job.id).await.map(drop)
    })
}

/// Push a failed job's payload back to its queue as though it were just dispatched.
pub(super) async fn requeue(manager: &QueueManager, connection: &str, queue: &str, payload: &str) -> Result<()> {
    let mut payload = Payload::decode(payload)?;
    payload.dispatched_at = unix_now();
    payload.deduplication_id = None;

    let pushed = match manager.fakes.record(&payload, connection, queue, Duration::ZERO) {
        RecordOutcome::Recorded => true,
        RecordOutcome::Suppressed => false,
        RecordOutcome::NotFaked => manager.push(connection, queue, &mut payload, Duration::ZERO).await?,
    };
    if !pushed {
        return Err(crate::error::fail(format!(
            "another dispatch of `{}` holds its unique lock",
            payload.job
        )));
    }
    Ok(())
}

/// The failure of an operation that needs a failed job when none are kept.
pub(super) fn not_kept() -> crate::Error {
    crate::error::fail("failed jobs aren't kept; `config.queue.failed` is `FailedJobs::Discard`")
}
