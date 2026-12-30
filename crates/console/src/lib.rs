//! The console of Laravel for Rust: commands, output, prompts, progress, and signals.
//!
//! This crate is internal. The `laravel-rust` package re-exports all of it, and applications depend
//! on that package. Its library is named `laravel`, as every crate of the framework is, so type
//! names and compiler errors read `laravel::…`.

extern crate self as laravel;

pub mod console;

#[doc(hidden)]
pub use laravel_cache::cache;
#[doc(hidden)]
pub use laravel_cache::rate_limit;
#[doc(hidden)]
pub use laravel_core::*;
