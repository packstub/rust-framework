//! The parts of error handling that the core needs: panics as errors, and reporting.

pub mod cloud;
pub mod panic;
pub mod report;

pub use laravel_rust_macros::Status;

pub use self::report::__Status;

/// Return the client-facing message for `error`, using the same rules as Laravel's default JSON
/// error responses.
///
/// For a client error (`4xx`), this strips developer [context](crate::Error::context) and returns
/// the message of the error that chose the status, or the `abort` message. For a server failure
/// (`5xx`), this returns `"Server Error"` outside debug mode unless
/// [`abort_with`](crate::abort_with) raised the error, and returns the full error message when
/// `APP_DEBUG` is on.
///
/// ```
/// # use laravel::Application;
/// # use laravel::config::Env;
/// # use laravel::errors;
/// # async fn example() {
/// let app = Application::configure()
///     .replace_env(Env::from_iter([("APP_DEBUG", "false")]))
///     .create();
///
/// app.scope(async || {
///     let not_found = laravel::abort(404).context("loading invoice 42");
///     assert_eq!(errors::public_message(&not_found), "Not Found");
///
///     let failure = laravel::Error::from(std::io::Error::other("the disk is full"));
///     assert_eq!(errors::public_message(&failure), "Server Error");
/// }).await;
/// # }
/// ```
///
/// # Panics
///
/// Panics outside an application context.
#[track_caller]
#[must_use]
pub fn public_message(error: &crate::error::Error) -> String {
    use crate::context::Internals as _;

    let context = crate::context::Context::expect("laravel::errors::public_message()");
    context.reporter().public_message(error, context.config().app.debug)
}
