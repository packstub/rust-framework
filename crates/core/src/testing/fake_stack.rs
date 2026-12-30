use std::fmt;
use std::ops::Deref;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// One application's active fakes for a subsystem, most recent last. Each `fake()` pushes a
/// recording, and the subsystem records into the most recent one until its guard drops.
pub struct FakeStack<R>(Arc<Mutex<Vec<Arc<R>>>>);

impl<R> FakeStack<R> {
    /// Push a fresh recording and return the guard that removes it again.
    pub fn push(&self) -> FakeGuard<R>
    where
        R: Default,
    {
        let recording = Arc::new(R::default());
        self.lock().push(Arc::clone(&recording));

        FakeGuard {
            stack: Arc::clone(&self.0),
            recording,
        }
    }

    /// The most recent recording, cloned out so callers record without holding the stack lock.
    pub fn active(&self) -> Option<Arc<R>> {
        self.lock().last().cloned()
    }

    /// Every active recording, oldest first.
    pub fn recordings(&self) -> Vec<Arc<R>> {
        self.lock().clone()
    }

    fn lock(&self) -> MutexGuard<'_, Vec<Arc<R>>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl<R> Default for FakeStack<R> {
    fn default() -> Self {
        Self(Arc::default())
    }
}

impl<R> fmt::Debug for FakeStack<R> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let active = self.lock().len();
        f.debug_struct("FakeStack").field("active", &active).finish()
    }
}

/// A recording on a [`FakeStack`]. Dropping it removes the recording, wherever it sits, so guards
/// dropped out of order never restore a finished fake.
pub struct FakeGuard<R> {
    stack: Arc<Mutex<Vec<Arc<R>>>>,
    recording: Arc<R>,
}

impl<R> fmt::Debug for FakeGuard<R> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FakeGuard").finish_non_exhaustive()
    }
}

impl<R> Deref for FakeGuard<R> {
    type Target = R;

    fn deref(&self) -> &R {
        &self.recording
    }
}

impl<R> Drop for FakeGuard<R> {
    fn drop(&mut self) {
        self.stack
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|recording| !Arc::ptr_eq(recording, &self.recording));
    }
}
