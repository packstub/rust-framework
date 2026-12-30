use std::any::Any;
use std::sync::{Arc, Mutex, PoisonError};

use futures_util::FutureExt;
use futures_util::future::BoxFuture;
use tokio::sync::watch;

use crate::context::{Context, Internals};
use crate::errors::panic;
use crate::{Error, Result};

pub type Callback = Box<dyn FnOnce() -> BoxFuture<'static, Result<()>> + Send>;

tokio::task_local! {
    static CURRENT: Option<Scope>;
    static COMMITS: Arc<Commits>;
}

/// Root commits begun while a future runs, so work that must follow them, such as releasing a cache
/// lock after its caller stops waiting, can wait for them. A commit runs in a task of its own, so it
/// can outlive the future that began it.
#[derive(Debug)]
pub struct Commits {
    running: tokio::sync::watch::Sender<usize>,
    parent: Option<Arc<Commits>>,
}

impl Commits {
    /// Track the root commits that `future` begins, including in nested tracking.
    pub fn track<F: Future>(future: F) -> (Arc<Self>, impl Future<Output = F::Output>) {
        let commits = Arc::new(Self {
            running: tokio::sync::watch::Sender::new(0),
            parent: COMMITS.try_with(Arc::clone).ok(),
        });
        (Arc::clone(&commits), COMMITS.scope(commits, future))
    }

    /// Wait until every tracked commit and its after-commit work has finished.
    pub async fn finished(&self) {
        let _ = self.running.subscribe().wait_for(|running| *running == 0).await;
    }

    fn start(self: &Arc<Self>) -> Running {
        for tracked in self.enclosing() {
            tracked.running.send_modify(|running| *running += 1);
        }
        Running(Arc::clone(self))
    }

    /// This tracking and every tracking it's nested in, innermost first.
    fn enclosing(&self) -> impl Iterator<Item = &Self> {
        std::iter::successors(Some(self), |commits| commits.parent.as_deref())
    }
}

/// A root commit in progress, counted by every enclosing [`Commits`] until it drops.
#[derive(Debug)]
pub struct Running(Arc<Commits>);

impl Drop for Running {
    fn drop(&mut self) {
        for tracked in self.0.enclosing() {
            tracked.running.send_modify(|running| *running -= 1);
        }
    }
}

/// Count a root commit beginning in the current task, for as long as the returned value lives.
pub fn commit_started() -> Option<Running> {
    COMMITS.try_with(Commits::start).ok()
}

/// A transaction frame installed for a task, and the task that runs the transaction's closure.
/// Only that task's queries join the transaction. A context restored in a spawned task keeps the
/// original task, so its queries don't join.
#[derive(Debug, Clone)]
pub struct Scope {
    frame: Arc<Frame>,
    task: Option<tokio::task::Id>,
    // A savepoint's enclosing scope can belong to another connection...
    parent: Option<Arc<Self>>,
}

impl Scope {
    fn current() -> Option<Self> {
        CURRENT.try_with(Clone::clone).ok().flatten()
    }

    fn ancestors(&self) -> impl Iterator<Item = &Self> {
        std::iter::successors(Some(self), |scope| scope.parent.as_deref())
    }

    fn resolved() -> Option<Self> {
        let mut scope = Self::current()?;
        if let Enclosing::Joins(frame) = scope.enclosing(scope.frame.connection) {
            scope.frame = frame;
            scope.task = tokio::task::try_id();
        }
        Some(scope)
    }

    fn enclosing(&self, connection: u64) -> Enclosing {
        for scope in self.ancestors() {
            if scope.frame.connection != connection {
                continue;
            }
            let Some((frame, owner)) = scope.frame.pending_frame(scope.task) else {
                continue;
            };
            let task = tokio::task::try_id();
            if scope.task != task || owner != task {
                return Enclosing::OtherTask;
            }
            return Enclosing::Joins(frame);
        }
        Enclosing::Outside
    }
}

/// The innermost frame in this task, or the frame it inherited when it was spawned.
pub fn current() -> Option<Arc<Frame>> {
    Scope::resolved().map(|scope| scope.frame)
}

/// The current frame with the task that runs its transaction, for a context to restore elsewhere.
pub fn captured() -> Option<Scope> {
    Scope::resolved()
}

/// Run `future` in `frame`'s transaction context, as the task whose queries join it.
///
/// While the future is alive, code outside it no longer follows the frame from its parent, so a
/// sibling `join!` branch keeps its own level instead of running its queries in this one.
pub fn scope<F: Future>(frame: Arc<Frame>, future: F) -> impl Future<Output = F::Output> {
    let task = tokio::task::try_id();
    let restore = RestoreExecution {
        frame: Arc::clone(&frame),
        previous: frame.replace_execution(Execution::Scoped(task)),
    };
    let scope = Scope {
        frame,
        task,
        parent: Scope::current().map(Arc::new),
    };
    async move {
        let _restore = restore;
        CURRENT.scope(Some(scope), future).await
    }
}

// `Transaction::scope` can re-enter a frame while its transaction closure is still running...
struct RestoreExecution {
    frame: Arc<Frame>,
    previous: Execution,
}

impl Drop for RestoreExecution {
    fn drop(&mut self) {
        self.frame.replace_execution(self.previous);
    }
}

/// Restore a captured transaction context, keeping the task that joins it.
pub fn restore<F: Future>(scope: Option<Scope>, future: F) -> impl Future<Output = F::Output> {
    CURRENT.scope(scope, future)
}

pub fn sync_restore<T>(scope: Option<Scope>, function: impl FnOnce() -> T) -> T {
    if scope.is_none() && !CURRENT.try_with(Option::is_some).unwrap_or(false) {
        return function();
    }
    CURRENT.sync_scope(scope, function)
}

/// The outcome of a transaction or savepoint, before any [after-commit work](after_commit) runs.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum TransactionOutcome {
    /// The outermost transaction committed, even if an after-commit callback failed.
    Committed,
    /// Laravel rolled back the transaction or savepoint, or one enclosing it.
    RolledBack,
    /// Laravel couldn't determine whether the database committed the transaction.
    Unknown,
}

/// An observer for a single transaction attempt or savepoint. Keeping the observer doesn't
/// keep the database connection open.
#[derive(Clone)]
pub struct TransactionObserver {
    state: ObserverState,
}

#[derive(Clone)]
enum ObserverState {
    Pending(watch::Receiver<Option<TransactionOutcome>>),
    Finished(TransactionOutcome),
}

impl std::fmt::Debug for TransactionObserver {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("TransactionObserver")
            .field("outcome", &self.outcome())
            .finish()
    }
}

impl TransactionObserver {
    /// Returns the outcome if the transaction has finished, or `None` if it's still pending.
    ///
    /// Releasing a savepoint leaves its outcome pending until the outermost transaction commits
    /// or an enclosing transaction rolls back.
    #[must_use]
    pub fn outcome(&self) -> Option<TransactionOutcome> {
        match &self.state {
            ObserverState::Finished(outcome) => Some(*outcome),
            ObserverState::Pending(receiver) => {
                if let Some(outcome) = *receiver.borrow() {
                    return Some(outcome);
                }
                if receiver.has_changed().is_err() {
                    return Some(receiver.borrow().unwrap_or(TransactionOutcome::Unknown));
                }
                None
            }
        }
    }

    /// Waits for the transaction to finish and returns its outcome.
    ///
    /// This resolves as soon as the transaction commits, rolls back, or ends in an unknown state,
    /// without waiting for [after-commit work](after_commit). Don't call `wait().await` inside
    /// the transaction you're observing, since it can't finish until your closure returns.
    pub async fn wait(&self) -> TransactionOutcome {
        match &self.state {
            ObserverState::Finished(outcome) => *outcome,
            ObserverState::Pending(receiver) => {
                if let Some(outcome) = *receiver.borrow() {
                    return outcome;
                }
                let mut receiver = receiver.clone();
                let _ = receiver.wait_for(Option::is_some).await;
                receiver.borrow().unwrap_or(TransactionOutcome::Unknown)
            }
        }
    }
}

/// Returns an observer for the innermost transaction or savepoint in the current scope, on any
/// connection, or `None` outside a transaction.
///
/// If you restore a context after its savepoint ends, new observers follow the transaction that
/// queries on the same connection join. If they don't join one, the observer reports the captured
/// savepoint's outcome. A task started with `laravel::task::spawn` keeps observing the transaction
/// or savepoint that was open when the task was spawned.
///
/// ```no_run
/// use laravel::{db, task};
///
/// pub fn log_order_outcome(order_id: i64) -> laravel::Result<()> {
///     let Some(observer) = db::observe_transaction() else {
///         return Ok(());
///     };
///
///     task::background(async move {
///         let outcome = observer.wait().await;
///
///         tracing::info!(order_id, ?outcome, "Order transaction finished");
///
///         Ok(())
///     })
/// }
/// ```
#[must_use]
pub fn observe_transaction() -> Option<TransactionObserver> {
    current().map(|frame| frame.observe())
}

/// Callbacks gathered when finishing a frame, split so committed work runs and discarded work
/// drops after the connection lock is released.
#[derive(Default)]
pub struct Finished {
    pub run: Vec<Callback>,
    pub discard: Vec<Callback>,
}

impl std::fmt::Debug for Finished {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Finished")
            .field("run", &self.run.len())
            .field("discard", &self.discard.len())
            .finish()
    }
}

#[derive(Clone, Copy)]
enum Status {
    Pending,
    Released,
    Finished(TransactionOutcome),
}

#[derive(Clone, Copy)]
enum Execution {
    Inline,
    Scoped(Option<tokio::task::Id>),
    Finalizing,
}

struct State {
    status: Status,
    execution: Execution,
    observers: Option<watch::Sender<Option<TransactionOutcome>>>,
    callbacks: Vec<Callback>,
    children: Vec<Arc<Frame>>,
}

struct Parent {
    frame: Arc<Frame>,
    task: Option<tokio::task::Id>,
}

pub struct Frame {
    connection: u64,
    /// The transaction's shared connection, which queries joining it use.
    handle: Box<dyn Any + Send + Sync>,
    parent: Option<Parent>,
    state: Mutex<State>,
}

impl std::fmt::Debug for Frame {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("Frame").finish_non_exhaustive()
    }
}

impl Frame {
    /// A level's frame. A savepoint joins its parent's children once the database has begun it.
    pub fn new(connection: u64, handle: Box<dyn Any + Send + Sync>, parent: Option<&Arc<Self>>) -> Arc<Self> {
        Arc::new(Self {
            connection,
            handle,
            parent: parent.map(|frame| Parent {
                frame: Arc::clone(frame),
                task: tokio::task::try_id(),
            }),
            state: Mutex::new(State {
                status: Status::Pending,
                execution: Execution::Inline,
                observers: None,
                callbacks: Vec::new(),
                children: Vec::new(),
            }),
        })
    }

    /// Record a savepoint the database has begun inside this frame's level.
    pub fn nest(&self, child: Arc<Self>) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        // Never create a parent-child cycle after `finish` has already drained `children`...
        if !matches!(state.status, Status::Finished(_)) {
            state.children.push(child);
        }
    }

    pub fn handle<T: 'static>(&self) -> Option<&T> {
        self.handle.downcast_ref()
    }

    fn replace_execution(&self, execution: Execution) -> Execution {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        std::mem::replace(&mut state.execution, execution)
    }

    /// Keep new work in the parent while the database releases or rolls back this savepoint.
    pub fn begin_finalization(&self) {
        if self.parent.is_some() {
            self.replace_execution(Execution::Finalizing);
        }
    }

    fn pending_execution(&self) -> Option<Execution> {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        matches!(state.status, Status::Pending).then_some(state.execution)
    }

    // A transferred savepoint doesn't give its new task ownership of the parent...
    fn pending_frame(
        self: &Arc<Self>,
        mut owner: Option<tokio::task::Id>,
    ) -> Option<(Arc<Self>, Option<tokio::task::Id>)> {
        let mut frame = Arc::clone(self);
        let execution = loop {
            if let Some(execution) = frame.pending_execution() {
                break execution;
            }
            let parent = frame.parent.as_ref()?;
            owner = parent.task;
            frame = Arc::clone(&parent.frame);
        };
        if let Execution::Scoped(task) = execution {
            owner = task;
        }
        let task = tokio::task::try_id();
        while owner == task {
            let Some(child) = frame.open_child() else { break };
            owner = child.parent.as_ref()?.task;
            frame = child;
        }
        Some((frame, owner))
    }

    /// The savepoint that code in this frame's scope runs in: one begun with `begin` and used inline.
    /// A savepoint whose closure runs in its own scope belongs to other code, such as another `join!`
    /// branch.
    fn open_child(&self) -> Option<Arc<Self>> {
        let child = self
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .children
            .last()
            .cloned()?;
        matches!(child.pending_execution(), Some(Execution::Inline)).then_some(child)
    }

    pub fn observe(&self) -> TransactionObserver {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if let Status::Finished(outcome) = state.status {
            return TransactionObserver {
                state: ObserverState::Finished(outcome),
            };
        }
        let sender = state.observers.get_or_insert_with(|| watch::Sender::new(None));
        TransactionObserver {
            state: ObserverState::Pending(sender.subscribe()),
        }
    }

    fn register(&self, callback: Callback) -> Result<Option<Callback>> {
        let status = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            if matches!(state.status, Status::Pending) {
                state.callbacks.push(callback);
                return Ok(None);
            }
            state.status
        };
        match status {
            Status::Released => self
                .parent
                .as_ref()
                .expect("a released frame is always a savepoint with a parent")
                .frame
                .register(callback),
            Status::Finished(TransactionOutcome::Committed) => Ok(Some(callback)),
            Status::Finished(TransactionOutcome::RolledBack) => Err(crate::error::fail(
                "can't register after-commit work in a rolled-back transaction context",
            )),
            Status::Finished(TransactionOutcome::Unknown) => Err(crate::error::fail(
                "can't register after-commit work because the transaction's commit outcome is unknown",
            )),
            Status::Pending => unreachable!(),
        }
    }

    /// Commit this frame's level. A savepoint's callbacks wait for its parent's outcome, and a root's
    /// are returned to run.
    pub fn commit(&self) -> Finished {
        if self.parent.is_none() {
            return self.finish(TransactionOutcome::Committed);
        }
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if matches!(state.status, Status::Pending) {
            state.status = Status::Released;
        }
        Finished::default()
    }

    /// Record the outcome for this frame and its savepoints. The caller runs or drops the
    /// callbacks after releasing the connection lock.
    pub fn finish(&self, outcome: TransactionOutcome) -> Finished {
        let mut finished = Finished::default();
        self.finish_into(outcome, &mut finished);
        finished
    }

    fn finish_into(&self, outcome: TransactionOutcome, finished: &mut Finished) {
        let (effective, callbacks, children) = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            if matches!(state.status, Status::Finished(_)) {
                return;
            }
            let effective = if outcome == TransactionOutcome::Committed
                && self.parent.is_some()
                && !matches!(state.status, Status::Released)
            {
                TransactionOutcome::RolledBack
            } else {
                outcome
            };
            state.status = Status::Finished(effective);
            if let Some(sender) = state.observers.take() {
                sender.send_replace(Some(effective));
            }
            (
                effective,
                std::mem::take(&mut state.callbacks),
                std::mem::take(&mut state.children),
            )
        };
        for child in children {
            child.finish_into(effective, finished);
        }
        if effective == TransactionOutcome::Committed {
            finished.run.extend(callbacks);
        } else {
            finished.discard.extend(callbacks);
        }
    }
}

/// Run callbacks in the root commit's task, outside the committing application's context.
/// Each callback restores its registration context. The shutdown deadline stops unfinished work.
pub fn run_committed(
    callbacks: Vec<Callback>,
    cut_off: Option<impl Future<Output = ()> + Send + 'static>,
) -> BoxFuture<'static, Result<()>> {
    let run = panic::catch(async move {
        for callback in callbacks {
            callback().await?;
        }
        Ok::<_, Error>(())
    });

    Box::pin(async move {
        let result = match cut_off {
            Some(cut_off) => tokio::select! {
                biased;
                () = cut_off => Err(crate::error::fail("the application shut down before after-commit work finished")),
                result = run => result,
            },
            None => run.await,
        };
        result.map_err(|source| AfterCommitError { source: source.into() }.into())
    })
}

/// Where the current task stands relative to a pending transaction on `connection`.
#[derive(Debug)]
pub enum Enclosing {
    Outside,
    /// The task runs the innermost pending transaction level on the connection.
    Joins(Arc<Frame>),
    /// The transaction is pending, but another task runs it, such as the task that spawned this one.
    OtherTask,
}

pub fn enclosing(connection: u64) -> Enclosing {
    Scope::current().map_or(Enclosing::Outside, |scope| scope.enclosing(connection))
}

/// The error a transaction returns when it committed, but work registered with [`after_commit`]
/// failed afterward.
///
/// The data is committed, so don't run the transaction again. The error's
/// [`source`](std::error::Error::source) is the work's own error.
///
/// ```no_run
/// # fn example(error: laravel::Error) {
/// if error.is::<laravel::db::AfterCommitError>() {
///     tracing::error!("The order committed, but its confirmation email failed");
/// }
/// # }
/// ```
#[derive(Debug, thiserror::Error)]
#[error("database transaction committed, but an after-commit callback failed")]
pub struct AfterCommitError {
    #[source]
    source: Box<dyn std::error::Error + Send + Sync>,
}

/// Runs `callback` once the current transaction commits, or right away when no transaction is open.
///
/// The current transaction is the innermost one whose closure or
/// [`scope`](super::Transaction::scope) this task is running, on any connection. Inside a
/// savepoint, the work waits for the outermost transaction to commit. A rollback, or a failed
/// attempt of [`transaction_with_attempts`](super::transaction_with_attempts), discards the work.
/// Work started with `task::background` never belongs to a transaction, so it runs right away.
///
/// After the commit, the work runs in a task of its own, so it finishes even if the caller stops
/// waiting, and graceful shutdown waits for it. A transaction's work runs in the order it was
/// registered, after the work of the transactions nested in it. If one callback fails or panics,
/// the callbacks after it don't run, and the transaction returns an [`AfterCommitError`].
///
/// The work lives in memory, so it's lost if the process exits before it runs. For work that must
/// not be lost, dispatch a job instead.
///
/// ```no_run
/// # async fn example() -> laravel::Result<()> {
/// use laravel::db;
///
/// let user_id = 42_i64;
///
/// db::after_commit(move || async move {
///     tracing::info!(user_id, "Order placed");
///
///     Ok(())
/// })
/// .await?;
/// # Ok(()) }
/// ```
///
/// # Errors
///
/// Returns `callback`'s error when the callback runs right away, and returns an error when the
/// current transaction has already rolled back or its commit outcome is unknown.
pub async fn after_commit<F, Fut>(callback: F) -> Result<()>
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: Future<Output = Result<()>> + Send + 'static,
{
    register(current(), callback).await
}

pub async fn register<F, Fut>(frame: Option<Arc<Frame>>, callback: F) -> Result<()>
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: Future<Output = Result<()>> + Send + 'static,
{
    if let Some(callback) = defer(frame, callback)? {
        callback().await?;
    }
    Ok(())
}

/// Run synchronous work when `frame` commits, or now if it already has.
pub fn defer_sync(frame: Arc<Frame>, work: impl FnOnce() -> Result<()> + Send + 'static) -> Result<()> {
    match defer(Some(frame), move || std::future::ready(work()))? {
        Some(callback) => callback()
            .now_or_never()
            .unwrap_or_else(|| unreachable!("synchronous work completes on its first poll")),
        None => Ok(()),
    }
}

fn defer<F, Fut>(frame: Option<Arc<Frame>>, callback: F) -> Result<Option<Callback>>
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: Future<Output = Result<()>> + Send + 'static,
{
    let context = Context::current().map(Context::without_database_transaction);
    let callback: Callback = Box::new(move || {
        Box::pin(async move {
            match context {
                Some(context) => context.scope(async move { callback().await }).await,
                None => callback().await,
            }
        })
    });
    match frame {
        Some(frame) => frame.register(callback),
        None => Ok(Some(callback)),
    }
}
