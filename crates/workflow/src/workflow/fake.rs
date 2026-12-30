use std::any::type_name;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use serde_json::Value;

use super::Workflow;
use crate::context::{Context, Internals};
use crate::queue::__queueable::ModelRows;
use crate::testing::fake_stack::{FakeGuard, FakeStack};

/// Record the runs that start instead of starting them, for tests.
///
/// ```no_run
/// # #[derive(laravel::queue::Queueable)]
/// # pub struct OnboardUser { pub user_id: i64 }
/// # #[laravel::workflow::workflow]
/// # impl OnboardUser { async fn handle(self, run: &laravel::workflow::Run) -> laravel::Result<()> { Ok(()) } }
/// use laravel::workflow;
///
/// # async fn example() -> laravel::Result<()> {
/// let workflows = workflow::fake();
///
/// OnboardUser { user_id: 42 }.start().await?;
///
/// workflows.assert_started_where::<OnboardUser>(|run| run.user_id == 42);
/// # Ok(()) }
/// ```
///
/// The fake doesn't save a recorded run, and `start` returns an ID that no store knows. The fake
/// decodes each run from its input, with its models as they were when the run started. Dropping
/// the handle restores the enclosing fake. Every request and scope in the application shares the
/// fake, but other applications don't.
///
/// # Panics
///
/// Panics if called outside an application context.
#[track_caller]
pub fn fake() -> WorkflowFake {
    let context = Context::expect("laravel::workflow::fake()");
    let fakes = Fakes::of(&context);

    WorkflowFake {
        recording: fakes.push(),
    }
}

/// The starts that a workflow fake recorded, with assertions. [`fake()`] returns it.
#[must_use = "bind the workflow fake to a name, as in `let workflows = workflow::fake();`, because dropping it restores starting runs, and `let _ = ..` drops it straight away"]
pub struct WorkflowFake {
    recording: FakeGuard<Recording>,
}

impl std::fmt::Debug for WorkflowFake {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkflowFake").field("started", &self.names()).finish()
    }
}

impl WorkflowFake {
    /// The runs of `W` that started, in order, decoded from their input.
    ///
    /// # Panics
    ///
    /// Panics if a run's input doesn't decode as `W`.
    pub fn started<W: Workflow>(&self) -> Vec<W> {
        let starts: Vec<Arc<Start>> = self
            .recording
            .starts()
            .iter()
            .filter(|start| start.workflow == W::NAME)
            .cloned()
            .collect();

        // Decode outside the lock, since deserialization may run application code...
        starts
            .into_iter()
            .map(|start| {
                W::__assemble(start.input.clone(), &start.rows).unwrap_or_else(|error| {
                    panic!(
                        "the workflow `{}` couldn't be decoded from its input: {error}",
                        type_name::<W>()
                    )
                })
            })
            .collect()
    }

    /// Assert that a run of `W` started.
    ///
    /// # Panics
    ///
    /// Panics if no run of `W` started. The message lists what the fake recorded.
    #[track_caller]
    pub fn assert_started<W: Workflow>(&self) -> &Self {
        assert!(
            !self.started::<W>().is_empty(),
            "no run of `{}` was started; started: {:?}",
            type_name::<W>(),
            self.names(),
        );
        self
    }

    /// Assert that exactly this many runs of `W` started.
    ///
    /// # Panics
    ///
    /// Panics if a different number started. The message lists what the fake recorded.
    #[track_caller]
    pub fn assert_started_times<W: Workflow>(&self, expected: usize) -> &Self {
        assert_eq!(
            self.started::<W>().len(),
            expected,
            "unexpected number of runs of `{}` started; started: {:?}",
            type_name::<W>(),
            self.names(),
        );
        self
    }

    /// Assert that a run of `W` started whose input matches the predicate.
    ///
    /// # Panics
    ///
    /// Panics if no run matches. The message lists what the fake recorded.
    #[track_caller]
    pub fn assert_started_where<W: Workflow>(&self, predicate: impl Fn(&W) -> bool) -> &Self {
        assert!(
            self.started::<W>().iter().any(predicate),
            "no matching run of `{}` was started; started: {:?}",
            type_name::<W>(),
            self.names(),
        );
        self
    }

    /// Assert that no run started.
    ///
    /// # Panics
    ///
    /// Panics if a run started. The message lists what the fake recorded.
    #[track_caller]
    pub fn assert_nothing_started(&self) -> &Self {
        let names = self.names();
        assert!(names.is_empty(), "runs were started: {names:?}");
        self
    }

    fn names(&self) -> Vec<String> {
        self.recording
            .starts()
            .iter()
            .map(|start| format!("{} on {}:{}", start.workflow, start.connection, start.queue))
            .collect()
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
    pub(super) fn of(context: &Context) -> &Self {
        context.part()
    }
}

#[derive(Debug, Default)]
pub struct Recording(Mutex<Vec<Arc<Start>>>);

#[derive(Debug)]
struct Start {
    workflow: &'static str,
    input: Value,
    rows: ModelRows,
    connection: String,
    queue: String,
}

impl Recording {
    pub(super) fn record(
        &self,
        workflow: &'static str,
        input: Value,
        rows: ModelRows,
        connection: String,
        queue: String,
    ) {
        self.starts().push(Arc::new(Start {
            workflow,
            input,
            rows,
            connection,
            queue,
        }));
    }

    fn starts(&self) -> MutexGuard<'_, Vec<Arc<Start>>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}
