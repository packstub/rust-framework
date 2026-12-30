//! Queued listeners: listeners that a queue worker runs later, from the event stored as a job.

use std::fmt;
use std::future::Future;
use std::ops::Deref;
use std::sync::Arc;

use serde_json::Value;

use super::{Event, Listener};
use crate::queue::__queueable::ModelRows;
use crate::queue::{Attempt, Job, JobOptions, MiddlewareGroup, Queueable};
use crate::time::Moment;
use crate::{Error, Result};

/// A listener that a queue worker runs, instead of the dispatch that raised its event.
///
/// [`#[listener(queued)]`](macro@super::listener) implements this trait for an async function,
/// or for an `impl` block with a `handle` function. Dispatching the event pushes a [`Queued`] job
/// that holds the event, and a worker later runs [`handle`](Self::handle) with a copy of the
/// event restored from the queue. The event derives
/// [`Queueable`](derive@crate::queue::Queueable), so the queue stores its model fields as their
/// keys. [`Created<M>`](crate::model::Created) and [`Updated<M>`](crate::model::Updated) are
/// queueable too.
///
/// If the connection can't accept the job, the dispatch returns the connection's error. On the
/// `sync` connection, the listener runs during the dispatch, and the listener's error fails the
/// dispatch. Inside a database transaction, the job waits for the commit, so the transaction
/// returns these errors as an [`AfterCommitError`](crate::db::AfterCommitError) instead.
pub trait QueuedListener: Send + Sync + 'static {
    /// The event this listener handles.
    type Event: Queueable;

    /// The name the queue stores the listener's job under.
    ///
    /// `#[listener(queued)]` sets the name to the listener's path, unless its `name = ".."` option
    /// gives another name.
    const NAME: &'static str;

    /// The job's queue, retries, and timeout. Defaults to [`JobOptions::new`].
    #[must_use]
    fn options() -> JobOptions {
        JobOptions::new()
    }

    /// The connection to push the job to, or `None` for the default connection.
    #[must_use]
    fn connection() -> Option<&'static str> {
        None
    }

    /// How long the job waits after it's pushed before a worker may run it, or `None` to run it as
    /// soon as a worker is free.
    #[must_use]
    fn delay() -> Option<Moment> {
        None
    }

    /// Whether to queue the listener for this event.
    ///
    /// When this function returns `false`, the listener doesn't run. The function runs before the
    /// job is pushed, so inside a database transaction it runs once the transaction commits.
    #[must_use]
    fn should_queue(event: &Self::Event) -> bool {
        let _ = event;
        true
    }

    /// The middleware that wraps `handle` on each attempt, with the first middleware outermost.
    /// Defaults to no middleware.
    #[must_use]
    fn middleware(event: &Self::Event) -> MiddlewareGroup {
        let _ = event;
        MiddlewareGroup::new()
    }

    /// The ID that tells this listener's debounced jobs apart when its options set `debounce_for`.
    ///
    /// [`Job::debounce_id`] describes how the ID works. Defaults to an empty ID, so every job of
    /// the listener shares one ID.
    #[must_use]
    fn debounce_id(event: &Self::Event) -> String {
        let _ = event;
        String::new()
    }

    /// Handle the event on the worker.
    ///
    /// An error fails the attempt. The worker then retries the job or fails it for good, as it does
    /// for any other job.
    fn handle(event: Event<Self::Event>, attempt: &Attempt) -> impl Future<Output = Result<()>> + Send;

    /// Clean up after the job has failed for good.
    ///
    /// The function receives a copy of the event restored from the queue.
    fn failed(event: Event<Self::Event>, error: &Error, attempt: &Attempt) -> impl Future<Output = Result<()>> + Send {
        let _ = (event, error, attempt);
        async { Ok(()) }
    }
}

/// The job that a [queued listener](QueuedListener) pushes, which holds the event until a worker
/// runs the listener.
///
/// `Queued<L>` dereferences to the event, so queue fake assertions and [`app.job(..)`] can read
/// the event's fields directly:
///
/// ```no_run
/// use laravel::event::{Event, Queued, listener};
/// # #[derive(laravel::event::Event, laravel::queue::Queueable)]
/// # pub struct OrderPlaced { pub order_id: i64 }
///
/// #[listener(queued)]
/// async fn send_receipt(event: Event<OrderPlaced>) {}
///
/// # fn example() {
/// let queue = laravel::queue::fake();
/// // ...
/// queue.assert_pushed_where::<Queued<send_receipt>>(|job| job.order_id == 42);
/// # }
/// ```
///
/// [`app.job(..)`]: crate::testing::RunsJobs::job
pub struct Queued<L: QueuedListener> {
    event: Event<L::Event>,
}

impl<L: QueuedListener> Queued<L> {
    /// Create the listener's job for this event, such as to run the job with
    /// [`app.job(..)`](crate::testing::RunsJobs::job) in a test.
    pub fn new(event: L::Event) -> Self {
        Self {
            event: Event(Arc::new(event)),
        }
    }
}

impl<L: QueuedListener> Deref for Queued<L> {
    type Target = L::Event;

    fn deref(&self) -> &L::Event {
        &self.event
    }
}

impl<L: QueuedListener> Clone for Queued<L> {
    fn clone(&self) -> Self {
        Self {
            event: self.event.clone(),
        }
    }
}

impl<L: QueuedListener> fmt::Debug for Queued<L>
where
    L::Event: fmt::Debug,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Queued").field(&*self.event).finish()
    }
}

impl<L: QueuedListener> Queueable for Queued<L> {
    fn __store(&self, rows: &mut ModelRows) -> Result<Value> {
        self.event.__store(rows)
    }

    fn __assemble(stored: Value, rows: &ModelRows) -> Result<Self> {
        L::Event::__assemble(stored, rows).map(Self::new)
    }

    async fn __restore(stored: Value) -> Result<Self> {
        L::Event::__restore(stored).await.map(Self::new)
    }
}

impl<L: QueuedListener> Job for Queued<L> {
    const NAME: &'static str = L::NAME;

    fn options() -> JobOptions {
        L::options()
    }

    fn middleware(&self) -> MiddlewareGroup {
        L::middleware(&self.event)
    }

    fn debounce_id(&self) -> String {
        L::debounce_id(&self.event)
    }

    fn handle(self, attempt: &Attempt) -> impl Future<Output = Result<()>> + Send {
        L::handle(self.event, attempt)
    }

    fn failed(self, error: &Error, attempt: &Attempt) -> impl Future<Output = Result<()>> + Send {
        L::failed(self.event, error, attempt)
    }
}

/// Infers [`Listener`] for queued listeners, apart from listener functions.
#[doc(hidden)]
#[derive(Debug)]
pub enum __Queued {}

impl<L: QueuedListener> Listener<L::Event, __Queued> for L {
    const __QUEUED: bool = true;

    fn call(&self, event: Event<L::Event>) -> impl Future<Output = Result<()>> + Send {
        push::<L>(event)
    }
}

pub(super) async fn push<L: QueuedListener>(event: Event<L::Event>) -> Result<()> {
    if !L::should_queue(&event) {
        return Ok(());
    }

    let mut dispatch = crate::queue::dispatch(Queued::<L> { event });
    if let Some(connection) = L::connection() {
        dispatch = dispatch.on_connection(connection);
    }
    if let Some(delay) = L::delay() {
        dispatch = dispatch.delay(delay);
    }

    dispatch.await.map(drop)
}
