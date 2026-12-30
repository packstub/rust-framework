use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::sync::Arc;

use serde_json::Value;

use super::{Address, Attachment, Email, Recipients, TransportOption};
use crate::http::{IntoResponse, Response};
use crate::view::{Format, Html, View, ViewInternals as _};
use crate::{Error, Result};

/// An email the application sends, defined as a type that builds a [`Message`].
///
/// ```
/// use laravel::mail::{Mailable, Message};
/// use laravel::view::{data, view};
///
/// pub struct OrderShipped {
///     pub order_id: u64,
///     pub tracking_url: String,
/// }
///
/// impl Mailable for OrderShipped {
///     fn build(&self) -> laravel::Result<Message> {
///         Ok(Message::new()
///             .subject(format!("Order #{} has shipped", self.order_id))
///             .view(view("mail.order-shipped", data! {
///                 order_id => self.order_id,
///                 tracking_url => self.tracking_url,
///             })))
///     }
/// }
/// ```
///
/// `build` runs once, when the email is sent or queued, in the context of the code that sends it.
/// It borrows the mailable, so a [mail fake](super::fake) can keep the mailable and a test can
/// assert on its fields.
///
/// [`Message`] implements `Mailable` too, for an email that needs no struct of its own. To pass a
/// struct's fields to a view without writing `build`, derive [`Mailable`](macro@super::Mailable).
pub trait Mailable: Send + Sync + 'static {
    /// Build the message to send.
    ///
    /// # Errors
    ///
    /// Return any error that keeps the message from being built, such as a route that can't be
    /// found. The send fails with it.
    fn build(&self) -> Result<Message>;
}

impl Mailable for Message {
    fn build(&self) -> Result<Message> {
        Ok(self.clone())
    }
}

impl IntoResponse for Message {
    fn into_response(self) -> Response {
        match super::render(self) {
            Ok(email) => email.into_response(),
            Err(error) => error.into_response(),
        }
    }
}

/// The sender, recipients, subject, bodies, and attachments of an email before Laravel renders it.
///
/// The builder methods never fail. When you send or queue the email, Laravel renders its views and
/// checks its addresses, headers, tags, and attachments. The send fails on the first problem it
/// finds, and each inline image must have its own content ID.
///
/// A send needs at least one recipient. It doesn't need a body, because a Resend template can
/// supply one. If you don't set a sender, the email comes from `MAIL_FROM_ADDRESS`. If you don't
/// set a subject, the subject is empty.
///
/// ```
/// use laravel::mail::{Attachment, Message};
/// use laravel::view::{data, view};
///
/// let message = Message::new()
///     .subject("Your invoice")
///     .reply_to("billing@example.com")
///     .view(view("mail.invoice", data! { total => "$42.00" }))
///     .text("Your invoice is attached.")
///     .attach(Attachment::from_storage("invoices/42.pdf"))
///     .tag("category", "invoice");
/// ```
#[derive(Default, Clone)]
#[must_use = "a message does nothing until it's sent"]
pub struct Message {
    from: Option<Address>,
    reply_to: Vec<Address>,
    to: Vec<Address>,
    cc: Vec<Address>,
    bcc: Vec<Address>,
    subject: Option<String>,
    html: Option<Body>,
    text: Option<Body>,
    attachments: Vec<Attachment>,
    headers: Vec<(String, String)>,
    tags: Vec<(String, String)>,
    options: Vec<(&'static str, Result<Value, Arc<serde_json::Error>>)>,
}

/// The recipients a send adds to a message, from `mail::to`, `cc`, and `bcc`.
#[derive(Debug, Default)]
pub(crate) struct Envelope {
    pub(super) to: Vec<Address>,
    pub(super) cc: Vec<Address>,
    pub(super) bcc: Vec<Address>,
}

impl Message {
    /// Create an empty message.
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the sender instead of `MAIL_FROM_ADDRESS`.
    pub fn from(mut self, address: impl Into<Address>) -> Self {
        self.from = Some(address.into());
        self
    }

    /// Add addresses that receive replies to the email.
    pub fn reply_to(mut self, recipients: impl Recipients) -> Self {
        self.reply_to.extend(recipients.into_addresses());
        self
    }

    /// Add recipients, in addition to any that `mail::to` names.
    pub fn to(mut self, recipients: impl Recipients) -> Self {
        self.to.extend(recipients.into_addresses());
        self
    }

    /// Add recipients to the email's `Cc` header.
    pub fn cc(mut self, recipients: impl Recipients) -> Self {
        self.cc.extend(recipients.into_addresses());
        self
    }

    /// Add blind carbon copy recipients, whom the other recipients don't see.
    pub fn bcc(mut self, recipients: impl Recipients) -> Self {
        self.bcc.extend(recipients.into_addresses());
        self
    }

    /// Set the subject.
    pub fn subject(mut self, subject: impl Into<String>) -> Self {
        self.subject = Some(subject.into());
        self
    }

    /// Set the HTML body to a [`View`] or to a string of markup.
    ///
    /// This body replaces the HTML body that [`view`](Self::view) sets.
    pub fn html(mut self, body: impl Into<Body>) -> Self {
        self.html = Some(body.into());
        self
    }

    /// Set the plain text body to a string or a [`View`].
    ///
    /// This body replaces the text body that [`view`](Self::view) generates. A view passed here
    /// shows its data without escaping HTML, so `Q&A` stays `Q&A`.
    pub fn text(mut self, body: impl Into<Body>) -> Self {
        self.text = Some(body.into());
        self
    }

    /// Set the HTML body to a view, and generate the plain text body from the same view.
    ///
    /// The view renders twice. The first render becomes the HTML body. During the second render,
    /// the template global `mail_text` is true, so the components in `laravel::mail.components`
    /// produce simpler markup. Laravel converts the second render to text. Paragraphs are
    /// separated by blank lines, links become `text: url`, headings are underlined, and data
    /// tables become rows. A text body set with [`text`](Self::text) takes precedence, whether you
    /// call it before or after this method.
    ///
    /// Mail views render without the current request. They don't receive the session, a form's
    /// validation errors, or data that [`view::share`](crate::view::share) added for the request.
    /// Data that the application shares with every view still applies.
    ///
    /// ```no_run
    /// use laravel::mail::Message;
    /// use laravel::view::{data, view};
    ///
    /// # fn example(url: String) {
    /// let message = Message::new()
    ///     .subject("Your order shipped")
    ///     .view(view("mail.order-shipped", data! { url }));
    /// # }
    /// ```
    pub fn view(mut self, view: View) -> Self {
        if self.text.as_ref().is_none_or(Body::is_generated) {
            self.text = Some(Body(BodyKind::TextVersion(Box::new(view.clone()))));
        }
        self.html = Some(view.into());
        self
    }

    /// Attach a file to the email.
    pub fn attach(mut self, attachment: Attachment) -> Self {
        self.attachments.push(attachment);
        self
    }

    /// Attach an image the HTML shows inline, as `<img src="cid:logo">`.
    ///
    /// ```
    /// use laravel::mail::{Attachment, Message};
    ///
    /// let message = Message::new()
    ///     .embed("logo", Attachment::from_path("resources/images/logo.png"))
    ///     .html(r#"<img src="cid:logo" alt="Acme">"#);
    /// ```
    pub fn embed(mut self, content_id: impl Into<String>, image: Attachment) -> Self {
        self.attachments.push(image.inline(content_id.into()));
        self
    }

    /// Add a header, such as `List-Unsubscribe`.
    ///
    /// The name must be printable ASCII without spaces or colons. A header that the message's own
    /// fields set, such as `From` or `Subject`, fails the send.
    pub fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    /// Add a tag that the provider stores with the email, for filtering and webhooks.
    ///
    /// Each name and value must be 1 to 256 ASCII letters, digits, `_`, or `-`. Any other tag
    /// fails the send.
    pub fn tag(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.tags.push((name.into(), value.into()));
        self
    }

    /// Add an option that one transport reads, such as a Resend template.
    ///
    /// Other transports ignore the option.
    ///
    /// ```
    /// use laravel::mail::{Message, resend};
    ///
    /// let message = Message::new().with(resend::Topic::new("product-updates"));
    /// ```
    #[expect(
        clippy::needless_pass_by_value,
        reason = "options are builder arguments, as in `.with(resend::Topic::new(..))`"
    )]
    pub fn with<T: TransportOption>(mut self, option: T) -> Self {
        self.options
            .push((T::NAME, serde_json::to_value(&option).map_err(Arc::new)));
        self
    }

    /// Render the bodies and check every field, producing the email transports receive.
    pub(super) fn render(self, envelope: Envelope, id: String, default_from: &Address) -> Result<Email> {
        let Self {
            from,
            reply_to,
            mut to,
            mut cc,
            mut bcc,
            subject,
            html,
            text,
            attachments,
            headers,
            tags,
            options,
        } = self;
        to.extend(envelope.to);
        cc.extend(envelope.cc);
        bcc.extend(envelope.bcc);
        let from = from.unwrap_or_else(|| default_from.clone());
        let subject = subject.unwrap_or_default();

        check_addresses(&from, &reply_to, &to, &cc, &bcc)?;
        let ascii = |addresses: Vec<Address>| {
            addresses
                .into_iter()
                .map(crate::mail::address::into_ascii)
                .collect::<Vec<_>>()
        };
        let (from, reply_to, to, cc, bcc) = (
            crate::mail::address::into_ascii(from),
            ascii(reply_to),
            ascii(to),
            ascii(cc),
            ascii(bcc),
        );
        super::check_line(&subject, "the subject")?;
        check_headers(&headers)?;
        check_tags(&tags)?;
        check_attachments(&attachments)?;
        let options = options
            .into_iter()
            .map(|(name, value)| {
                let value = value.map_err(|error| {
                    Error::new(500, error).context(format!("couldn't serialize the transport option `{name}`"))
                })?;
                Ok((name.to_owned(), value))
            })
            .collect::<Result<BTreeMap<_, _>>>()?;

        Ok(Email {
            id,
            from,
            reply_to,
            to,
            cc,
            bcc,
            subject,
            html: html.map(Body::render).transpose()?,
            text: text.map(Body::render_text).transpose()?,
            attachments,
            headers,
            tags,
            options,
        })
    }
}

impl fmt::Debug for Message {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Message")
            .field("from", &self.from)
            .field("to", &self.to)
            .field("cc", &self.cc)
            .field("bcc", &self.bcc)
            .field("subject", &self.subject)
            .field("attachments", &self.attachments)
            .finish_non_exhaustive()
    }
}

/// An email body, either a view that renders with the email or text that is sent as it is.
///
/// `View`, `Html`, `String`, `&String`, and `&str` convert into a body.
#[derive(Clone)]
pub struct Body(BodyKind);

#[derive(Clone)]
enum BodyKind {
    View(Box<View>),
    Text(String),
    /// A text body converted from the view's text render, set by [`Message::view`].
    TextVersion(Box<View>),
}

impl Body {
    const fn is_generated(&self) -> bool {
        matches!(self.0, BodyKind::TextVersion(_))
    }

    fn render(self) -> Result<String> {
        match self.0 {
            BodyKind::View(view) | BodyKind::TextVersion(view) => Ok(view.render_for_mail(Format::Html)?.into_string()),
            BodyKind::Text(text) => Ok(text),
        }
    }

    fn render_text(self) -> Result<String> {
        match self.0 {
            BodyKind::View(view) => view.render_for_mail(Format::PlainText).map(Html::into_string),
            BodyKind::Text(text) => Ok(text),
            BodyKind::TextVersion(view) => Ok(super::text::from_html(
                view.render_for_mail(Format::TextVersion)?.as_str(),
            )),
        }
    }
}

impl fmt::Debug for Body {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0 {
            BodyKind::View(view) => f.debug_tuple("Body").field(&view.name()).finish(),
            BodyKind::TextVersion(view) => f.debug_tuple("TextVersion").field(&view.name()).finish(),
            BodyKind::Text(text) => f.debug_tuple("Body").field(&text.len()).finish(),
        }
    }
}

impl From<View> for Body {
    fn from(view: View) -> Self {
        Self(BodyKind::View(Box::new(view)))
    }
}

impl From<Html> for Body {
    fn from(html: Html) -> Self {
        Self(BodyKind::Text(html.into_string()))
    }
}

impl From<String> for Body {
    fn from(text: String) -> Self {
        Self(BodyKind::Text(text))
    }
}

impl From<&String> for Body {
    fn from(text: &String) -> Self {
        Self(BodyKind::Text(text.clone()))
    }
}

impl From<&str> for Body {
    fn from(text: &str) -> Self {
        Self(BodyKind::Text(text.to_owned()))
    }
}

fn check_addresses(
    from: &Address,
    reply_to: &[Address],
    to: &[Address],
    cc: &[Address],
    bcc: &[Address],
) -> Result<()> {
    super::recipients::check(from, "sender")?;
    for address in reply_to {
        super::recipients::check(address, "reply-to")?;
    }
    for address in to.iter().chain(cc).chain(bcc) {
        super::recipients::check(address, "recipient")?;
    }

    Ok(())
}

/// Headers that rendering or the transport sets from the email's own fields.
const RESERVED_HEADERS: [&str; 12] = [
    "bcc",
    "cc",
    "content-transfer-encoding",
    "content-type",
    "date",
    "from",
    "message-id",
    "mime-version",
    "reply-to",
    "sender",
    "subject",
    "to",
];

fn check_headers(headers: &[(String, String)]) -> Result<()> {
    for (name, value) in headers {
        let valid_name = !name.is_empty() && name.bytes().all(|byte| byte.is_ascii_graphic() && byte != b':');
        if !valid_name {
            return Err(crate::error::fail(format!(
                "the header name `{}` must be printable ASCII without spaces or colons",
                name.escape_debug()
            )));
        }
        if RESERVED_HEADERS.contains(&name.to_ascii_lowercase().as_str()) {
            return Err(crate::error::fail(format!(
                "the `{name}` header comes from the message's own fields, so it can't be set as a header"
            )));
        }
        super::check_line(value, &format!("the `{name}` header"))?;
    }

    Ok(())
}

fn check_tags(tags: &[(String, String)]) -> Result<()> {
    for (name, value) in tags {
        super::check_token(name, "a tag name")?;
        super::check_token(value, &format!("the `{name}` tag's value"))?;
    }

    Ok(())
}

fn check_attachments(attachments: &[Attachment]) -> Result<()> {
    let mut content_ids = HashSet::new();
    let mut held = 0;
    for attachment in attachments {
        attachment.check()?;
        held += attachment.held_size();
        if held > super::attachment::LIMIT {
            return Err(super::attachment::too_large(attachment.file_name()));
        }
        if let Some(content_id) = attachment.content_id()
            && !content_ids.insert(content_id)
        {
            return Err(crate::error::fail(format!(
                "the content ID `{content_id}` is used by more than one inline image"
            )));
        }
    }

    Ok(())
}
