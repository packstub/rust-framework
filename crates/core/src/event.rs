//! How the crates below the event dispatcher dispatch events to it.
//!
//! The dispatcher depends on jobs and models, so the application installs its entry point
//! in the context. Model events propagate failures. Authentication, queue, and workflow events
//! report them without interrupting the operation that dispatched them.

use std::any::{Any, TypeId, type_name};
use std::future::Future;
use std::panic::Location;
use std::sync::Arc;

use futures_util::future::BoxFuture;

use crate::Result;
use crate::context::{Context, Internals};
use crate::errors::panic;

/// An event with its type erased.
pub type Payload = Arc<dyn Any + Send + Sync>;

/// How to handle listener failures, including those deferred until a transaction commits.
#[derive(Debug, Clone, Copy)]
pub enum Failure {
    Propagate,
    Report,
}

#[cfg(feature = "database")]
impl Failure {
    /// Keep the dispatcher's failure policy when the transaction takes over delivery.
    pub async fn after_commit(self, delivery: impl Future<Output = Result<()>> + Send + 'static) -> Result<()> {
        crate::db::callbacks::after_commit(move || async move {
            match self {
                Self::Propagate => delivery.await,
                Self::Report => {
                    report_errors(delivery).await;
                    Ok(())
                }
            }
        })
        .await
    }
}

/// The dispatcher's entry point for events from lower crates.
#[derive(Debug, Clone, Copy)]
pub struct Dispatch(
    pub fn(TypeId, &'static str, Payload, Failure, &'static Location<'static>) -> BoxFuture<'static, Result<()>>,
);

/// Dispatch an event to the application's listeners, as `laravel::event::dispatch` does.
///
/// # Panics
///
/// The returned future panics when it's polled outside an application's context.
#[track_caller]
pub fn dispatch<E: Send + Sync + 'static>(event: E) -> impl Future<Output = Result<()>> + Send + 'static {
    dispatch_with(event, Failure::Propagate)
}

/// Dispatch a framework event and report listener errors and panics.
#[track_caller]
pub fn emit<E: Send + Sync + 'static>(event: E) -> impl Future<Output = ()> + Send + 'static {
    report_errors(dispatch_with(event, Failure::Report))
}

async fn report_errors(delivery: impl Future<Output = Result<()>>) {
    if let Err(error) = panic::catch(delivery).await {
        crate::error::report_from_framework(error);
    }
}

#[track_caller]
fn dispatch_with<E: Send + Sync + 'static>(
    event: E,
    failure: Failure,
) -> impl Future<Output = Result<()>> + Send + 'static {
    let caller = Location::caller();

    async move {
        let dispatch = Context::expect_for("laravel::event::dispatch()", caller)
            .part::<Dispatch>()
            .0;

        dispatch(TypeId::of::<E>(), type_name::<E>(), Arc::new(event), failure, caller).await
    }
}
