use std::fmt;

use serde_json::{Value, json};

use crate::time::Timestamp;

/// Text in Slack's markdown, `mrkdwn`, that Laravel sends as it is.
///
/// Laravel escapes every other string that a message takes, so a user named `<!channel>` can't
/// notify a whole channel. [`markdown!`](super::markdown), [`mention`], [`link`], and [`date`]
/// return `Markdown`. For markup you write yourself, use [`Markdown::raw`]:
///
/// ```
/// use laravel::slack::{self, Markdown};
///
/// let deployed = slack::markdown!("*{}* deployed {}", "Taylor", slack::link("https://forge.test/sites/1", "forge.test"));
/// let alert = Markdown::raw("<!here> The deploy failed.");
///
/// assert_eq!(deployed.as_str(), "*Taylor* deployed <https://forge.test/sites/1|forge.test>");
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Markdown(String);

impl Markdown {
    /// Wrap markup to send as it is, such as `<!here>`.
    ///
    /// Never pass text that users wrote to this method.
    pub fn raw(markup: impl Into<String>) -> Self {
        Self(markup.into())
    }

    /// The markup as a string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    #[doc(hidden)]
    #[must_use]
    pub const fn __formatted(markup: String) -> Self {
        Self(markup)
    }
}

/// A value that becomes Slack markdown.
///
/// [`Markdown`] stays as it is. Any other type that implements [`Display`](fmt::Display) has its
/// `&`, `<`, and `>` characters escaped.
pub trait IntoMarkdown {
    /// The value as Slack markdown.
    fn into_markdown(self) -> Markdown;

    /// The value as Slack markdown, formatted by a `markdown!` placeholder's spec, such as
    /// `{total:.2}`, before it's escaped.
    #[doc(hidden)]
    fn __format(self, format: impl FnOnce(&dyn fmt::Display) -> String) -> Markdown
    where
        Self: Sized,
    {
        let _ = format;

        self.into_markdown()
    }
}

impl IntoMarkdown for Markdown {
    fn into_markdown(self) -> Markdown {
        self
    }

    fn __format(self, format: impl FnOnce(&dyn fmt::Display) -> String) -> Markdown {
        Markdown(format(&self.0))
    }
}

impl IntoMarkdown for &Markdown {
    fn into_markdown(self) -> Markdown {
        self.clone()
    }

    fn __format(self, format: impl FnOnce(&dyn fmt::Display) -> String) -> Markdown {
        Markdown(format(&self.0))
    }
}

impl<T: fmt::Display> IntoMarkdown for T {
    fn into_markdown(self) -> Markdown {
        self.__format(|value| value.to_string())
    }

    fn __format(self, format: impl FnOnce(&dyn fmt::Display) -> String) -> Markdown {
        Markdown(escape(&format(&self)))
    }
}

/// Escape the three characters Slack reads as markup, as its formatting guide asks.
pub(super) fn escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            character => escaped.push(character),
        }
    }

    escaped
}

/// Mention a Slack user by their ID, as in `slack::mention("U0123ABC")`.
///
/// Slack notifies the user that the message mentions.
#[must_use]
pub fn mention(user_id: &str) -> Markdown {
    Markdown(format!("<@{}>", link_part(user_id)))
}

/// Link to a URL with a label, as in `slack::link(url, "View invoice")`.
///
/// Laravel escapes the label unless it's [`Markdown`].
#[must_use]
pub fn link(url: &str, label: impl IntoMarkdown) -> Markdown {
    Markdown(format!("<{}|{}>", link_part(url), label.into_markdown().0))
}

/// Show a date and time in each reader's own time zone, such as "Oct 30th at 4:05 PM".
///
/// A client that can't show the local time shows the time in UTC instead.
#[must_use]
pub fn date(timestamp: impl Into<Timestamp>) -> Markdown {
    let timestamp = timestamp.into();
    let fallback = timestamp.strftime("%Y-%m-%d %H:%M UTC");

    Markdown(format!(
        "<!date^{}^{{date_short_pretty}} at {{time}}|{fallback}>",
        timestamp.as_second()
    ))
}

/// Keep a value from closing the `<..>` it sits in or starting a label.
fn link_part(value: &str) -> String {
    value.replace('|', "%7C").replace('<', "%3C").replace('>', "%3E")
}

/// Text for a part of a message, in plain text or markdown.
#[derive(Debug, Clone)]
pub(super) enum Text {
    Plain { text: String },
    Markdown { text: String },
}

impl Text {
    pub(super) fn plain(text: impl Into<String>) -> Self {
        Self::Plain { text: text.into() }
    }

    pub(super) fn markdown(text: impl IntoMarkdown) -> Self {
        Self::Markdown {
            text: text.into_markdown().0,
        }
    }

    pub(super) fn as_str(&self) -> &str {
        match self {
            Self::Plain { text } | Self::Markdown { text } => text,
        }
    }

    pub(super) fn to_json(&self) -> Value {
        match self {
            Self::Plain { text } => json!({ "type": "plain_text", "text": text }),
            Self::Markdown { text } => json!({ "type": "mrkdwn", "text": text }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_values_are_escaped_and_markdown_is_not() {
        let name = "<!channel> & co";

        assert_eq!(name.into_markdown().as_str(), "&lt;!channel&gt; &amp; co");
        assert_eq!(Markdown::raw("<!here>").into_markdown().as_str(), "<!here>");
        assert_eq!(
            link("https://x.test/a|b>c", "<b>").as_str(),
            "<https://x.test/a%7Cb%3Ec|&lt;b&gt;>"
        );
        assert_eq!(mention("U1>").as_str(), "<@U1%3E>");
    }

    #[test]
    fn markdown_applies_format_specs_before_escaping() {
        let (total, name) = (12.5, "<b>");

        assert_eq!(
            crate::slack::markdown!("{total:.2} [{name:>8}] [{:>9}]", Markdown::raw("<!here>")).as_str(),
            "12.50 [     &lt;b&gt;] [  <!here>]"
        );
    }

    #[test]
    fn dates_fall_back_to_utc() {
        let timestamp: Timestamp = "2026-10-30T16:05:00Z".parse().unwrap();

        assert_eq!(
            date(timestamp).as_str(),
            "<!date^1793376300^{date_short_pretty} at {time}|2026-10-30 16:05 UTC>"
        );
    }
}
