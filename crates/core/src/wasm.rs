//! Helpers for running on wasm32 (Cloudflare Workers through workers-rs).
//!
//! A Worker isolate runs one thread, so values from the JavaScript side (`fetch` responses,
//! promises), which are not `Send`, never actually cross threads there. The framework asks for
//! `Send` futures and streams everywhere; on wasm32 these wrappers assert it. On every other
//! target they do nothing.

use std::future::Future;
#[cfg(target_arch = "wasm32")]
use std::pin::Pin;
#[cfg(target_arch = "wasm32")]
use std::task::{Context, Poll};

/// A value asserted to be `Send` and `Sync`, sound only on single-threaded wasm32.
#[cfg(target_arch = "wasm32")]
pub struct AssertSend<T>(pub T);

#[cfg(target_arch = "wasm32")]
// SAFETY: wasm32-unknown-unknown in a Worker has exactly one thread.
unsafe impl<T> Send for AssertSend<T> {}
#[cfg(target_arch = "wasm32")]
// SAFETY: as above.
unsafe impl<T> Sync for AssertSend<T> {}

#[cfg(target_arch = "wasm32")]
impl<F: Future> Future for AssertSend<F> {
    type Output = F::Output;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<F::Output> {
        // SAFETY: structural pinning of the only field.
        unsafe { self.map_unchecked_mut(|this| &mut this.0) }.poll(cx)
    }
}

#[cfg(target_arch = "wasm32")]
impl<S: futures_util::Stream> futures_util::Stream for AssertSend<S> {
    type Item = S::Item;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<S::Item>> {
        // SAFETY: structural pinning of the only field.
        unsafe { self.map_unchecked_mut(|this| &mut this.0) }.poll_next(cx)
    }
}

/// The future itself on native targets; on wasm32, the future asserted to be `Send`.
#[cfg(not(target_arch = "wasm32"))]
pub fn assert_send<F: Future + Send>(future: F) -> F {
    future
}

/// The future itself on native targets; on wasm32, the future asserted to be `Send`.
#[cfg(target_arch = "wasm32")]
pub fn assert_send<F: Future>(future: F) -> AssertSend<F> {
    AssertSend(future)
}

/// The client's address for a request, as axum's `ConnectInfo` holds it on native targets (axum
/// builds that extractor only with its server, which wasm32 doesn't have). The Worker's fetch
/// handler inserts it from the `CF-Connecting-IP` header.
#[cfg(target_arch = "wasm32")]
#[derive(Clone, Copy, Debug)]
pub struct ConnectInfo<T>(pub T);

/// The stream itself on native targets; on wasm32, the stream asserted to be `Send`.
#[cfg(not(target_arch = "wasm32"))]
pub fn assert_send_stream<S: futures_util::Stream + Send>(stream: S) -> S {
    stream
}

/// The stream itself on native targets; on wasm32, the stream asserted to be `Send`.
#[cfg(target_arch = "wasm32")]
pub fn assert_send_stream<S: futures_util::Stream>(stream: S) -> AssertSend<S> {
    AssertSend(stream)
}

/// The current time. `std::time::SystemTime::now` panics on wasm32-unknown-unknown, so there it
/// comes from JavaScript's `Date.now()`, which a Worker advances at each I/O.
#[cfg(not(target_arch = "wasm32"))]
pub fn system_time() -> std::time::SystemTime {
    std::time::SystemTime::now()
}

/// The current time. `std::time::SystemTime::now` panics on wasm32-unknown-unknown, so there it
/// comes from JavaScript's `Date.now()`, which a Worker advances at each I/O.
#[cfg(target_arch = "wasm32")]
pub fn system_time() -> std::time::SystemTime {
    let millis = js_sys::Date::now();
    std::time::UNIX_EPOCH + std::time::Duration::from_secs_f64(millis / 1000.0)
}

/// A monotonic clock reading: `std::time::Instant` on native targets, and on wasm32, where
/// `std::time::Instant::now` panics, `web-time`'s, read from JavaScript's `performance.now()`.
#[cfg(not(target_arch = "wasm32"))]
pub use std::time::Instant;
/// A monotonic clock reading: `std::time::Instant` on native targets, and on wasm32, where
/// `std::time::Instant::now` panics, `web-time`'s, read from JavaScript's `performance.now()`.
#[cfg(target_arch = "wasm32")]
pub use web_time::Instant;
