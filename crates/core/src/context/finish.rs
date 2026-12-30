use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::task::{self, Poll};

use futures_util::future::BoxFuture;

use super::{Context, Internals};
use crate::error::Result;
use crate::errors::panic;

type Callback = BoxFuture<'static, Result<()>>;

/// Lifecycle state of a context's finish queue.
const EMPTY: u8 = 0;
const ACTIVE: u8 = 1;
const CLOSED: u8 = 2;
const UNOWNED: u8 = 3;

/// Per-unit-of-work finish callbacks, allocated lazily so contexts that never register a callback
/// stay allocation-free and lock-free.
pub(super) struct Finish {
    state: AtomicU8,
    queue: OnceLock<Box<Mutex<Queue>>>,
}

#[derive(Default)]
struct Queue {
    closed: bool,
    order: VecDeque<Entry>,
    keyed: HashMap<String, Callback>,
}

enum Entry {
    Callback(Callback),
    Keyed(String),
}

#[derive(Clone, Copy)]
enum Reject {
    Closed,
    Unowned,
}

impl Queue {
    fn push(&mut self, key: Option<&str>, callback: Callback) -> Option<Callback> {
        let Some(key) = key else {
            self.order.push_back(Entry::Callback(callback));
            return None;
        };

        if let Some(existing) = self.keyed.get_mut(key) {
            return Some(std::mem::replace(existing, callback));
        }

        let owned = key.to_owned();
        self.keyed.insert(owned.clone(), callback);
        self.order.push_back(Entry::Keyed(owned));
        None
    }

    fn pop_front(&mut self) -> Option<Callback> {
        while let Some(entry) = self.order.pop_front() {
            match entry {
                Entry::Callback(callback) => return Some(callback),
                Entry::Keyed(key) => {
                    if let Some(callback) = self.keyed.remove(&key) {
                        return Some(callback);
                    }
                }
            }
        }
        None
    }

    fn take_remaining(&mut self) -> Vec<Callback> {
        let mut remaining = Vec::with_capacity(self.order.len());
        while let Some(callback) = self.pop_front() {
            remaining.push(callback);
        }
        remaining
    }
}

impl Finish {
    pub(super) const fn open() -> Self {
        Self {
            state: AtomicU8::new(EMPTY),
            queue: OnceLock::new(),
        }
    }

    pub(super) const fn unowned() -> Self {
        Self {
            state: AtomicU8::new(UNOWNED),
            queue: OnceLock::new(),
        }
    }

    fn register(&self, key: Option<&str>, callback: Callback) -> std::result::Result<(), Reject> {
        if self.state.load(Ordering::Acquire) != ACTIVE {
            match self
                .state
                .compare_exchange(EMPTY, ACTIVE, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) | Err(ACTIVE) => {}
                Err(CLOSED) => return Err(Reject::Closed),
                Err(UNOWNED) => return Err(Reject::Unowned),
                Err(_) => unreachable!(),
            }
        }

        let queue = self.queue.get_or_init(|| Box::new(Mutex::default()));

        // Drop replaced and rejected callbacks outside the lock, since their `Drop` can register more work...
        let replaced = {
            let mut guard = queue.lock().unwrap_or_else(PoisonError::into_inner);
            if guard.closed {
                return Err(Reject::Closed);
            }

            guard.push(key, callback)
        };
        drop(replaced);

        Ok(())
    }

    /// Marks the queue closed when empty, or returns `true` when registered callbacks need to be
    /// drained with [`drain`](Self::drain).
    pub(super) fn begin_finish(&self) -> bool {
        match self
            .state
            .compare_exchange(EMPTY, CLOSED, Ordering::AcqRel, Ordering::Acquire)
        {
            Ok(_) | Err(CLOSED | UNOWNED) => false,
            Err(ACTIVE) => true,
            Err(_) => unreachable!(),
        }
    }

    /// Closes the queue and drops any unrun callbacks outside the lock.
    pub(super) fn close(&self) {
        if !self.begin_finish() {
            return;
        }

        let queue = self.queue.get_or_init(|| Box::new(Mutex::default()));

        let remaining = {
            let mut guard = queue.lock().unwrap_or_else(PoisonError::into_inner);
            guard.closed = true;
            self.state.store(CLOSED, Ordering::Release);
            guard.take_remaining()
        };
        drop(remaining);
    }

    pub(super) async fn drain(&self, context: &Context) {
        let _close = CloseOnDrop(self);
        let queue = self.queue.get_or_init(|| Box::new(Mutex::default()));

        loop {
            let callback = {
                let mut guard = queue.lock().unwrap_or_else(PoisonError::into_inner);
                if guard.closed {
                    break;
                }
                match guard.pop_front() {
                    Some(callback) => callback,
                    None => {
                        guard.closed = true;
                        self.state.store(CLOSED, Ordering::Release);
                        break;
                    }
                }
            };

            if let Err(error) = panic::catch(callback).await {
                context.report(error);
            }
        }
    }
}

struct CloseOnDrop<'a>(&'a Finish);

impl Drop for CloseOnDrop<'_> {
    fn drop(&mut self) {
        self.0.close();
    }
}

/// Polls a scoped future, then drains any registered finish callbacks without adding an extra
/// `async` state machine copy of `F` on the stack.
pub(super) struct RunWork<F: Future> {
    context: Context,
    stage: Stage<F>,
}

enum Stage<F: Future> {
    Running(F),
    Finishing {
        finish: BoxFuture<'static, ()>,
        output: Option<F::Output>,
    },
    Done,
}

impl<F: Future> RunWork<F> {
    pub(super) fn new(context: Context, scoped: F) -> Self {
        Self {
            context,
            stage: Stage::Running(scoped),
        }
    }
}

impl<F: Future> Future for RunWork<F> {
    type Output = F::Output;

    fn poll(self: Pin<&mut Self>, cx: &mut task::Context<'_>) -> Poll<Self::Output> {
        // SAFETY: `Stage::Running` pins the future until it is dropped in place...
        let this = unsafe { self.get_unchecked_mut() };

        loop {
            match &mut this.stage {
                Stage::Running(fut) => {
                    // SAFETY: `fut` is structurally pinned inside `self`...
                    let output = task::ready!(unsafe { Pin::new_unchecked(fut) }.poll(cx));
                    this.stage = Stage::Done;
                    let Some(finish) = this.context.finish() else {
                        return Poll::Ready(output);
                    };
                    this.stage = Stage::Finishing {
                        finish,
                        output: Some(output),
                    };
                }
                Stage::Finishing { finish, output } => {
                    task::ready!(finish.as_mut().poll(cx));
                    let output = output.take().expect("RunWork polled after Ready");
                    this.stage = Stage::Done;
                    return Poll::Ready(output);
                }
                Stage::Done => panic!("RunWork polled after completion"),
            }
        }
    }
}

impl<F: Future> Drop for RunWork<F> {
    fn drop(&mut self) {
        if !matches!(self.stage, Stage::Done) {
            self.stage = Stage::Done;
            self.context.close_finish();
        }
    }
}

#[cold]
#[track_caller]
fn rejected(helper: &str, reject: Reject) -> ! {
    match reject {
        Reject::Closed => panic!(
            "`{helper}` can't register a callback after its context has already finished; join tasks \
             spawned with `laravel::task::spawn` before returning, or use `laravel::task::background` \
             for work that outlives the handler"
        ),
        Reject::Unowned => panic!(
            "`{helper}` can't be used while booting the application or building a service outside a \
             request, command, job, or `Application::scope`; register callbacks while handling a \
             request, command, job, or background task"
        ),
    }
}

/// Registers work to run when the current request, command, job, scheduled task, background task,
/// streamed response producer, tick, workflow advance, or
/// [`Application::scope`](crate::Application::scope) finishes, even if it returns an error.
///
/// Laravel awaits callbacks in registration order in the same context. It reports callback errors
/// and panics without changing the result or skipping later callbacks. Callbacks registered by
/// earlier callbacks run before the context closes.
///
/// For HTTP requests, callbacks run before the server sends the response, including before a
/// streamed body starts. To defer work without delaying the response, start a
/// [`task::background`](crate::task::background) task from inside the callback. Cancellation can
/// interrupt finish callbacks. Join tasks spawned with [`task::spawn`](crate::task::spawn) before
/// returning from the handler.
///
/// To register at most one pending callback for a logical operation (such as flushing a buffer
/// across many writes in a loop), use [`on_finish_for`].
///
/// ```no_run
/// use laravel::context;
///
/// # async fn cleanup(path: std::path::PathBuf) -> laravel::Result<()> { let _ = path; Ok(()) }
/// fn stage_upload(path: std::path::PathBuf) {
///     context::on_finish(async move || cleanup(path).await);
/// }
/// ```
///
/// # Panics
///
/// Panics outside the application, while booting the application or building a singleton service,
/// or after the current context has already finished.
#[track_caller]
pub fn on_finish<F>(callback: impl FnOnce() -> F + Send + 'static)
where
    F: Future<Output = Result<()>> + Send + 'static,
{
    let context = Context::expect("laravel::context::on_finish()");
    let boxed: Callback = Box::pin(async move { callback().await });
    if let Err(reject) = context.finish_slot().register(None, boxed) {
        rejected("laravel::context::on_finish()", reject);
    }
}

/// Registers work under `key` to run once when the current context finishes, replacing any
/// earlier pending callback registered with the same key.
///
/// Use `on_finish_for` when code that runs many times in one request, command, or job needs to
/// schedule a single flush at the end. Calling `on_finish_for` again with the same key replaces
/// the pending callback in place, keeping its position in registration order. Once that callback
/// begins running, registering `key` again schedules another run before the context closes.
///
/// Aside from deduplication by `key`, `on_finish_for` behaves like [`on_finish`].
///
/// ```no_run
/// use laravel::context;
///
/// # async fn flush_pending() -> laravel::Result<()> { Ok(()) }
/// fn record_change() {
///     context::on_finish_for("bulk-ops", flush_pending);
/// }
/// ```
///
/// # Panics
///
/// Panics outside the application, while booting the application or building a singleton service,
/// or after the current context has already finished.
#[track_caller]
pub fn on_finish_for<F>(key: &str, callback: impl FnOnce() -> F + Send + 'static)
where
    F: Future<Output = Result<()>> + Send + 'static,
{
    let context = Context::expect("laravel::context::on_finish_for()");
    let boxed: Callback = Box::pin(async move { callback().await });
    if let Err(reject) = context.finish_slot().register(Some(key), boxed) {
        rejected("laravel::context::on_finish_for()", reject);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::context::App;

    fn context() -> Context {
        Context::new(App::empty(), None)
    }

    #[tokio::test]
    async fn callbacks_run_in_order_including_ones_registered_while_draining() {
        let log = Arc::new(Mutex::new(Vec::new()));

        context()
            .run_work({
                let log = Arc::clone(&log);
                async move {
                    let first = Arc::clone(&log);
                    on_finish(move || async move {
                        first.lock().unwrap().push("first");
                        let nested = Arc::clone(&first);
                        on_finish(move || async move {
                            nested.lock().unwrap().push("nested");
                            Ok(())
                        });
                        Ok(())
                    });

                    let second = Arc::clone(&log);
                    on_finish(move || async move {
                        second.lock().unwrap().push("second");
                        Ok(())
                    });
                }
            })
            .await;

        assert_eq!(*log.lock().unwrap(), ["first", "second", "nested"]);
    }

    #[tokio::test]
    async fn keyed_callbacks_replace_in_place_and_can_re_register_while_draining() {
        let log = Arc::new(Mutex::new(Vec::new()));

        context()
            .run_work({
                let log = Arc::clone(&log);
                async move {
                    let a1 = Arc::clone(&log);
                    on_finish_for("a", move || async move {
                        a1.lock().unwrap().push("a1");
                        Ok(())
                    });

                    let b = Arc::clone(&log);
                    on_finish(move || async move {
                        b.lock().unwrap().push("b");
                        Ok(())
                    });

                    let a2 = Arc::clone(&log);
                    on_finish_for("a", move || async move {
                        a2.lock().unwrap().push("a2");
                        let a3 = Arc::clone(&a2);
                        on_finish_for("a", move || async move {
                            a3.lock().unwrap().push("a3");
                            Ok(())
                        });
                        Ok(())
                    });
                }
            })
            .await;

        assert_eq!(*log.lock().unwrap(), ["a2", "b", "a3"]);
    }

    #[test]
    fn replacing_a_keyed_callback_drops_the_previous_one_outside_the_lock() {
        use std::sync::mpsc;
        use std::time::Duration;

        struct DropRegisters(mpsc::Sender<()>);

        impl Drop for DropRegisters {
            fn drop(&mut self) {
                on_finish(|| async { Ok(()) });
                self.0.send(()).unwrap();
            }
        }

        let (registered, done) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            let guard = DropRegisters(registered);
            context().sync_scope(|| {
                on_finish_for("k", move || async move {
                    drop(guard);
                    Ok(())
                });
                on_finish_for("k", || async { Ok(()) });
            });
        });

        done.recv_timeout(Duration::from_secs(5))
            .expect("dropping the replaced callback can register another callback");
        worker.join().unwrap();
    }

    #[tokio::test]
    #[should_panic(expected = "already finished")]
    async fn registering_after_finish_panics() {
        let ctx = context();
        ctx.clone().run_work(async {}).await;
        ctx.scope(async {
            on_finish(|| async { Ok(()) });
        })
        .await;
    }

    #[tokio::test]
    #[should_panic(expected = "while booting the application or building a service outside")]
    async fn registering_in_an_unowned_context_panics() {
        Context::unowned(App::empty())
            .scope(async {
                on_finish_for("k", || async { Ok(()) });
            })
            .await;
    }

    #[tokio::test]
    async fn with_own_finish_isolates_a_detached_task_from_its_parent() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let parent = context();
        let child = parent.clone().with_own_finish();

        parent
            .clone()
            .run_work({
                let log = Arc::clone(&log);
                async move {
                    let p = Arc::clone(&log);
                    on_finish(move || async move {
                        p.lock().unwrap().push("parent");
                        Ok(())
                    });
                }
            })
            .await;

        assert_eq!(*log.lock().unwrap(), ["parent"]);

        child
            .run_work({
                let log = Arc::clone(&log);
                async move {
                    let c = Arc::clone(&log);
                    on_finish(move || async move {
                        c.lock().unwrap().push("child");
                        Ok(())
                    });
                }
            })
            .await;

        assert_eq!(*log.lock().unwrap(), ["parent", "child"]);
    }
}
