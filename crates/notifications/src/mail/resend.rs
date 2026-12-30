//! Options that only the Resend transport reads: hosted templates and topics.
//!
//! ```
//! use laravel::mail::{Message, resend};
//!
//! let welcome = Message::new()
//!     .subject("Welcome to Acme")
//!     .with(resend::Template::new("welcome").variable("CTA_LINK", "https://acme.test/start"));
//!
//! let changelog = Message::new()
//!     .subject("What's new")
//!     .html("<p>...</p>")
//!     .with(resend::Topic::new("product-updates"));
//! ```
//!
//! Other transports ignore these options.

use std::sync::LazyLock;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use super::{Email, SentMessage, Transport, TransportOption};
use crate::config::mail::Resend;
use crate::http::client::{self, Client};
use crate::queue::delivery::Rejection;
use crate::{Error, Result};

/// A published Resend template that supplies the email's body, with its variables.
///
/// If the message also sets an HTML or text body, the send fails. Resend uses the template's
/// subject and reply-to address unless the message sets them. The sender is always the message's
/// `from` or `MAIL_FROM_ADDRESS`, never the template's sender.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Template {
    id: String,
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    variables: Map<String, Value>,
}

impl Template {
    /// Use the template with this ID or alias.
    pub fn new(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            variables: Map::new(),
        }
    }

    /// Set a template variable to a string or a number.
    #[must_use]
    pub fn variable(mut self, key: impl Into<String>, value: impl Into<Value>) -> Self {
        self.variables.insert(key.into(), value.into());
        self
    }
}

impl TransportOption for Template {
    const NAME: &'static str = "resend.template";
}

/// The Resend topic the email belongs to.
///
/// Resend sends the email only to contacts who haven't opted out of the topic.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Topic {
    id: String,
}

impl Topic {
    /// Use the topic with this ID.
    pub fn new(id: impl Into<String>) -> Self {
        Self { id: id.into() }
    }
}

impl TransportOption for Topic {
    const NAME: &'static str = "resend.topic";
}

static CLIENT: LazyLock<Client> = LazyLock::new(Client::for_provider);

/// Sends email with Resend's `POST /emails`.
pub(super) struct ResendTransport {
    settings: Resend,
}

impl ResendTransport {
    pub(super) const fn new(settings: Resend) -> Self {
        Self { settings }
    }
}

impl Transport for ResendTransport {
    async fn send(&self, email: &Email) -> Result<SentMessage> {
        if self.settings.key.is_empty() {
            return Err(crate::error::fail(
                "the Resend mailer has no API key; set `RESEND_API_KEY`",
            ));
        }
        let body = payload(email).await?;

        let response = CLIENT
            .post(format!("{}/emails", self.settings.endpoint.trim_end_matches('/')))
            .token(&self.settings.key)
            .header("Idempotency-Key", email.id())
            .json(body)
            .timeout(self.settings.timeout)
            .send()
            .await
            .map_err(|error| {
                use crate::error::ErrorInternals as _;

                Error::wrap(error, "couldn't send the email to Resend")
            })?;
        if !response.successful() {
            return Err(rejection(response));
        }

        #[derive(Deserialize)]
        struct Created {
            id: String,
        }
        let created: Created = response.json()?;

        Ok(SentMessage::new(created.id))
    }
}

async fn payload(email: &Email) -> Result<Value> {
    let addresses = |addresses: &[super::Address]| addresses.iter().map(ToString::to_string).collect::<Vec<_>>();
    let mut body = json!({
        "from": email.from().to_string(),
        "to": addresses(email.to()),
    });

    for (field, list) in [("cc", email.cc()), ("bcc", email.bcc()), ("reply_to", email.reply_to())] {
        if !list.is_empty() {
            body[field] = addresses(list).into();
        }
    }

    if !email.subject().is_empty() {
        body["subject"] = email.subject().into();
    }
    if let Some(html) = email.html() {
        body["html"] = html.into();
    }
    if let Some(text) = email.text() {
        body["text"] = text.into();
    }

    if !email.headers().is_empty() {
        body["headers"] = email.headers().iter().cloned().collect();
    }
    if !email.tags().is_empty() {
        body["tags"] = email
            .tags()
            .iter()
            .map(|(name, value)| json!({ "name": name, "value": value }))
            .collect();
    }

    if !email.attachments().is_empty() {
        let mut attachments = Vec::with_capacity(email.attachments().len());
        for attachment in email.attachments() {
            let mut entry = json!({
                "filename": attachment.file_name(),
                "content_type": attachment.mime_type(),
            });
            match attachment.url() {
                Some(url) => entry["path"] = url.into(),
                None => entry["content"] = STANDARD.encode(attachment.bytes().await?).into(),
            }
            if let Some(content_id) = attachment.content_id() {
                entry["content_id"] = content_id.into();
            }
            attachments.push(entry);
        }
        body["attachments"] = attachments.into();
    }

    if let Some(template) = email.option::<Template>()? {
        if email.html().is_some() || email.text().is_some() {
            return Err(crate::error::fail(
                "a Resend template supplies the email's body, so the message can't set `html` or `text`",
            ));
        }
        body["template"] = serde_json::to_value(template)?;
    }
    if let Some(topic) = email.option::<Topic>()? {
        body["topic_id"] = topic.id.into();
    }

    Ok(body)
}

/// Resend's error, with the response as its source so a queued email can tell a rejection from
/// an outage.
fn rejection(response: client::Response) -> Error {
    let message = response
        .json::<Value>()
        .ok()
        .and_then(|body| body.get("message").and_then(Value::as_str).map(str::to_owned))
        .unwrap_or_else(|| response.text().into_owned());

    Error::new(500, Rejection::new("Resend", "email", response, message))
}
