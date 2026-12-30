use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value};

use super::blocks::{Block, ContextElement, Element, Elements, Image, Kind, Section};
use super::text::IntoMarkdown;

/// A Slack message, with its text and the [Block Kit](https://docs.slack.dev/block-kit) blocks
/// that lay it out.
///
/// A message also holds options, such as the thread it replies in.
///
/// ```
/// use laravel::slack::{self, Button, Message, Section};
///
/// let message = Message::new("Invoice #42 was paid")
///     .header("Invoice paid")
///     .section(Section::new(slack::markdown!("*{}* paid invoice *#42*.", "Taylor")).field("Amount", "$1,200"))
///     .divider()
///     .actions([Button::link("View invoice", "https://forge.test/invoices/42").primary()])
///     .context(["Sent by Forge"]);
/// ```
///
/// Slack shows the text in notifications and reads it to screen readers, so the text should say
/// what the blocks say. Laravel escapes markdown text, such as the message's text and a section's
/// text, unless it's [`Markdown`](super::Markdown). Slack doesn't read plain text, such as
/// headers and button labels, as markup. The message serializes to the JSON that Slack's API
/// takes.
///
/// A send checks the message against Slack's limits, such as 50 blocks and 3,000 characters of
/// section text. If the message breaks any limit, the send fails with every problem it found,
/// before it posts anything.
#[derive(Debug, Clone, Default)]
pub struct Message {
    pub(super) text: String,
    pub(super) blocks: Vec<Block>,
    options: Map<String, Value>,
}

impl Message {
    /// Create a message with this text and no blocks.
    ///
    /// A message with empty text fails the send.
    pub fn new(text: impl IntoMarkdown) -> Self {
        Self {
            text: text.into_markdown().as_str().to_owned(),
            ..Self::default()
        }
    }

    /// Add a block, such as a [`Section`], an [`Image`], or a JSON block.
    #[must_use]
    pub fn block(mut self, block: impl Into<Block>) -> Self {
        self.blocks.push(block.into());
        self
    }

    /// Add a header block, which shows up to 150 characters of plain text in a large bold font.
    #[must_use]
    pub fn header(self, text: impl Into<String>) -> Self {
        self.block(Block(Kind::Header(text.into())))
    }

    /// Add a section block, from a [`Section`] or from the text for one.
    #[must_use]
    pub fn section(self, section: impl Into<Section>) -> Self {
        self.block(section.into())
    }

    /// Add a divider, which draws a line between blocks.
    #[must_use]
    pub fn divider(self) -> Self {
        self.block(Block(Kind::Divider))
    }

    /// Add an image block from the image's public URL and its alternative text.
    #[must_use]
    pub fn image(self, url: impl Into<String>, alt_text: impl Into<String>) -> Self {
        self.block(Image::new(url, alt_text))
    }

    /// Add a context block, which shows small text and images, such as who sent the message.
    ///
    /// Laravel escapes the text unless it's [`Markdown`](super::Markdown). To mix text and images,
    /// pass a tuple, as in `(Image::new(..), "Deployed by Taylor")`.
    #[must_use]
    pub fn context(self, elements: impl Elements<ContextElement>) -> Self {
        self.block(Block(Kind::Context(elements.into_elements())))
    }

    /// Add an actions block, which shows [buttons](super::Button) and menus side by side.
    ///
    /// To mix buttons and menus, pass a tuple, as in `(Button::link(..), Select::new(..))`.
    #[must_use]
    pub fn actions(self, elements: impl Elements<Element>) -> Self {
        self.block(Block(Kind::Actions(elements.into_elements())))
    }

    /// Reply in the thread of the message whose timestamp, or `ts`, is this value.
    #[must_use]
    pub fn thread(self, ts: impl Into<String>) -> Self {
        self.option("thread_ts", ts.into())
    }

    /// Show a threaded reply in the channel as well as in the thread.
    #[must_use]
    pub fn reply_broadcast(self) -> Self {
        self.option("reply_broadcast", true)
    }

    /// Post under this name instead of the app's name.
    ///
    /// The app needs the `chat:write.customize` scope. Webhooks ignore this option.
    #[must_use]
    pub fn username(self, username: impl Into<String>) -> Self {
        self.option("username", username.into())
    }

    /// Post with this emoji as the icon, as in `:rocket:`.
    ///
    /// The app needs the `chat:write.customize` scope.
    #[must_use]
    pub fn icon_emoji(self, emoji: impl Into<String>) -> Self {
        self.option("icon_emoji", emoji.into())
    }

    /// Post with the image at this URL as the icon.
    ///
    /// The app needs the `chat:write.customize` scope.
    #[must_use]
    pub fn icon_url(self, url: impl Into<String>) -> Self {
        self.option("icon_url", url.into())
    }

    /// Whether Slack previews the links in the message.
    #[must_use]
    pub fn unfurl_links(self, unfurl: bool) -> Self {
        self.option("unfurl_links", unfurl)
    }

    /// Whether Slack previews the media in the message.
    #[must_use]
    pub fn unfurl_media(self, unfurl: bool) -> Self {
        self.option("unfurl_media", unfurl)
    }

    /// The message's text, after escaping.
    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }

    /// A link to Slack's Block Kit Builder that previews the message's blocks.
    ///
    /// Use it while you design a message, as in `dbg!(message.builder_url())`.
    #[must_use]
    pub fn builder_url(&self) -> String {
        let blocks: Vec<Value> = self.blocks.iter().map(Block::to_json).collect();
        let preview = serde_json::json!({ "blocks": blocks }).to_string();
        let encoded = percent_encoding::utf8_percent_encode(&preview, percent_encoding::NON_ALPHANUMERIC);

        format!("https://app.slack.com/block-kit-builder#{encoded}")
    }

    /// The message's JSON, which Slack's API and response URLs take.
    pub(super) fn to_json(&self) -> Map<String, Value> {
        let mut message = Map::from_iter([("text".into(), self.text.as_str().into())]);
        if !self.blocks.is_empty() {
            message.insert("blocks".into(), self.blocks.iter().map(Block::to_json).collect());
        }
        message.extend(self.options.clone());

        message
    }

    fn option(mut self, name: &str, value: impl Into<Value>) -> Self {
        self.options.insert(name.into(), value.into());
        self
    }
}

impl Serialize for Message {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.to_json().serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Message {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut message = Map::deserialize(deserializer)?;
        let text = match message.remove("text") {
            Some(Value::String(text)) => text,
            _ => return Err(D::Error::missing_field("text")),
        };
        let blocks = match message.remove("blocks") {
            Some(Value::Array(blocks)) => blocks.into_iter().map(Block::from).collect(),
            _ => Vec::new(),
        };

        Ok(Self {
            text,
            blocks,
            options: message,
        })
    }
}

impl<T: IntoMarkdown> From<T> for Message {
    fn from(text: T) -> Self {
        Self::new(text)
    }
}
