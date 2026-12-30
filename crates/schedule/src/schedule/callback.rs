use std::sync::Arc;

use super::Filter;
use crate::Result;
use crate::container::Callback;

/// What a [`Task::when`](super::Task::when) or [`Task::skip`](super::Task::skip) predicate may
/// return: `bool` or `laravel::Result<bool>`.
pub trait FilterResult: sealed::Filter {}

impl FilterResult for bool {}

impl FilterResult for Result<bool> {}

pub(super) fn boxed_filter<H, Args>(filter: H) -> Filter
where
    H: Callback<Args>,
    H::Output: FilterResult,
{
    let filter = Arc::new(filter);
    Box::new(move || {
        let filter = Arc::clone(&filter);
        Box::pin(async move { sealed::Filter::into_result(filter.call().await?) })
    })
}

mod sealed {
    use crate::Result;

    pub trait Filter {
        fn into_result(self) -> Result<bool>;
    }

    impl Filter for bool {
        fn into_result(self) -> Result<bool> {
            Ok(self)
        }
    }

    impl Filter for Result<bool> {
        fn into_result(self) -> Result<bool> {
            self
        }
    }
}
