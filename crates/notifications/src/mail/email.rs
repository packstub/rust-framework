use std::borrow::Cow;
use std::collections::BTreeMap;

use mail_builder::MessageBuilder;
use mail_builder::headers::address::Address as MimeAddress;
use mail_builder::headers::date::Date;
use mail_builder::headers::message_id::MessageId;
use mail_builder::headers::text::Text;
use mail_builder::mime::{BodyPart, MimePart};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{Address, Attachment};
use crate::http::{IntoResponse, Response};
use crate::{Error, Result};

/// A rendered and checked email, which transports send and [`fake`](super::fake) records.
///
/// Laravel makes an `Email` from a [`Message`](super::Message) when the email is sent or
/// queued. Its addresses are valid, and its subject, names, and headers have no line breaks, so a
/// transport sends it without repeating those checks. A transport can't change it.
#[derive(Debug, Clone)]
pub struct Email {
    pub(super) id: String,
    pub(super) from: Address,
    pub(super) reply_to: Vec<Address>,
    pub(super) to: Vec<Address>,
    pub(super) cc: Vec<Address>,
    pub(super) bcc: Vec<Address>,
    pub(super) subject: String,
    pub(super) html: Option<String>,
    pub(super) text: Option<String>,
    pub(super) attachments: Vec<Attachment>,
    pub(super) headers: Vec<(String, String)>,
    pub(super) tags: Vec<(String, String)>,
    pub(super) options: BTreeMap<String, Value>,
}

/// How a queued delivery job stores an email, kept private so the format isn't public API and
/// nothing outside rendering can build an `Email`.
#[derive(Serialize, Deserialize)]
#[serde(remote = "Email")]
struct Wire {
    id: String,
    from: Address,
    reply_to: Vec<Address>,
    to: Vec<Address>,
    cc: Vec<Address>,
    bcc: Vec<Address>,
    subject: String,
    html: Option<String>,
    text: Option<String>,
    #[serde(with = "super::attachment::list")]
    attachments: Vec<Attachment>,
    headers: Vec<(String, String)>,
    tags: Vec<(String, String)>,
    options: BTreeMap<String, Value>,
}

impl Email {
    /// Encrypt the email with the application key, for a queued delivery job.
    pub(super) fn encrypt(&self) -> Result<String> {
        #[derive(Serialize)]
        struct Sealed<'a>(#[serde(serialize_with = "Wire::serialize")] &'a Email);

        crate::crypt::encrypt(Sealed(self))
    }

    /// Decrypt an email that [`encrypt`](Self::encrypt) sealed, using the current key or a previous key.
    pub(super) fn decrypt(payload: &str) -> Result<Self> {
        #[derive(Deserialize)]
        struct Sealed(#[serde(with = "Wire")] Email);

        crate::crypt::decrypt::<Sealed>(payload).map(|sealed| sealed.0)
    }

    /// The email's ID, a time-ordered UUID that stays the same across a queued email's retries.
    /// Transports can send it as an idempotency key.
    #[must_use]
    pub fn id(&self) -> &str {
        &self.id
    }

    /// The email's sender.
    #[must_use]
    pub const fn from(&self) -> &Address {
        &self.from
    }

    /// The addresses that receive replies to the email.
    #[must_use]
    pub fn reply_to(&self) -> &[Address] {
        &self.reply_to
    }

    /// The recipients in the `To` header.
    #[must_use]
    pub fn to(&self) -> &[Address] {
        &self.to
    }

    /// The recipients in the `Cc` header.
    #[must_use]
    pub fn cc(&self) -> &[Address] {
        &self.cc
    }

    /// The blind carbon copy recipients.
    #[must_use]
    pub fn bcc(&self) -> &[Address] {
        &self.bcc
    }

    /// The subject, or an empty string when the message set none.
    #[must_use]
    pub fn subject(&self) -> &str {
        &self.subject
    }

    /// The rendered HTML body, if the message has one.
    #[must_use]
    pub fn html(&self) -> Option<&str> {
        self.html.as_deref()
    }

    /// The plain text body, if the message has one or generates one from its view.
    #[must_use]
    pub fn text(&self) -> Option<&str> {
        self.text.as_deref()
    }

    /// The attachments and inline images, in the order the message added them.
    #[must_use]
    pub fn attachments(&self) -> &[Attachment] {
        &self.attachments
    }

    /// The custom headers, as names and values.
    #[must_use]
    pub fn headers(&self) -> &[(String, String)] {
        &self.headers
    }

    /// The tags, as names and values.
    #[must_use]
    pub fn tags(&self) -> &[(String, String)] {
        &self.tags
    }

    /// The option of type `T` that the message added with [`Message::with`](super::Message::with),
    /// or `None` when it added none.
    ///
    /// # Errors
    ///
    /// Fails when the stored option doesn't deserialize as `T`.
    pub fn option<T: TransportOption>(&self) -> Result<Option<T>> {
        let Some(value) = self.options.get(T::NAME) else {
            return Ok(None);
        };

        T::deserialize(value).map(Some).map_err(|error| {
            Error::new(500, error).context(format!("couldn't read the transport option `{}`", T::NAME))
        })
    }

    /// Whether this address is one of the `To` recipients, ignoring case.
    ///
    /// An internationalized domain matches in either form, so `bücher.de` also matches
    /// `xn--bcher-kva.de`.
    #[must_use]
    pub fn has_to(&self, email: &str) -> bool {
        contains(&self.to, email)
    }

    /// Whether this address is one of the `Cc` recipients, ignoring case.
    ///
    /// An internationalized domain matches in either form, so `bücher.de` also matches
    /// `xn--bcher-kva.de`.
    #[must_use]
    pub fn has_cc(&self, email: &str) -> bool {
        contains(&self.cc, email)
    }

    /// Whether this address is one of the blind carbon copy recipients, ignoring case.
    ///
    /// An internationalized domain matches in either form, so `bücher.de` also matches
    /// `xn--bcher-kva.de`.
    #[must_use]
    pub fn has_bcc(&self, email: &str) -> bool {
        contains(&self.bcc, email)
    }

    pub(super) fn recipient_count(&self) -> i64 {
        i64::try_from(self.to.len() + self.cc.len() + self.bcc.len()).unwrap_or(i64::MAX)
    }

    /// The email as an RFC 5322 message, for transports that send raw MIME, such as SMTP.
    ///
    /// The message has no `Bcc` header, so pass [`bcc`](Self::bcc) to the transport's envelope.
    /// Inline images go in a `multipart/related` part with the HTML. When the email has no HTML,
    /// they become ordinary attachments. The HTTP client downloads URL attachments, and their
    /// size counts toward the 25 MiB limit for all of the email's attachments together. The
    /// `Message-ID` is the email's ID at the sender's domain, so it stays the same across retries.
    ///
    /// # Errors
    ///
    /// Fails when an attachment can't be read or downloaded, or the attachments together are
    /// larger than 25 MiB.
    pub async fn to_mime(&self) -> Result<Vec<u8>> {
        let mut attachments = Vec::with_capacity(self.attachments.len());
        let mut remaining = super::attachment::LIMIT;
        for attachment in &self.attachments {
            attachments.push((attachment, attachment.read_within(&mut remaining).await?));
        }
        let domain = self
            .from
            .email()
            .rsplit_once('@')
            .map_or("localhost", |(_, domain)| domain);

        let mut builder = MessageBuilder::new()
            .message_id(MessageId::new(format!("{}@{domain}", self.id)))
            .date(Date::new(crate::now().timestamp().as_second()))
            .from(mime_address(&self.from))
            .subject(Text::new(self.subject.as_str()));
        if !self.to.is_empty() {
            builder = builder.to(mime_addresses(&self.to));
        }
        if !self.cc.is_empty() {
            builder = builder.cc(mime_addresses(&self.cc));
        }
        if !self.reply_to.is_empty() {
            builder = builder.reply_to(mime_addresses(&self.reply_to));
        }
        for (name, value) in &self.headers {
            builder = builder.header(name.as_str(), Text::new(value.as_str()));
        }

        let (inline, attached): (Vec<_>, Vec<_>) = attachments
            .iter()
            .partition(|(attachment, _)| self.html.is_some() && attachment.content_id().is_some());
        let mut body = self.mime_body(&inline);
        if !attached.is_empty() {
            let mut parts = vec![body];
            parts.extend(attached.into_iter().map(|(attachment, contents)| {
                MimePart::new(attachment.mime_type(), BodyPart::Binary(Cow::Borrowed(contents)))
                    .attachment(attachment.file_name())
            }));
            body = MimePart::new("multipart/mixed", parts);
        }

        builder
            .body(body)
            .write_to_vec()
            .map_err(|error| Error::new(500, error))
    }

    fn mime_body<'a>(&'a self, inline: &[&'a (&'a Attachment, bytes::Bytes)]) -> MimePart<'a> {
        let html = self.html.as_deref().map(|html| {
            let html = MimePart::new("text/html", BodyPart::Text(Cow::Borrowed(html)));
            if inline.is_empty() {
                return html;
            }

            let mut parts = vec![html];
            parts.extend(inline.iter().map(|(attachment, contents)| {
                MimePart::new(attachment.mime_type(), BodyPart::Binary(Cow::Borrowed(contents)))
                    .inline()
                    .cid(attachment.content_id().unwrap_or_default())
            }));
            MimePart::new("multipart/related", parts)
        });
        let text = self
            .text
            .as_deref()
            .map(|text| MimePart::new("text/plain", BodyPart::Text(Cow::Borrowed(text))));

        match (text, html) {
            (Some(text), Some(html)) => MimePart::new("multipart/alternative", vec![text, html]),
            (Some(part), None) | (None, Some(part)) => part,
            (None, None) => MimePart::new("text/plain", BodyPart::Text(Cow::Borrowed(""))),
        }
    }
}

fn contains(addresses: &[Address], email: &str) -> bool {
    let wanted = crate::mail::address::into_ascii(Address::new(email));

    addresses
        .iter()
        .any(|address| address.email().eq_ignore_ascii_case(wanted.email()))
}

fn mime_address(address: &Address) -> MimeAddress<'_> {
    MimeAddress::new_address(address.name(), address.email())
}

fn mime_addresses(addresses: &[Address]) -> MimeAddress<'_> {
    MimeAddress::new_list(addresses.iter().map(mime_address).collect())
}

/// A transport's own option, which [`Message::with`](super::Message::with) attaches and
/// [`Email::option`] reads back.
///
/// The email stores options as JSON under each type's name, so they survive the queue. Transports
/// ignore options of types they don't read.
///
/// ```
/// use laravel::mail::TransportOption;
/// use serde::{Deserialize, Serialize};
///
/// #[derive(Serialize, Deserialize)]
/// pub struct MessageStream(pub String);
///
/// impl TransportOption for MessageStream {
///     const NAME: &'static str = "postmark.message_stream";
/// }
/// ```
pub trait TransportOption: Serialize + DeserializeOwned {
    /// The name the email stores the option under. Prefix it with the transport's name.
    const NAME: &'static str;
}

/// What a transport reports after the provider accepts an email.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SentMessage {
    id: Option<String>,
}

impl SentMessage {
    /// Report a sent email with the provider's message ID.
    ///
    /// Use `SentMessage::default()` when the provider returns no ID.
    pub fn new(id: impl Into<String>) -> Self {
        Self { id: Some(id.into()) }
    }

    /// The provider's message ID, such as Resend's email ID or SES's `MessageId`.
    ///
    /// Returns `None` when the provider returned no ID, for the `log` mailer, and for a send that
    /// [`fake`](super::fake) recorded.
    #[must_use]
    pub fn id(&self) -> Option<&str> {
        self.id.as_deref()
    }
}

impl IntoResponse for Email {
    fn into_response(self) -> Response {
        if let Some(html) = self.html {
            axum::response::Html(html).into_response()
        } else if let Some(text) = self.text {
            text.into_response()
        } else {
            axum::response::Html(String::new()).into_response()
        }
    }
}
