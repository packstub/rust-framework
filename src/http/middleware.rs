//! The framework's own middleware, for the checks most applications need on every request.
//!
//! This module holds the defaults that [`MiddlewareConfig`](super::MiddlewareConfig) installs,
//! such as [`TrustHosts`], [`TrimStrings`], and [`PreventRequestForgery`]. It also holds
//! middleware you attach yourself, such as [`Throttle`], [`ValidateSignature`], and
//! [`CacheHeaders`], and the limits [`LimitBody`], [`LimitUploads`], and [`Timeout`]. To write
//! your own middleware, use the [`Middleware`](super::Middleware) trait or the
//! [`#[middleware]`](macro@super::middleware) attribute in [`laravel::http`](super). To learn more,
//! check out the
//! [middleware guide](https://github.com/laravel/rust-framework/blob/0.x/docs/middleware.md).

#[cfg(feature = "database")]
mod prevent_stale_database_reads;

#[cfg(feature = "database")]
pub use self::prevent_stale_database_reads::PreventStaleDatabaseReads;
pub(crate) use laravel_http::http::middleware::TrustProxies;
#[doc(inline)]
pub use laravel_http::http::middleware::{
    CacheHeaders, ConvertEmptyStringsToNull, HandleCors, InvalidProxy, LimitBody, LimitUploads, SecurityHeaders,
    SpoofMethods, Throttle, TimedOut, Timeout, TrimStrings, TrustHosts,
};
#[doc(inline)]
pub use laravel_http::routing::{ValidateSignature, ValidateSignatureIgnoring};
#[doc(inline)]
pub use laravel_http::session::{PreventRequestForgery, TokenMismatch};
