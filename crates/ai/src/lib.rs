//! Part of Laravel for Rust: AI agents, text generation, tools, streaming, and providers.
//!
//! This crate is internal. The `laravel-rust` package re-exports all of it behind the `ai`
//! feature, and applications depend on that package. Its library is named `laravel`, as every
//! crate of the framework is, so type names and compiler errors read `laravel::…`.

extern crate self as laravel;

pub mod ai;

#[doc(hidden)]
pub use laravel_cache::cache;
#[doc(hidden)]
pub use laravel_cache::rate_limit;
#[doc(hidden)]
pub use laravel_core::*;
#[doc(hidden)]
pub use laravel_database::crypt;
#[cfg(feature = "database")]
#[doc(hidden)]
pub use laravel_database::db;
#[cfg(feature = "database")]
#[doc(hidden)]
pub use laravel_database::model;
#[doc(hidden)]
pub use laravel_database::pagination;
#[doc(hidden)]
pub use laravel_events::broadcast;
#[doc(hidden)]
pub use laravel_events::event;
#[doc(hidden)]
pub use laravel_http::auth;
#[doc(hidden)]
pub use laravel_http::cookie;
#[doc(hidden)]
pub use laravel_http::errors;
#[doc(hidden)]
pub use laravel_http::head;
#[doc(hidden)]
pub use laravel_http::http;
#[cfg(feature = "inertia")]
#[doc(hidden)]
pub use laravel_http::inertia;
#[doc(hidden)]
pub use laravel_http::routing;
#[doc(hidden)]
pub use laravel_http::session;
#[doc(hidden)]
pub use laravel_http::storage;
#[doc(hidden)]
pub use laravel_http::url;
#[doc(hidden)]
pub use laravel_http::validation;
#[doc(hidden)]
pub use laravel_http::view;
