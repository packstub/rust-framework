use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::context::{App, Context, Internals};
use crate::testing::fake_stack::{FakeGuard, FakeStack};
use crate::time::ExactDuration;

/// Make this application's [`sleep`](super::sleep) calls return at once and record their
/// durations, for tests.
///
/// Keep the returned handle alive while the test exercises the application. Dropping the handle
/// removes this fake, and any fake that was active before it becomes active again. The
/// application's HTTP requests, console commands, and application scopes share the fake, but
/// separate applications never do.
///
/// The fake covers only [`sleep`](super::sleep). A [`timeout`](super::timeout) still waits for its
/// limit, and so does the sleep of a workflow run.
///
/// # Panics
///
/// Panics outside an application context.
///
/// ```
/// use laravel::{Application, config::Env, task};
/// use laravel::time::ToSpan;
///
/// let app = Application::configure().replace_env(Env::default()).create();
///
/// # laravel::testing::__run(
/// app.scope(async || {
///     let sleeps = task::fake_sleep();
///
///     task::sleep(1.second()).await;
///     task::sleep(5.minutes()).await;
///
///     assert_eq!(sleeps.slept(), [1.second(), 5.minutes()]);
/// })
/// # );
/// ```
#[track_caller]
pub fn fake_sleep() -> SleepFake {
    let context = Context::expect("laravel::task::fake_sleep()");

    SleepFake {
        recording: context.part::<SleepFakes>().push(),
    }
}

/// An active sleep fake and the durations it recorded. [`fake_sleep`] returns it.
#[must_use = "bind the sleep fake to a name, as in `let sleeps = task::fake_sleep();`, because dropping it restores real sleeps, and `let _ = ..` drops it straight away"]
pub struct SleepFake {
    recording: FakeGuard<Recording>,
}

impl SleepFake {
    /// Also move the application's clock forward by each sleep, so code that sleeps and then reads
    /// [`laravel::now`](crate::now) sees the time it waited for.
    ///
    /// Each sleep moves the clock as [`Application::travel`](crate::Application::travel) does, so
    /// the time stands still between sleeps, and after the fake is dropped, until the test calls
    /// [`travel_back`](crate::Application::travel_back). Sleeps that run concurrently each move the
    /// clock by their whole duration.
    ///
    /// ```
    /// # use laravel::{Application, config::Env, task};
    /// # use laravel::time::ToSpan;
    /// # let app = Application::configure().replace_env(Env::default()).create();
    /// # laravel::testing::__run(app.scope(async || {
    /// let _sleeps = task::fake_sleep().and_travel();
    ///
    /// let started = laravel::now();
    /// task::sleep(5.minutes()).await;
    ///
    /// assert!(laravel::now() >= started.checked_add(5.minutes()).unwrap());
    /// # }));
    /// ```
    pub fn and_travel(self) -> Self {
        self.recording.state().travels = true;
        self
    }

    /// The durations of the sleeps that ran while this fake was active, in order.
    ///
    /// The fake records a sleep when the code awaits it.
    #[must_use]
    pub fn slept(&self) -> Vec<ExactDuration> {
        self.recording.state().slept.clone()
    }
}

impl fmt::Debug for SleepFake {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SleepFake")
            .field("slept", &self.slept())
            .finish_non_exhaustive()
    }
}

/// The application's active sleep fakes.
pub type SleepFakes = FakeStack<Recording>;

#[derive(Debug, Default)]
pub struct Recording(Mutex<State>);

#[derive(Debug, Default)]
struct State {
    travels: bool,
    slept: Vec<ExactDuration>,
}

impl Recording {
    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Record a sleep and return whether it moves the clock.
    fn record(&self, duration: ExactDuration) -> bool {
        let mut state = self.state();
        state.slept.push(duration);

        state.travels
    }
}

/// The fake that answers one call to [`sleep`](super::sleep).
pub(super) struct FakedSleep {
    app: Arc<App>,
    recording: Arc<Recording>,
}

impl FakedSleep {
    pub(super) fn active() -> Option<Self> {
        let context = Context::current()?;
        let recording = context.part::<SleepFakes>().active()?;

        Some(Self {
            app: Arc::clone(context.app()),
            recording,
        })
    }

    pub(super) async fn sleep(self, duration: ExactDuration) {
        if self.recording.record(duration) {
            self.app.clock.travel(duration);
        }

        // A loop that sleeps until another task finishes must still let that task run...
        tokio::task::yield_now().await;
    }
}
