use std::any::Any;
use std::cell::{Cell, RefCell};
use std::fmt;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::sync::{Arc, Once};
use std::task::{self, Poll};

use crate::error::{Error, Result, Trace};

/// This file's path as compiled, for trimming panic-hook capture frames from stack traces.
pub(crate) const FILE: &str = file!();

thread_local! {
    /// The latest panic on this thread: where it happened, its message, and its backtrace.
    /// Catching a panic hands over its message but not its location or backtrace, which only the
    /// panic hook sees.
    static LATEST: RefCell<Option<Panicked>> = const { RefCell::new(None) };

    /// Whether this thread is running code whose panics the framework catches and reports.
    static QUIET: Cell<bool> = const { Cell::new(false) };
}

struct Panicked {
    location: PanicLocation,
    message: Option<String>,
    trace: Option<Arc<Trace>>,
}

pub fn capture_locations() {
    static INSTALLED: Once = Once::new();

    INSTALLED.call_once(|| {
        let previous = std::panic::take_hook();

        std::panic::set_hook(Box::new(move |info| {
            if let Some(location) = info.location() {
                let panicked = Panicked {
                    location: PanicLocation {
                        file: location.file().to_owned(),
                        line: location.line(),
                        column: location.column(),
                    },
                    message: info.payload_as_str().map(str::to_owned),
                    trace: crate::error::wants_trace().then(Trace::capture),
                };
                LATEST.with(|latest| *latest.borrow_mut() = Some(panicked));
            }
            // A caught panic is reported as an error, which says where it happened and keeps its backtrace...
            if !QUIET.get() {
                previous(info);
            }
        }));
    });
}

/// Runs `function` with this thread's panic hook quiet, since the caller catches and reports any
/// panic. The hook is process-wide, but only this thread goes quiet, so a panic on another thread
/// in the meantime is still printed.
fn quietly<R>(function: impl FnOnce() -> R) -> R {
    struct Restore(bool);

    impl Drop for Restore {
        fn drop(&mut self) {
            QUIET.set(self.0);
        }
    }

    let _restore = Restore(QUIET.replace(true));
    function()
}

/// Runs `function`, catching a panic without printing it, for a caller that reports the panic.
pub fn catch_unwind_sync<R>(function: impl FnOnce() -> R) -> std::thread::Result<R> {
    capture_locations();

    quietly(|| std::panic::catch_unwind(AssertUnwindSafe(function)))
}

struct CatchUnwind<F>(F);

impl<F: Future> Future for CatchUnwind<F> {
    type Output = std::thread::Result<F::Output>;

    fn poll(self: Pin<&mut Self>, cx: &mut task::Context<'_>) -> Poll<Self::Output> {
        // SAFETY: `self.0` is structurally pinned and never moved out.
        let future = unsafe { self.map_unchecked_mut(|this| &mut this.0) };
        quietly(|| std::panic::catch_unwind(AssertUnwindSafe(|| future.poll(cx))))
            .map_or_else(|panic| Poll::Ready(Err(panic)), |poll| poll.map(Ok))
    }
}

struct Catch<F>(CatchUnwind<F>);

impl<T, F: Future<Output = Result<T>>> Future for Catch<F> {
    type Output = Result<T>;

    fn poll(self: Pin<&mut Self>, cx: &mut task::Context<'_>) -> Poll<Self::Output> {
        // SAFETY: `self.0` is structurally pinned and never moved out.
        let future = unsafe { self.map_unchecked_mut(|this| &mut this.0) };
        future
            .poll(cx)
            .map(|result| result.unwrap_or_else(|panic| Err(into_error(&*panic))))
    }
}

/// Runs `future`, catching a panic without printing it, for a caller that reports the panic.
///
/// The future may move between threads, so each poll goes quiet on the thread that polls it.
pub fn catch_unwind<F: Future>(future: F) -> impl Future<Output = std::thread::Result<F::Output>> {
    capture_locations();

    CatchUnwind(future)
}

/// Runs `fallible`, which reports a failure by panicking, and returns the panic's message.
///
/// The panic isn't printed, because the caller reports the message.
pub fn catch_quietly(fallible: impl FnOnce()) -> Result<(), String> {
    catch_unwind_sync(fallible).map_err(|panic| message(&*panic).unwrap_or("it panicked").to_owned())
}

pub(crate) fn message(panic: &(dyn Any + Send)) -> Option<&str> {
    panic
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| panic.downcast_ref::<&str>().copied())
}

/// Runs `future`, turning a panic into an error that points to where it panicked.
pub fn catch<T>(future: impl Future<Output = Result<T>>) -> impl Future<Output = Result<T>> {
    capture_locations();

    Catch(CatchUnwind(future))
}

pub fn into_error(panic: &(dyn Any + Send)) -> Error {
    let message = message(panic);

    // Match messages to avoid taking a stale location when resume_unwind bypasses the panic hook...
    let latest = LATEST
        .with(|latest| latest.borrow_mut().take())
        .filter(|latest| latest.message.as_deref() == message);
    let (location, trace) = latest.map_or((None, None), |latest| (Some(latest.location), latest.trace));

    let panic = Panic {
        message: message.unwrap_or("it panicked").to_owned(),
        location,
    };

    Error::from_panic(panic, trace)
}

#[derive(Debug)]
pub struct Panic {
    message: String,
    location: Option<PanicLocation>,
}

impl Panic {
    pub const fn location(&self) -> Option<&PanicLocation> {
        self.location.as_ref()
    }
}

impl fmt::Display for Panic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.location {
            Some(location) => write!(f, "panic at {location}: {}", self.message),
            None => write!(f, "panic: {}", self.message),
        }
    }
}

impl std::error::Error for Panic {}

#[derive(Debug)]
pub struct PanicLocation {
    pub file: String,
    pub line: u32,
    pub column: u32,
}

impl fmt::Display for PanicLocation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}:{}:{}",
            crate::error::source_path(&self.file),
            self.line,
            self.column
        )
    }
}

#[cfg(test)]
mod tests {
    use std::panic::{self, AssertUnwindSafe};

    use super::*;

    #[test]
    fn a_panic_that_skipped_the_hook_has_no_location() {
        capture_locations();

        let _ = panic::catch_unwind(|| panic!("the first"));
        let resumed =
            panic::catch_unwind(AssertUnwindSafe(|| panic::resume_unwind(Box::new("the second")))).unwrap_err();

        assert_eq!(into_error(&*resumed).to_string(), "panic: the second");
    }

    #[test]
    fn only_the_catching_thread_is_quiet_and_only_while_it_catches() {
        const CHILD: &str = "LARAVEL_TEST_QUIET_PANIC";

        if std::env::var_os(CHILD).is_some() {
            let caught = catch_quietly(|| {
                let _ = std::thread::spawn(|| panic!("on another thread")).join();
                panic!("while catching");
            });
            assert_eq!(caught, Err("while catching".to_owned()));
            let caught = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap()
                .block_on(catch(async {
                    tokio::task::yield_now().await;
                    if CHILD.is_empty() {
                        return Ok(());
                    }
                    panic!("while catching a future")
                }));
            let error = caught.unwrap_err().to_string();
            assert!(error.starts_with(&format!("panic at {}:", file!())), "{error}");
            assert!(error.ends_with(": while catching a future"), "{error}");

            let _ = panic::catch_unwind(|| panic!("after catching"));
            return;
        }

        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "errors::panic::tests::only_the_catching_thread_is_quiet_and_only_while_it_catches",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();

        assert!(output.status.success(), "{output:?}");
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(stderr.contains("on another thread"), "{stderr}");
        assert!(!stderr.contains("while catching"), "{stderr}");
        assert!(stderr.contains("after catching"), "{stderr}");
    }
}
