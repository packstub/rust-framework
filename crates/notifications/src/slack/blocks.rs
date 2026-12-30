use std::marker::PhantomData;

use serde_json::{Map, Value, json};

use super::interaction::{Action, Encoded};
use super::text::{IntoMarkdown, Text};

/// One block of a [`Message`](super::Message).
///
/// A block is a section, header, divider, image, context, or actions block, or a block you write
/// as JSON.
///
/// A message adds most blocks with its own methods, such as [`section`](super::Message::section).
/// [`Message::block`](super::Message::block) adds any block, including a JSON block for a type
/// that has no builder, such as `rich_text`:
///
/// ```
/// use laravel::slack::Message;
/// use serde_json::json;
///
/// let message = Message::new("Release notes").block(json!({
///     "type": "rich_text",
///     "elements": [{ "type": "rich_text_section", "elements": [{ "type": "text", "text": "v2.0" }] }],
/// }));
/// ```
///
/// Laravel checks JSON blocks only against the limit on the number of blocks. When a message is
/// read back from JSON, such as in a queue worker, it holds every block as JSON.
#[derive(Debug, Clone)]
pub struct Block(pub(super) Kind);

#[derive(Debug, Clone)]
pub(super) enum Kind {
    Header(String),
    Section(Section),
    Divider,
    Image(Image),
    Context(Vec<ContextElement>),
    Actions(Vec<Element>),
    Json(Value),
}

impl Block {
    pub(super) fn to_json(&self) -> Value {
        match &self.0 {
            Kind::Header(text) => json!({ "type": "header", "text": Text::plain(text).to_json() }),
            Kind::Section(section) => section.to_json(),
            Kind::Divider => json!({ "type": "divider" }),
            Kind::Image(image) => {
                let mut block = image.to_json();
                if let Some(title) = &image.title {
                    block["title"] = Text::plain(title).to_json();
                }
                block
            }
            Kind::Context(elements) => json!({
                "type": "context",
                "elements": elements.iter().map(ContextElement::to_json).collect::<Vec<_>>(),
            }),
            Kind::Actions(elements) => json!({
                "type": "actions",
                "elements": elements.iter().map(|element| element.0.to_json()).collect::<Vec<_>>(),
            }),
            Kind::Json(block) => block.clone(),
        }
    }
}

impl From<Section> for Block {
    fn from(section: Section) -> Self {
        Self(Kind::Section(section))
    }
}

impl From<Image> for Block {
    fn from(image: Image) -> Self {
        Self(Kind::Image(image))
    }
}

impl From<Value> for Block {
    fn from(block: Value) -> Self {
        Self(Kind::Json(block))
    }
}

/// A section block, which shows markdown text and up to ten fields in two columns.
///
/// A section may also show an accessory, such as a button, beside its text.
///
/// ```
/// use laravel::slack::{Button, Section};
///
/// let section = Section::new("Invoice #42 is paid.")
///     .field("Amount", "$1,200")
///     .field("Plan", "Pro")
///     .accessory(Button::link("View", "https://forge.test/invoices/42"));
/// ```
///
/// Laravel escapes the text and field values unless they're [`Markdown`](super::Markdown).
#[derive(Debug, Clone, Default)]
pub struct Section {
    pub(super) text: Option<Text>,
    pub(super) fields: Vec<Text>,
    pub(super) accessory: Option<Control>,
}

impl Section {
    /// Create a section with this text.
    pub fn new(text: impl IntoMarkdown) -> Self {
        Self {
            text: Some(Text::markdown(text)),
            ..Self::default()
        }
    }

    /// Add a field, which shows the label in bold with the value under it.
    #[must_use]
    pub fn field(mut self, label: impl IntoMarkdown, value: impl IntoMarkdown) -> Self {
        let field = format!(
            "*{}*\n{}",
            label.into_markdown().as_str(),
            value.into_markdown().as_str()
        );
        self.fields.push(Text::Markdown { text: field });
        self
    }

    /// Add a field for each label and value, as in `.fields([("Amount", total), ("Plan", plan)])`.
    #[must_use]
    pub fn fields<L: IntoMarkdown, V: IntoMarkdown>(self, fields: impl IntoIterator<Item = (L, V)>) -> Self {
        fields
            .into_iter()
            .fold(self, |section, (label, value)| section.field(label, value))
    }

    /// Show a button, menu, or image beside the text.
    #[must_use]
    pub fn accessory(mut self, accessory: impl Into<Element>) -> Self {
        self.accessory = Some(accessory.into().0);
        self
    }

    fn to_json(&self) -> Value {
        let mut section = Map::from_iter([("type".into(), "section".into())]);
        if let Some(text) = &self.text {
            section.insert("text".into(), text.to_json());
        }
        if !self.fields.is_empty() {
            section.insert("fields".into(), self.fields.iter().map(Text::to_json).collect());
        }
        if let Some(accessory) = &self.accessory {
            section.insert("accessory".into(), accessory.to_json());
        }

        Value::Object(section)
    }
}

impl<T: IntoMarkdown> From<T> for Section {
    fn from(text: T) -> Self {
        Self::new(text)
    }
}

/// An image, shown as a block of its own or beside the text of a section or context block.
///
/// ```
/// use laravel::slack::{Image, Message};
///
/// let message = Message::new("Today's traffic").block(Image::new("https://forge.test/chart.png", "Traffic").title("Today"));
/// ```
#[derive(Debug, Clone)]
pub struct Image {
    pub(super) url: String,
    pub(super) alt_text: String,
    pub(super) title: Option<String>,
}

impl Image {
    /// Create an image from its public URL and alternative text for screen readers.
    pub fn new(url: impl Into<String>, alt_text: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            alt_text: alt_text.into(),
            title: None,
        }
    }

    /// Show a title above the image.
    ///
    /// Only an image block shows a title.
    #[must_use]
    pub fn title(mut self, title: impl Into<String>) -> Self {
        self.title = Some(title.into());
        self
    }

    fn to_json(&self) -> Value {
        json!({ "type": "image", "image_url": self.url, "alt_text": self.alt_text })
    }
}

/// One element of a context block, either text or an [`Image`].
///
/// Laravel escapes the text unless it's [`Markdown`](super::Markdown).
#[derive(Debug, Clone)]
pub struct ContextElement(pub(super) Context);

#[derive(Debug, Clone)]
pub(super) enum Context {
    Text(Text),
    Image(Image),
}

impl ContextElement {
    fn to_json(&self) -> Value {
        match &self.0 {
            Context::Text(text) => text.to_json(),
            Context::Image(image) => image.to_json(),
        }
    }
}

impl<T: IntoMarkdown> From<T> for ContextElement {
    fn from(text: T) -> Self {
        Self(Context::Text(Text::markdown(text)))
    }
}

impl From<Image> for ContextElement {
    fn from(image: Image) -> Self {
        Self(Context::Image(image))
    }
}

/// A button, menu, or image in an actions block or beside a section's text.
///
/// [`Button`], [`Select`], [`Overflow`], [`UsersSelect`], [`ConversationsSelect`], and
/// [`Image`] convert into an `Element`. Only a section shows an image element.
#[derive(Debug, Clone)]
pub struct Element(pub(super) Control);

#[derive(Debug, Clone)]
pub(super) enum Control {
    Button(Button),
    Select(Choices),
    Overflow(Choices),
    Users(Picker),
    Conversations(Picker),
    Image(Image),
}

impl Control {
    fn to_json(&self) -> Value {
        match self {
            Self::Button(button) => button.to_json(),
            Self::Select(select) => select.to_json("static_select"),
            Self::Overflow(overflow) => overflow.to_json("overflow"),
            Self::Users(picker) => picker.to_json("users_select"),
            Self::Conversations(picker) => picker.to_json("conversations_select"),
            Self::Image(image) => image.to_json(),
        }
    }
}

impl From<Button> for Element {
    fn from(button: Button) -> Self {
        Self(Control::Button(button))
    }
}

impl<A: Action> From<Select<A>> for Element {
    fn from(select: Select<A>) -> Self {
        Self(Control::Select(select.choices))
    }
}

impl<A: Action> From<Overflow<A>> for Element {
    fn from(overflow: Overflow<A>) -> Self {
        Self(Control::Overflow(overflow.choices))
    }
}

impl From<UsersSelect> for Element {
    fn from(select: UsersSelect) -> Self {
        Self(Control::Users(select.0))
    }
}

impl From<ConversationsSelect> for Element {
    fn from(select: ConversationsSelect) -> Self {
        Self(Control::Conversations(select.0))
    }
}

impl From<Image> for Element {
    fn from(image: Image) -> Self {
        Self(Control::Image(image))
    }
}

/// The elements of a block.
///
/// Pass an array or `Vec` of one kind of element, as in `[Button::link(..), Button::link(..)]`.
/// To mix kinds, pass a tuple, as in `(Button::link(..), Select::new(..))`.
pub trait Elements<T> {
    /// The elements, in order.
    fn into_elements(self) -> Vec<T>;
}

impl<T, E: Into<T>, const N: usize> Elements<T> for [E; N] {
    fn into_elements(self) -> Vec<T> {
        self.into_iter().map(Into::into).collect()
    }
}

impl<T, E: Into<T>> Elements<T> for Vec<E> {
    fn into_elements(self) -> Vec<T> {
        self.into_iter().map(Into::into).collect()
    }
}

macro_rules! tuples {
    ($($element:ident),+) => {
        impl<T, $($element: Into<T>),+> Elements<T> for ($($element,)+) {
            #[expect(non_snake_case, reason = "the bindings reuse the type parameters' names")]
            fn into_elements(self) -> Vec<T> {
                let ($($element,)+) = self;
                vec![$($element.into()),+]
            }
        }
    };
}

tuples!(A);
tuples!(A, B);
tuples!(A, B, C);
tuples!(A, B, C, D);
tuples!(A, B, C, D, E);
tuples!(A, B, C, D, E, F);
tuples!(A, B, C, D, E, F, G);
tuples!(A, B, C, D, E, F, G, H);

/// A button that opens a URL or runs an [`Action`] when someone clicks it.
///
/// ```
/// use laravel::slack::Button;
/// # #[derive(serde::Serialize, serde::Deserialize)]
/// # struct Refund { invoice: u64 }
/// # #[laravel::slack::action]
/// # impl Refund { async fn handle(self) {} }
///
/// let view = Button::link("View invoice", "https://forge.test/invoices/42").primary();
/// let refund = Button::action("Refund", Refund { invoice: 42 }).danger().confirm("Refund $1,200?");
/// ```
#[derive(Debug, Clone)]
pub struct Button {
    pub(super) label: String,
    pub(super) target: Target,
    pub(super) style: Option<&'static str>,
    pub(super) confirm: Option<Confirm>,
}

impl Button {
    /// Create a button that opens this URL in the browser.
    pub fn link(label: impl Into<String>, url: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            target: Target::Link(url.into()),
            style: None,
            confirm: None,
        }
    }

    /// Create a button that dispatches this [`Action`] when someone clicks it.
    pub fn action<A: Action>(label: impl Into<String>, action: A) -> Self {
        Self {
            label: label.into(),
            target: Target::Action(Encoded::new(action)),
            style: None,
            confirm: None,
        }
    }

    /// Show the button in green, for the action you expect the user to take.
    ///
    /// Use this style for at most one button in a block.
    #[must_use]
    pub const fn primary(mut self) -> Self {
        self.style = Some("primary");
        self
    }

    /// Show the button in red, for an action that destroys something.
    #[must_use]
    pub const fn danger(mut self) -> Self {
        self.style = Some("danger");
        self
    }

    /// Ask for confirmation before the click takes effect.
    ///
    /// Pass a question as a string, or a [`Confirm`] dialog.
    #[must_use]
    pub fn confirm(mut self, confirm: impl Into<Confirm>) -> Self {
        self.confirm = Some(confirm.into());
        self
    }

    fn to_json(&self) -> Value {
        let mut button = Map::from_iter([
            ("type".into(), "button".into()),
            ("text".into(), Text::plain(&self.label).to_json()),
        ]);
        match &self.target {
            Target::Link(url) => {
                button.insert("url".into(), url.as_str().into());
            }
            Target::Action(action) => {
                button.insert(
                    "action_id".into(),
                    Encoded::id(action.name, "button", action.json()).into(),
                );
                button.insert("value".into(), action.json().into());
            }
        }
        if let Some(style) = self.style {
            button.insert("style".into(), style.into());
        }
        if let Some(confirm) = &self.confirm {
            button.insert("confirm".into(), confirm.to_json());
        }

        Value::Object(button)
    }
}

/// What a [`Button`] does when someone clicks it.
#[derive(Debug, Clone)]
pub(super) enum Target {
    Link(String),
    Action(Encoded),
}

/// The confirmation dialog that a [`Button`] shows before its click takes effect.
///
/// ```
/// use laravel::slack::Confirm;
///
/// let confirm = Confirm::new("Refund $1,200 to Taylor?").title("Refund").confirm("Refund").deny("Keep");
/// ```
#[derive(Debug, Clone)]
pub struct Confirm {
    pub(super) title: String,
    pub(super) text: String,
    pub(super) confirm: String,
    pub(super) deny: String,
}

impl Confirm {
    /// A dialog asking this question, titled "Are you sure?", with "Confirm" and "Cancel"
    /// buttons.
    pub fn new(text: impl Into<String>) -> Self {
        Self {
            title: "Are you sure?".into(),
            text: text.into(),
            confirm: "Confirm".into(),
            deny: "Cancel".into(),
        }
    }

    /// Set the dialog's title.
    #[must_use]
    pub fn title(mut self, title: impl Into<String>) -> Self {
        self.title = title.into();
        self
    }

    /// Set the label of the button that confirms.
    #[must_use]
    pub fn confirm(mut self, label: impl Into<String>) -> Self {
        self.confirm = label.into();
        self
    }

    /// Set the label of the button that cancels.
    #[must_use]
    pub fn deny(mut self, label: impl Into<String>) -> Self {
        self.deny = label.into();
        self
    }

    fn to_json(&self) -> Value {
        json!({
            "title": Text::plain(&self.title).to_json(),
            "text": Text::plain(&self.text).to_json(),
            "confirm": Text::plain(&self.confirm).to_json(),
            "deny": Text::plain(&self.deny).to_json(),
        })
    }
}

impl From<&str> for Confirm {
    fn from(text: &str) -> Self {
        Self::new(text)
    }
}

impl From<String> for Confirm {
    fn from(text: String) -> Self {
        Self::new(text)
    }
}

/// A menu of options, each of which dispatches an action of type `A` when someone picks it.
///
/// ```
/// use laravel::slack::Select;
/// # #[derive(serde::Serialize, serde::Deserialize)]
/// # enum Level { Low, High }
/// # #[derive(serde::Serialize, serde::Deserialize)]
/// # struct SetPriority { incident: u64, level: Level }
/// # #[laravel::slack::action]
/// # impl SetPriority { async fn handle(self) {} }
///
/// let priority = Select::new("Priority")
///     .option("Low", SetPriority { incident: 7, level: Level::Low })
///     .option("High", SetPriority { incident: 7, level: Level::High });
/// ```
#[derive(Debug, Clone)]
pub struct Select<A> {
    choices: Choices,
    action: PhantomData<fn() -> A>,
}

impl<A: Action> Select<A> {
    /// Create a menu that shows this placeholder until someone picks an option.
    pub fn new(placeholder: impl Into<String>) -> Self {
        Self {
            choices: Choices::new::<A>(Some(placeholder.into())),
            action: PhantomData,
        }
    }

    /// Add an option with this label.
    #[must_use]
    pub fn option(mut self, label: impl Into<String>, action: A) -> Self {
        self.choices.options.push((label.into(), Encoded::new(action)));
        self
    }
}

/// An overflow menu, which is a "⋯" button that opens a short list of options.
///
/// Each option dispatches an action of type `A`.
#[derive(Debug, Clone)]
pub struct Overflow<A> {
    choices: Choices,
    action: PhantomData<fn() -> A>,
}

impl<A: Action> Overflow<A> {
    /// Create an empty menu.
    ///
    /// Add one to five options before you send the message.
    #[must_use]
    pub fn new() -> Self {
        Self {
            choices: Choices::new::<A>(None),
            action: PhantomData,
        }
    }

    /// Add an option with this label.
    #[must_use]
    pub fn option(mut self, label: impl Into<String>, action: A) -> Self {
        self.choices.options.push((label.into(), Encoded::new(action)));
        self
    }
}

impl<A: Action> Default for Overflow<A> {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone)]
pub(super) struct Choices {
    pub(super) name: &'static str,
    pub(super) placeholder: Option<String>,
    pub(super) options: Vec<(String, Encoded)>,
}

impl Choices {
    fn new<A: Action>(placeholder: Option<String>) -> Self {
        Self {
            name: A::NAME,
            placeholder,
            options: Vec::new(),
        }
    }

    /// The menu's action ID, which differs between menus with different options.
    fn action_id(&self, kind: &str) -> String {
        let values: Vec<&str> = self.options.iter().map(|(_, action)| action.json()).collect();
        Encoded::id(self.name, kind, &values.join("\n"))
    }

    fn to_json(&self, kind: &str) -> Value {
        let options: Vec<Value> = self
            .options
            .iter()
            .map(|(label, action)| json!({ "text": Text::plain(label).to_json(), "value": action.json() }))
            .collect();
        let mut menu = Map::from_iter([
            ("type".into(), kind.into()),
            ("action_id".into(), self.action_id(kind).into()),
            ("options".into(), options.into()),
        ]);
        if let Some(placeholder) = &self.placeholder {
            menu.insert("placeholder".into(), Text::plain(placeholder).to_json());
        }

        Value::Object(menu)
    }
}

/// A menu of the workspace's users.
///
/// Picking a user dispatches the action, and
/// [`Interaction::selected_user`](super::Interaction::selected_user) returns the user's ID.
#[derive(Debug, Clone)]
pub struct UsersSelect(Picker);

/// A menu of the workspace's channels and conversations.
///
/// Picking a conversation dispatches the action, and
/// [`Interaction::selected_conversation`](super::Interaction::selected_conversation) returns the
/// conversation's ID.
#[derive(Debug, Clone)]
pub struct ConversationsSelect(Picker);

impl UsersSelect {
    /// Create a menu that shows this placeholder and dispatches the action when someone picks a
    /// user.
    pub fn new<A: Action>(placeholder: impl Into<String>, action: A) -> Self {
        Self(Picker::new(placeholder.into(), action))
    }
}

impl ConversationsSelect {
    /// Create a menu that shows this placeholder and dispatches the action when someone picks a
    /// conversation.
    pub fn new<A: Action>(placeholder: impl Into<String>, action: A) -> Self {
        Self(Picker::new(placeholder.into(), action))
    }
}

#[derive(Debug, Clone)]
pub(super) struct Picker {
    pub(super) placeholder: String,
    pub(super) action: Encoded,
}

impl Picker {
    fn new<A: Action>(placeholder: String, action: A) -> Self {
        Self {
            placeholder,
            action: Encoded::new(action),
        }
    }

    /// A picker has no value of its own, so its action ID holds the action.
    pub(super) fn action_id(&self) -> String {
        format!("{}#{}", self.action.name, self.action.json())
    }

    fn to_json(&self, kind: &str) -> Value {
        json!({
            "type": kind,
            "action_id": self.action_id(),
            "placeholder": Text::plain(&self.placeholder).to_json(),
        })
    }
}

#[cfg(test)]
mod tests {
    use serde::{Deserialize, Serialize};

    use super::*;
    use crate::slack::Message;

    #[derive(Serialize, Deserialize)]
    struct Refund {
        invoice: u64,
    }

    #[laravel_rust_queue_macros::slack_action(name = "tests.blocks.refund")]
    impl Refund {
        async fn handle(self) {}
    }

    #[test]
    fn elements_in_one_block_get_different_action_ids() {
        let message = Message::new("Refund").actions((
            Button::action("Refund", Refund { invoice: 1 }),
            Button::action("Refund twice", Refund { invoice: 2 }),
            Overflow::new().option("Refund", Refund { invoice: 1 }),
            Select::new("Refund").option("Refund", Refund { invoice: 1 }),
        ));

        let ids: Vec<Value> = message.to_json()["blocks"][0]["elements"]
            .as_array()
            .unwrap()
            .iter()
            .map(|element| element["action_id"].clone())
            .collect();
        let mut unique = ids.clone();
        unique.sort_by_key(ToString::to_string);
        unique.dedup();
        assert_eq!(unique.len(), 4, "{ids:?}");
    }
}
