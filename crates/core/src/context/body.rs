use std::pin::Pin;
use std::task::{self, Poll};

use axum_core::body::Body;
use bytes::Bytes;
use futures_util::FutureExt;
use http_body::{Body as HttpBody, Frame, SizeHint};
use tracing::Span;

use super::Context;
use crate::context::Internals;

const CUT_OFF_MESSAGE: &str = "the server stopped before the response was sent";

/// Lazily races work against the application's shutdown deadline without subscribing to the
/// shutdown channel unless the work actually suspends.
#[derive(Default)]
pub struct CutOff(Option<Pin<Box<dyn Future<Output = ()> + Send>>>);

impl std::fmt::Debug for CutOff {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("CutOff").finish_non_exhaustive()
    }
}

impl CutOff {
    /// Whether the shutdown deadline has already been reached.
    pub fn is_ready(&mut self, context: &Context, cx: &mut task::Context<'_>) -> bool {
        context.is_cut_off()
            || self
                .0
                .as_mut()
                .is_some_and(|cut_off| cut_off.as_mut().poll(cx).is_ready())
    }

    /// Subscribes to the shutdown deadline once work has suspended, returning `true` if the
    /// deadline was reached in the meantime.
    pub fn watch(&mut self, context: &Context, cx: &mut task::Context<'_>) -> bool {
        self.0
            .get_or_insert_with(|| Box::pin(context.cutting_off().fuse()))
            .as_mut()
            .poll(cx)
            .is_ready()
    }
}

pub struct InContext {
    body: Body,
    context: Context,
    span: Span,
    cut_off: CutOff,
}

impl std::fmt::Debug for InContext {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("InContext").finish_non_exhaustive()
    }
}

impl InContext {
    pub fn wrap(body: Body, context: Context, span: Span) -> Body {
        if body.is_end_stream() {
            return body;
        }

        Body::new(Self {
            body,
            context,
            span,
            cut_off: CutOff::default(),
        })
    }
}

fn abort_body(body: &mut Body, message: &'static str) -> Poll<Option<Result<Frame<Bytes>, axum_core::Error>>> {
    *body = Body::empty();
    Poll::Ready(Some(Err(axum_core::Error::new(message))))
}

impl HttpBody for InContext {
    type Data = Bytes;
    type Error = axum_core::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut task::Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, axum_core::Error>>> {
        let this = self.get_mut();

        if this.cut_off.is_ready(&this.context, cx) {
            return abort_body(&mut this.body, CUT_OFF_MESSAGE);
        }

        let _entered = (!this.span.is_disabled()).then(|| this.span.enter());
        this.context.clone().sync_scope(|| {
            match crate::errors::panic::catch_unwind_sync(|| Pin::new(&mut this.body).poll_frame(cx)) {
                Ok(Poll::Pending) => {
                    if this.cut_off.watch(&this.context, cx) {
                        abort_body(&mut this.body, CUT_OFF_MESSAGE)
                    } else {
                        Poll::Pending
                    }
                }
                Ok(ready) => ready,
                Err(panicked) => {
                    let result = abort_body(&mut this.body, "the response's body panicked");
                    this.context.report(crate::errors::panic::into_error(&*panicked));
                    result
                }
            }
        })
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}
