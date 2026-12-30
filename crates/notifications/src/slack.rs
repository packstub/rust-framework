//! `laravel::slack`, which the `laravel-rust` package documents.

mod blocks;
pub(crate) mod channel;
mod check;
mod install;
mod interaction;
mod message;
mod text;

pub use self::blocks::{
    Block, Button, Confirm, ContextElement, ConversationsSelect, Element, Elements, Image, Overflow, Section, Select,
    UsersSelect,
};
pub use self::channel::Route;
pub use self::install::{Installation, Webhook, authorize_url, install};
#[doc(hidden)]
pub use self::interaction::{__Handle, __Registration};
pub use self::interaction::{Action, Interaction, interactions};
pub use self::message::Message;
pub use self::text::{IntoMarkdown, Markdown, date, link, mention};

/// Format Slack markdown like [`format!`], escaping each argument unless it's [`Markdown`].
///
/// ```
/// use laravel::slack;
///
/// let name = "<!channel>";
/// let text = slack::markdown!("*{name}* replied to {}", slack::mention("U0123ABC"));
///
/// assert_eq!(text.as_str(), "*&lt;!channel&gt;* replied to <@U0123ABC>");
/// ```
///
/// The format string is markdown you write, so Laravel doesn't escape it. Laravel escapes each
/// argument, including arguments named inside the braces, after the argument's format spec
/// applies. For example, `{name:>8}` pads `<b>` to eight characters and then escapes it.
pub use laravel_rust_queue_macros::slack_markdown as markdown;

/// Implement Slack's [`Action`] for a serializable struct, from the impl that holds its async
/// `handle` method.
///
/// Write the attribute as `#[slack::action]`, or pass [`#[job]`](macro@crate::queue::job)'s
/// options, as in `#[slack::action(name = "..", queue = "slack")]`.
///
/// `handle` takes `self`. It may also take an `&`[`Interaction`], `Inject<T>` services, and
/// [`config::Section<T>`](struct@crate::config::Section) config sections. It returns `()` or a
/// `laravel::Result<()>`:
///
/// ```
/// use laravel::slack::{self, Interaction};
/// use serde::{Deserialize, Serialize};
///
/// #[derive(Serialize, Deserialize)]
/// pub struct Acknowledge {
///     pub incident: u64,
/// }
///
/// #[slack::action]
/// impl Acknowledge {
///     async fn handle(self, interaction: &Interaction) -> laravel::Result<()> {
///         let text = slack::markdown!("{} acknowledged incident #{}", slack::mention(interaction.user_id()), self.incident);
///
///         interaction.update(text).await
///     }
/// }
/// ```
///
/// The attribute registers the action and the queued job that runs it. When `handle` returns an
/// error, the job retries as its options allow.
pub use laravel_rust_queue_macros::slack_action as action;
