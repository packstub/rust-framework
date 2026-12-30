use std::fmt;
use std::sync::LazyLock;

use serde::{Deserialize, Serialize};

use super::Message;
use crate::http::client::{self, Client};
use crate::queue::Refused;
use crate::{Error, Result};

pub(super) static CLIENT: LazyLock<Client> = LazyLock::new(Client::for_provider);

/// Where a notifiable receives Slack messages.
///
/// A route is either a channel that a bot token posts to or an incoming webhook.
///
/// ```
/// use laravel::slack::Route;
///
/// let ops = Route::channel("C0123ABCDEF");
/// let installed = Route::channel("C0123ABCDEF").token("xoxb-their-workspace");
/// let webhook = Route::webhook("https://hooks.slack.com/services/T0/B0/XXXX");
/// let parsed: Route = "https://hooks.slack.com/services/T0/B0/XXXX".into();
/// ```
///
/// A string that starts with `https://` converts into a webhook, and any other string converts
/// into a channel. Debug output never includes the token or the webhook's URL.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Route(Destination);

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Destination {
    Channel { channel: String, token: Option<String> },
    Webhook { url: String },
}

impl Route {
    /// Post to this channel with `chat.postMessage`.
    ///
    /// The channel may be a channel ID, as in `C0123ABCDEF`, a user ID for a direct message from
    /// the app, or a name, as in `#ops`. Slack recommends IDs, because an ID still works after the
    /// channel is renamed.
    pub fn channel(channel: impl Into<String>) -> Self {
        Self(Destination::Channel {
            channel: channel.into(),
            token: None,
        })
    }

    /// Post to this incoming webhook URL.
    ///
    /// The webhook posts to the channel that was chosen when the webhook was created.
    pub fn webhook(url: impl Into<String>) -> Self {
        Self(Destination::Webhook { url: url.into() })
    }

    /// Post with this bot token instead of `SLACK_BOT_TOKEN`, such as the token of a workspace
    /// that installed your app.
    ///
    /// A webhook needs no token, so this method leaves a webhook route unchanged.
    #[must_use]
    pub fn token(mut self, token: impl Into<String>) -> Self {
        if let Destination::Channel { token: current, .. } = &mut self.0 {
            *current = Some(token.into());
        }
        self
    }
}

impl From<&str> for Route {
    fn from(route: &str) -> Self {
        route.to_owned().into()
    }
}

impl From<String> for Route {
    fn from(route: String) -> Self {
        if route.starts_with("https://") {
            Self::webhook(route)
        } else {
            Self::channel(route)
        }
    }
}

impl fmt::Debug for Route {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0 {
            Destination::Channel { channel, token } => f
                .debug_struct("Route")
                .field("channel", channel)
                .field("token", &token.as_ref().map(|_| "[redacted]"))
                .finish(),
            Destination::Webhook { .. } => f.debug_struct("Route").field("webhook", &"[redacted]").finish(),
        }
    }
}

/// Send the message to the route: post it as the bot, or to the webhook.
pub(crate) async fn send(route: Route, message: Message) -> Result<()> {
    match route.0 {
        Destination::Channel { channel, token } => post_message(channel, token, &message).await,
        Destination::Webhook { url } => post_webhook(&url, &message).await,
    }
}

async fn post_message(channel: String, token: Option<String>, message: &Message) -> Result<()> {
    let config = crate::config();
    let token = token.as_ref().or(config.slack.bot_token.as_ref()).ok_or_else(|| {
        crate::error::fail("the Slack route has no bot token; set `SLACK_BOT_TOKEN` or give the route a token")
    })?;
    let mut body = message.to_json();
    body.insert("channel".into(), channel.into());

    let response = CLIENT
        .post("https://slack.com/api/chat.postMessage")
        .token(token)
        .json(body)
        .timeout(config.slack.timeout)
        .send()
        .await
        .map_err(|error| failed(error, "couldn't send the message to Slack"))?;
    if !response.successful() {
        let reason = format!("Slack refused the message with HTTP {}", response.status().as_u16());
        return Err(failed(client::Error::Status(Box::new(response)), reason));
    }

    #[derive(Deserialize)]
    struct Reply {
        ok: bool,
        error: Option<String>,
    }
    let reply: Reply = response.json()?;
    match reply.error.filter(|_| !reply.ok) {
        None => Ok(()),
        Some(error) if transient(&error) => {
            Err(crate::error::fail(format!("Slack couldn't post the message: {error}")))
        }
        Some(error) => Err(Error::new(
            500,
            Refused::new(format!("Slack refused the message: {error}")),
        )),
    }
}

/// Post to a webhook, whose URL is its secret, so no error holds the HTTP client's error, which
/// names the URL.
async fn post_webhook(url: &str, message: &Message) -> Result<()> {
    let response = CLIENT
        .post(url)
        .redact_url()
        .json(message.to_json())
        .timeout(crate::config().slack.timeout)
        .send()
        .await
        .map_err(|_| crate::error::fail("couldn't send the message to Slack's webhook: no response arrived"))?;
    if response.successful() {
        return Ok(());
    }

    let status = response.status().as_u16();
    let reason = format!(
        "Slack's webhook refused the message with HTTP {status}: {}",
        response.text()
    );
    Err(if crate::http::client::is_permanent_status(status) {
        Error::new(500, Refused::new(reason))
    } else {
        crate::error::fail(reason)
    })
}

/// The error, with the HTTP client's error as its source so a queued delivery can tell a
/// refusal from an outage.
#[track_caller]
pub(super) fn failed(error: client::Error, reason: impl fmt::Display + Send + Sync + 'static) -> Error {
    use crate::error::ErrorInternals as _;

    Error::wrap(error, reason)
}

/// Whether Slack's `ok: false` error can go away on its own, so a queued delivery retries it.
fn transient(error: &str) -> bool {
    matches!(
        error,
        "ratelimited" | "rate_limited" | "internal_error" | "fatal_error" | "service_unavailable" | "request_timeout"
    )
}
