use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tracing::Instrument;

#[cfg(feature = "database")]
use super::database::{self, FailedJob};
use super::events::{JobFailed, JobInfo, JobOutcome, JobProcessed};
use super::job::__Registration;
use super::payload::{Outcome, Payload, Place, Ran, unix_now};
use super::{ErasedDriver, ErasedJob, Failed, HEARTBEAT, JobId, JobOptions, JobTimedOut, QueueManager, Reservation};
use crate::context::{Context, Internals, Values};
use crate::event::emit;
use crate::foundation::telemetry::untraced;
use crate::rate_limit::TooManyAttempts;
use crate::{Error, Result};

const DEFAULT_TRIES: u32 = 1;

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);

const ERRORS_TTL: Duration = Duration::from_secs(24 * 60 * 60);

#[derive(Debug)]
pub(crate) struct Processed {
    pub(crate) name: String,
    pub(crate) outcome: JobOutcome,
    pub(crate) duration: Duration,
    /// Why a failed or retrying attempt failed.
    pub(crate) error: Option<String>,
}

pub(crate) type Reserved = Arc<dyn ErasedJob>;

pub(crate) struct Worker {
    connection: String,
    driver: Arc<dyn ErasedDriver>,
    #[cfg(feature = "database")]
    failed: Option<database::Failed>,
}

impl Worker {
    pub(crate) async fn new(manager: &QueueManager, connection: &str) -> Result<Self> {
        let driver = manager.driver(connection).await?;
        #[cfg_attr(
            not(feature = "database"),
            expect(unused_variables, reason = "failed jobs need a database")
        )]
        let failed = manager.failed()?;

        Ok(Self {
            connection: connection.to_owned(),
            driver,
            #[cfg(feature = "database")]
            failed,
        })
    }

    pub(crate) async fn reserve(
        &self,
        queues: &[String],
        stop: &mut watch::Receiver<bool>,
    ) -> Result<Option<Reserved>> {
        self.driver.reserve(queues, stop).await
    }

    pub(crate) async fn process(&self, job: Reserved) -> Result<Processed> {
        let started = Instant::now();
        let payload = match Payload::decode(job.payload()) {
            Ok(payload) => payload,
            Err(error) => return self.unreadable(&job, error, started).await,
        };
        let mut options = __Registration::find(&payload.job)
            .map(|registered| registered.options())
            .unwrap_or_default();
        if let Some(retries) = &payload.retries {
            options.tries = Some(retries.tries);
            options.backoff.clone_from(&retries.backoff);
        }
        let mut run = Run {
            worker: self,
            job: &job,
            place: Place {
                connection: &self.connection,
                queue: job.queue(),
                number: job.attempts(),
            },
            timeout: options.timeout.map_or(DEFAULT_TIMEOUT, Duration::from),
            errors: options.max_errors.map(|max| Errors::new(payload.id, max)),
            options,
            payload,
        };
        let span = run.payload.span(run.place);
        #[cfg(feature = "opentelemetry")]
        crate::foundation::telemetry::continue_from(&span, &run.payload.trace);

        async {
            let (outcome, context) = run.attempt().await;
            let settled = run.settle(outcome, context.as_ref()).await;
            if let Err(error) | Ok((JobOutcome::Failed | JobOutcome::Retrying, Some(error))) = &settled {
                crate::foundation::telemetry::fail(&tracing::Span::current(), error);
            }
            let (outcome, error) = settled?;
            let duration = started.elapsed();
            let payload = &run.payload;

            payload
                .in_context_with(context.as_ref(), async {
                    tracing::debug!(target: "laravel::queue", %outcome, duration_ms = duration.as_millis(), "Job processed");
                    emit(JobProcessed {
                        job: info(payload, run.place),
                        outcome,
                        duration: duration.into(),
                        error: error.clone(),
                    })
                    .await;
                })
                .await;

            Ok(Processed {
                name: payload.name().to_owned(),
                outcome,
                duration,
                error: error.map(|error| error.to_string()),
            })
        }
        .instrument(span)
        .await
    }

    async fn unreadable(&self, job: &Reserved, error: Error, started: Instant) -> Result<Processed> {
        let stored: Option<Value> = serde_json::from_str(job.payload()).ok();
        let field = |name: &str| {
            stored
                .as_ref()
                .and_then(|stored| stored.get(name)?.as_str().map(str::to_owned))
        };
        let name = field("display_name")
            .or_else(|| field("job"))
            .unwrap_or_else(|| "an unreadable job".to_owned());

        let message = error.to_string();
        match job.fail(&error).await? {
            Failed::Lost => {
                self.finish(Reservation::Lost);
            }
            failed => {
                if failed == Failed::Removed {
                    let id = field("id")
                        .and_then(|id| id.parse().ok())
                        .unwrap_or_else(JobId::generate);
                    self.record(job, id, &error).await;
                }
                Context::expect("a queue worker").report_rendered(&error);
            }
        }

        Ok(Processed {
            name,
            outcome: JobOutcome::Failed,
            duration: started.elapsed(),
            error: Some(message),
        })
    }

    #[cfg(feature = "database")]
    async fn record(&self, job: &Reserved, id: JobId, error: &Error) {
        let Some(failed) = &self.failed else {
            return;
        };
        let record = FailedJob {
            id,
            connection: self.connection.clone(),
            queue: job.queue().to_owned(),
            payload: job.payload().to_owned(),
            error: error.to_string(),
            failed_at: crate::clock::system_timestamp(),
        };

        if let Err(error) = failed.record(&record).await {
            Context::expect("a queue worker").report(error);
        }
    }

    #[cfg(not(feature = "database"))]
    #[expect(clippy::unused_async, reason = "the same signature as with a database")]
    async fn record(&self, _job: &Reserved, _id: JobId, _error: &Error) {}

    fn finish(&self, reservation: Reservation) -> bool {
        if reservation == Reservation::Lost {
            tracing::warn!(
                target: "laravel::queue",
                connection = %self.connection,
                "A job's reservation lapsed before it finished, and another worker took it over"
            );
        }

        reservation == Reservation::Held
    }
}

/// One reserved job on its way through the worker: its attempt, then how the worker settles it.
struct Run<'a> {
    worker: &'a Worker,
    job: &'a Reserved,
    payload: Payload,
    place: Place<'a>,
    options: JobOptions,
    timeout: Duration,
    errors: Option<Errors>,
}

impl Run<'_> {
    async fn attempt(&mut self) -> (Outcome, Option<Arc<Values>>) {
        if let Some(error) = exhausted(self.job, &self.payload, &self.options, self.errors.as_ref())
            .instrument(untraced())
            .await
        {
            return (Outcome::Failed { error, retry: false }, None);
        }
        let renewals = heartbeat(Arc::clone(self.job)).instrument(untraced());
        let heartbeat = AbortOnDrop(crate::task::spawn(renewals));

        let ran = match tokio::time::timeout(self.timeout, self.payload.attempt(self.place)).await {
            Ok(Ran {
                outcome,
                chain,
                batch,
                context,
            }) => {
                // The job stays queued until its batch and chain have it, so neither is lost...
                let outcome = match self.payload.finish(&outcome, chain, batch, context.as_ref()).await {
                    Ok(()) => outcome,
                    Err(error) if matches!(outcome, Outcome::Failed { .. }) => {
                        self.payload.report(error, context.as_ref()).await;
                        outcome
                    }
                    Err(error) => Outcome::Failed { error, retry: true },
                };
                (outcome, context)
            }
            Err(_) => (
                Outcome::Failed {
                    error: JobTimedOut::new(self.payload.name(), self.timeout).into(),
                    retry: true,
                },
                None,
            ),
        };
        drop(heartbeat);
        if let Some(errors) = &self.errors {
            errors.finished().instrument(untraced()).await;
        }

        ran
    }

    async fn settle(&self, outcome: Outcome, context: Option<&Arc<Values>>) -> Result<(JobOutcome, Option<Error>)> {
        let (settled, error) = match outcome {
            Outcome::Succeeded => (self.delete(JobOutcome::Succeeded).await?, None),
            Outcome::Deleted | Outcome::Skipped => (self.delete(JobOutcome::Deleted).await?, None),
            Outcome::MissingModels => (self.delete(JobOutcome::MissingModels).await?, None),
            Outcome::Debounced => (self.delete(JobOutcome::Debounced).await?, None),
            Outcome::Settled(error) => (self.delete(JobOutcome::Failed).await?, Some(error)),
            Outcome::Released(delay) => (self.release(delay, JobOutcome::Released).await?, None),
            Outcome::Failed { error, retry: false } => (self.fail(&error, context).await?, Some(error)),
            Outcome::Failed { error, retry: true } => {
                let (outcome, error) = self.retry_or_fail(error, context).await?;
                (outcome, Some(error))
            }
        };
        // A job that runs again keeps counting its errors...
        if !matches!(settled, JobOutcome::Released | JobOutcome::Retrying)
            && let Some(errors) = &self.errors
        {
            errors.forget().instrument(untraced()).await;
        }

        Ok((settled, error))
    }

    /// Retry a failed attempt after its backoff, or fail the job for good. A rate-limited attempt
    /// waits out its limit instead.
    async fn retry_or_fail(&self, error: Error, context: Option<&Arc<Values>>) -> Result<(JobOutcome, Error)> {
        if let Some(limit) = error.downcast_ref::<TooManyAttempts>() {
            let delay = Duration::from(limit.retry_after());
            if expires_within(&self.payload, &self.options, delay) {
                return Ok((self.fail(&error, context).await?, error));
            }
            return Ok((self.release(delay, JobOutcome::Released).await?, error));
        }

        // Fail now so the job keeps this attempt's error rather than one saying the window has passed...
        let delay = backoff(&self.options.backoff, self.job.attempts());
        if expires_within(&self.payload, &self.options, delay) {
            let job = &self.payload.job;
            let error = error.context(format!(
                "`{job}` has run out of its `retry_for`, so it won't be retried"
            ));
            return Ok((self.fail(&error, context).await?, error));
        }
        if self.out_of_retries().instrument(untraced()).await {
            return Ok((self.fail(&error, context).await?, error));
        }

        // Only warn here. The worker reports the error once, when the job fails for good...
        let (job, attempt) = (&self.payload.job, self.job.attempts());
        let retry_in_ms = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX);
        self.payload
            .in_context_with(context, async {
                crate::errors::report::log_rendered(|| {
                    crate::foundation::telemetry::logging(&error, || {
                        tracing::warn!(
                            target: "laravel::queue",
                            job = %job,
                            attempt,
                            retry_in_ms,
                            "The job failed and will be retried: {error}"
                        );
                    });
                });
            })
            .await;

        Ok((self.release(delay, JobOutcome::Retrying).await?, error))
    }

    async fn delete(&self, outcome: JobOutcome) -> Result<JobOutcome> {
        if self.worker.finish(self.job.delete().instrument(untraced()).await?) {
            self.release_unique().await;
        }

        Ok(outcome)
    }

    async fn release_unique(&self) {
        if let Err(error) = self.payload.release_unique().instrument(untraced()).await {
            crate::foundation::telemetry::logging(&error, || {
                tracing::warn!(target: "laravel::queue", %error, job = %self.payload.job, "Couldn't release a unique job lock");
            });
        }
    }

    async fn release(&self, delay: Duration, outcome: JobOutcome) -> Result<JobOutcome> {
        self.worker
            .finish(self.job.release(delay).instrument(untraced()).await?);

        Ok(outcome)
    }

    async fn out_of_retries(&self) -> bool {
        let out_of_tries = match self.options.retry_for {
            Some(_) => expired(&self.payload, &self.options),
            None => self.job.attempts() >= self.options.tries.unwrap_or(DEFAULT_TRIES),
        };
        if out_of_tries {
            return true;
        }

        match &self.errors {
            Some(errors) => errors.exceeded().await,
            None => false,
        }
    }

    async fn fail(&self, error: &Error, context: Option<&Arc<Values>>) -> Result<JobOutcome> {
        let (job, payload, place) = (self.job, &self.payload, self.place);
        match job.fail(error).instrument(untraced()).await? {
            Failed::Lost => {
                self.worker.finish(Reservation::Lost);
                return Ok(JobOutcome::Failed);
            }
            Failed::Removed => {
                self.worker.record(job, payload.id, error).instrument(untraced()).await;
            }
            Failed::Kept => {}
        }
        self.release_unique().await;
        if tokio::time::timeout(self.timeout, payload.run_failed_hook(place, error, context))
            .await
            .is_err()
        {
            payload
                .report(JobTimedOut::new(payload.name(), self.timeout).into(), context)
                .await;
        }
        payload
            .in_context_with(context, async {
                emit(JobFailed {
                    job: info(payload, place),
                    error: error.clone(),
                })
                .await;
                Context::expect("a failed job").report_rendered(error);
            })
            .await;

        Ok(JobOutcome::Failed)
    }
}

async fn heartbeat(job: Reserved) {
    let mut interval = tokio::time::interval_at(Instant::now() + HEARTBEAT, HEARTBEAT);
    loop {
        interval.tick().await;
        match job.renew().await {
            Ok(Reservation::Held) => {}
            Ok(Reservation::Lost) => {
                tracing::warn!(
                    target: "laravel::queue",
                    "Another worker took over this job after its reservation lapsed, so it may run twice"
                );
                return;
            }
            Err(error) => crate::foundation::telemetry::logging(
                &error,
                || tracing::warn!(target: "laravel::queue", %error, "The job's reservation couldn't be renewed"),
            ),
        }
    }
}

struct AbortOnDrop<T>(JoinHandle<T>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

async fn exhausted(job: &Reserved, payload: &Payload, options: &JobOptions, errors: Option<&Errors>) -> Option<Error> {
    let tries = options.tries.unwrap_or(DEFAULT_TRIES);
    if expired(payload, options) {
        return Some(crate::error::fail(format!(
            "`{}` has run past its `retry_for`",
            payload.name()
        )));
    }
    if options.retry_for.is_none() && job.attempts() > tries {
        return Some(crate::error::fail(format!(
            "`{}` has been attempted more than its {tries} `tries` allow",
            payload.name()
        )));
    }

    let errors = errors?;
    if errors.started().await {
        return None;
    }
    tracing::warn!(
        target: "laravel::queue",
        job = %payload.job,
        "The worker running this job stopped before it finished, which counts as an error"
    );
    errors.exceeded().await.then(|| {
        crate::error::fail(format!(
            "`{}` stopped its worker, and that was the last of its {} `max_errors`",
            payload.job, errors.max
        ))
    })
}

fn expired(payload: &Payload, options: &JobOptions) -> bool {
    expires_within(payload, options, Duration::ZERO)
}

/// Whether the job's `retry_for` ends within `delay` from now, so a release for `delay` would only
/// fail it when it comes back.
fn expires_within(payload: &Payload, options: &JobOptions, delay: Duration) -> bool {
    options.retry_for.is_some_and(|window| {
        let window = i64::try_from(window.as_secs()).unwrap_or(i64::MAX);
        let delay = i64::try_from(delay.as_secs()).unwrap_or(i64::MAX);
        payload.dispatched_at.saturating_add(window) <= unix_now().saturating_add(delay)
    })
}

struct Errors {
    max: u32,
    count: String,
    running: String,
}

impl Errors {
    fn new(id: JobId, max: u32) -> Self {
        Self {
            max,
            count: format!("laravel:job-errors:{id}"),
            running: format!("laravel:job-running:{id}"),
        }
    }

    async fn started(&self) -> bool {
        crate::cache::add(&self.running, true, ERRORS_TTL)
            .await
            .unwrap_or_else(|error| {
                cache_failed(&error);
                true
            })
    }

    async fn finished(&self) {
        if let Err(error) = crate::cache::forget(&self.running).await {
            cache_failed(&error);
        }
    }

    async fn exceeded(&self) -> bool {
        match crate::cache::increment_or_add(&self.count, 1, ERRORS_TTL).await {
            Ok(count) => count >= i64::from(self.max),
            Err(error) => {
                cache_failed(&error);
                false
            }
        }
    }

    async fn forget(&self) {
        for key in [&self.count, &self.running] {
            if let Err(error) = crate::cache::forget(key).await {
                cache_failed(&error);
            }
        }
    }
}

fn cache_failed(error: &Error) {
    crate::foundation::telemetry::logging(
        error,
        || tracing::warn!(target: "laravel::queue", %error, "A job's errors couldn't be counted in the cache"),
    );
}

fn backoff(delays: &[crate::time::ExactDuration], attempt: u32) -> Duration {
    let index = usize::try_from(attempt.saturating_sub(1)).unwrap_or(usize::MAX);

    delays
        .get(index)
        .or_else(|| delays.last())
        .map_or(Duration::ZERO, |delay| **delay)
}

fn info(payload: &Payload, place: Place<'_>) -> JobInfo {
    JobInfo {
        id: payload.id,
        name: payload.job.clone(),
        connection: place.connection.to_owned(),
        queue: place.queue.to_owned(),
        attempt: place.number,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_follows_the_delays_and_repeats_the_last() {
        let delays = [Duration::from_secs(10).into(), Duration::from_secs(60).into()];

        assert_eq!(backoff(&delays, 1), Duration::from_secs(10));
        assert_eq!(backoff(&delays, 2), Duration::from_secs(60));
        assert_eq!(backoff(&delays, 5), Duration::from_secs(60));
        assert_eq!(backoff(&[], 3), Duration::ZERO);
    }
}
