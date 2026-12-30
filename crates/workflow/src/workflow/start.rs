use std::collections::BTreeMap;
use std::future::IntoFuture;
use std::marker::PhantomData;
use std::panic::Location;

use futures_util::future::BoxFuture;

use super::advance::{self, encode_context};
use super::store::{Created, NewRun};
use super::{Fakes, Manager, RunId, Workflow};
use crate::Result;
use crate::context::{Context, Internals};
use crate::queue::__queueable::ModelRows;
use crate::queue::{QueueManager, QueueManagerInternals as _};
use crate::time::Moment;
use crate::time::MomentInternals as _;

/// A run that hasn't been saved yet, built by [`Workflow::start`](super::Workflow::start).
///
/// Choose where the run's jobs go, then await the start to save the run and queue its first
/// advance. Awaiting returns the run's [`RunId`], or a [`Started`] after [`unique`](Self::unique).
/// The run keeps its connection and queue for its whole life. Inside a database transaction, the
/// start saves and queues the run when the transaction commits, and does nothing if the
/// transaction rolls back, as a [dispatch](crate::queue::PendingDispatch) does.
///
/// ```no_run
/// # #[derive(laravel::queue::Queueable)]
/// # pub struct OnboardUser { pub user_id: i64 }
/// # #[laravel::workflow::workflow]
/// # impl OnboardUser { async fn handle(self, run: &laravel::workflow::Run) -> laravel::Result<()> { Ok(()) } }
/// use laravel::time::ToSpan;
///
/// # async fn example() -> laravel::Result<()> {
/// let run_id = OnboardUser { user_id: 42 }
///     .start()
///     .on_connection("redis")
///     .on_queue("workflows")
///     .delay(1.hours())
///     .attribute("plan", "pro")
///     .await?;
/// # Ok(()) }
/// ```
#[derive(Debug)]
#[must_use = "a run starts only when its start is awaited"]
pub struct PendingStart<W, S = RunId> {
    workflow: W,
    connection: Option<String>,
    queue: Option<String>,
    delay: Option<Moment>,
    attributes: BTreeMap<String, String>,
    unique: Option<String>,
    purge: bool,
    tokens: Vec<String>,
    caller: &'static Location<'static>,
    started: PhantomData<fn() -> S>,
}

/// What a [unique](PendingStart::unique) start did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Started {
    /// The start saved a new run and queued its first advance.
    New(RunId),
    /// An unfinished run already held the key, so the start saved nothing. The ID is the
    /// existing run's.
    Existing(RunId),
    /// The start waits for the current database transaction to commit. The run starts then,
    /// unless an unfinished run holds the key by that time.
    Pending(RunId),
}

impl Started {
    /// The ID of the new run, of the run that holds the key, or of the run that starts when the
    /// transaction commits.
    #[must_use]
    pub const fn id(self) -> RunId {
        match self {
            Self::New(id) | Self::Existing(id) | Self::Pending(id) => id,
        }
    }
}

impl<W: Workflow> PendingStart<W> {
    #[track_caller]
    pub(super) fn new(workflow: W) -> Self {
        Self {
            workflow,
            connection: None,
            queue: None,
            delay: None,
            attributes: BTreeMap::new(),
            unique: None,
            purge: false,
            tokens: Vec::new(),
            caller: Location::caller(),
            started: PhantomData,
        }
    }

    /// Start the run only if no unfinished run holds `key`, such as `orders.42`.
    ///
    /// This way, a request sent twice starts one run. A run holds its key until it completes,
    /// fails, or is cancelled. Awaiting returns a [`Started`], which tells a new run apart from the
    /// run that already holds the key:
    ///
    /// ```no_run
    /// # #[derive(laravel::queue::Queueable)]
    /// # pub struct ApproveExpense { pub expense_id: i64 }
    /// # #[laravel::workflow::workflow]
    /// # impl ApproveExpense { async fn handle(self, run: &laravel::workflow::Run) -> laravel::Result<()> { Ok(()) } }
    /// use laravel::workflow::Started;
    ///
    /// # async fn example(expense_id: i64) -> laravel::Result<()> {
    /// let started = ApproveExpense { expense_id }
    ///     .start()
    ///     .unique(format!("expenses.{expense_id}"))
    ///     .await?;
    ///
    /// if let Started::Existing(run_id) = started {
    ///     tracing::info!(%run_id, "the expense is already waiting for approval");
    /// }
    /// # Ok(()) }
    /// ```
    pub fn unique(self, key: impl Into<String>) -> PendingStart<W, Started> {
        PendingStart {
            workflow: self.workflow,
            connection: self.connection,
            queue: self.queue,
            delay: self.delay,
            attributes: self.attributes,
            unique: Some(key.into()),
            purge: self.purge,
            tokens: self.tokens,
            caller: self.caller,
            started: PhantomData,
        }
    }
}

impl<W: Workflow, S> PendingStart<W, S> {
    /// Send the run's jobs to this queue connection instead of the default connection.
    pub fn on_connection(mut self, connection: impl Into<String>) -> Self {
        self.connection = Some(connection.into());
        self
    }

    /// Send the run's jobs to this queue instead of the queue the workflow or connection chooses.
    pub fn on_queue(mut self, queue: impl Into<String>) -> Self {
        self.queue = Some(queue.into());
        self
    }

    /// Start the run later, after a span such as `1.hours()`, or at a
    /// [`Timestamp`](crate::time::Timestamp).
    pub fn delay(mut self, delay: impl Into<Moment>) -> Self {
        self.delay = Some(delay.into());
        self
    }

    /// Label the run, such as with its tenant, so `workflow:list --attribute tenant=acme` finds it.
    ///
    /// The workflow may change its labels with [`Run::set_attribute`](super::Run::set_attribute).
    pub fn attribute(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.attributes.insert(name.into(), value.into());
        self
    }

    /// Make the run own `token` from its start, so the values that
    /// [`workflow::resume`](super::resume) gives the token before the run reaches its wait are
    /// kept for the run.
    ///
    /// For example, a step might ask a payment gateway to charge a card, and the gateway's webhook
    /// might arrive before the step returns. Without the claim, no run owns the token until the
    /// run reaches [`wait_for`](super::Run::wait_for), so the webhook's resume finds no run:
    ///
    /// ```no_run
    /// # #[derive(laravel::queue::Queueable)]
    /// # pub struct ChargeOrder { pub order_id: i64 }
    /// # #[laravel::workflow::workflow]
    /// # impl ChargeOrder { async fn handle(self, run: &laravel::workflow::Run) -> laravel::Result<()> { Ok(()) } }
    /// # async fn example(order_id: i64) -> laravel::Result<()> {
    /// let run_id = ChargeOrder { order_id }
    ///     .start()
    ///     .claim(format!("orders.{order_id}.charged"))
    ///     .await?;
    /// # Ok(()) }
    /// ```
    ///
    /// Awaiting the start fails if an unfinished run already owns the token, with an error that
    /// names that run. You may call `claim` once for each token.
    pub fn claim(mut self, token: impl AsRef<str>) -> Self {
        self.tokens.push(token.as_ref().to_owned());
        self
    }

    /// Delete the run's data when it completes, fails, or is cancelled.
    ///
    /// The store deletes the run's input, output, and error, and its steps' outputs and errors.
    /// The run keeps its ID, status, attributes, and its steps' names and times, so
    /// `workflow:list` still shows it, but a failed run can't be retried. Use it for a run that
    /// handles data you must not keep, such as bank details.
    pub fn purge_when_finished(mut self) -> Self {
        self.purge = true;
        self
    }

    async fn send(self) -> Result<Started> {
        let context = Context::expect_for("laravel::workflow start()", self.caller);
        let (connection, queue) = QueueManager::of(context.services())
            .route(self.connection.as_deref(), self.queue.as_deref().or(W::queue()))?;
        let mut rows = ModelRows::new();
        let input = crate::queue::store_queueable("workflow", W::NAME, &self.workflow, &mut rows)?;
        let id = RunId::generate();
        if let Some(recording) = Fakes::of(&context).active() {
            return start_after_commit(id, async move {
                recording.record(W::NAME, input, rows, connection, queue);
                Ok(None)
            })
            .await;
        }

        let created_at = advance::now();
        let wake_at = self
            .delay
            .and_then(|delay| jiff::Timestamp::try_from(delay.time()).ok())
            .map_or(created_at, |at| at.max(created_at));
        let run = NewRun {
            id,
            workflow: W::NAME.to_owned(),
            input: serde_json::to_string(&input)?,
            context: encode_context(&context)?,
            connection,
            queue,
            created_at,
            wake_at,
            attributes: self.attributes,
            unique: self.unique,
            purge: self.purge,
            tokens: self.tokens,
        };
        let store = Manager::of(context.services()).store()?;
        start_after_commit(id, async move {
            let (connection, queue) = (run.connection.clone(), run.queue.clone());
            match store.create(run).await? {
                Created::Saved => {}
                Created::Existing(existing) => return Ok(Some(existing)),
                Created::Taken { token, owner } => {
                    return Err(crate::error::fail(format!(
                        "the workflow `{}` can't claim the token `{token}`, which the unfinished run `{owner}` owns",
                        W::NAME
                    )));
                }
            }
            advance::schedule(id, W::NAME, &connection, &queue, Some(wake_at)).await?;

            Ok(None)
        })
        .await
    }
}

/// Build a new run that starts now, with no attributes, for in-process workflow tests.
#[must_use]
pub fn starting_run(
    workflow: String,
    input: String,
    context: &Context,
    (connection, queue): (String, String),
    tokens: Vec<String>,
) -> NewRun {
    let now = advance::now();
    NewRun {
        id: RunId::generate(),
        workflow,
        input,
        context: encode_context(context).unwrap_or_default(),
        connection,
        queue,
        created_at: now,
        wake_at: now,
        attributes: BTreeMap::new(),
        unique: None,
        purge: false,
        tokens,
    }
}

async fn start_after_commit(
    id: RunId,
    start: impl Future<Output = Result<Option<RunId>>> + Send + 'static,
) -> Result<Started> {
    #[cfg(feature = "database")]
    if crate::db::callbacks::current().is_some() {
        crate::db::after_commit(move || async move { start.await.map(drop) }).await?;
        return Ok(Started::Pending(id));
    }

    Ok(start.await?.map_or(Started::New(id), Started::Existing))
}

impl<W: Workflow> IntoFuture for PendingStart<W> {
    type Output = Result<RunId>;
    type IntoFuture = BoxFuture<'static, Result<RunId>>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(async move { self.send().await.map(Started::id) })
    }
}

impl<W: Workflow> IntoFuture for PendingStart<W, Started> {
    type Output = Result<Started>;
    type IntoFuture = BoxFuture<'static, Result<Started>>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(self.send())
    }
}
