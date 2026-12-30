//! The Slack channel's delivery.

use super::Slack;
use crate::Result;
use crate::slack::{Message, Route, channel};

#[laravel_rust_queue_macros::notification_channel(name = "laravel.slack.deliver.v1")]
impl Slack {
    async fn send(route: Route, message: Message) -> Result<()> {
        channel::send(route, message).await
    }

    fn check(message: &Message) -> Result<()> {
        message.check()
    }
}
