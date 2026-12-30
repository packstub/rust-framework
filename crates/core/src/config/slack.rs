//! The `slack` configuration section, which holds your Slack app's bot token, signing secret, and
//! OAuth client credentials.

use std::fmt;
use std::time::Duration;

use super::Section;
use crate::time::ExactDuration;

/// The application's Slack credentials and request timeout.
///
/// | Field | Variable | Default |
/// | --- | --- | --- |
/// | `bot_token` | `SLACK_BOT_TOKEN`, or `SLACK_BOT_USER_OAUTH_TOKEN` when it isn't set | None |
/// | `signing_secret` | `SLACK_SIGNING_SECRET` | None |
/// | `client_id` | `SLACK_CLIENT_ID` | None |
/// | `client_secret` | `SLACK_CLIENT_SECRET` | None |
///
/// A [route](crate::slack::Route) with its own token, such as one from a workspace that
/// installed your app, uses that token instead of `bot_token`. The `Debug` output never includes
/// `bot_token`, `signing_secret`, or `client_secret`.
///
/// ```
/// use laravel::config::Env;
/// use laravel::config::slack::Slack;
///
/// let slack = Slack::from_env(&Env::from_iter([("SLACK_BOT_TOKEN", "xoxb-1")]));
///
/// assert_eq!(slack.bot_token.as_deref(), Some("xoxb-1"));
/// ```
#[derive(Clone, Section)]
pub struct Slack {
    /// The bot token that posts messages to channel routes that don't have their own token.
    #[env("SLACK_BOT_TOKEN", "SLACK_BOT_USER_OAUTH_TOKEN")]
    pub bot_token: Option<String>,
    /// The secret that [`slack::interactions`](crate::slack::interactions) uses to check each
    /// request's signature.
    #[env("SLACK_SIGNING_SECRET")]
    pub signing_secret: Option<String>,
    /// Your Slack app's OAuth client ID, used by [`slack::authorize_url`](crate::slack::authorize_url)
    /// and [`slack::install`](crate::slack::install).
    #[env("SLACK_CLIENT_ID")]
    pub client_id: Option<String>,
    /// Your Slack app's OAuth client secret, used by [`slack::install`](crate::slack::install).
    #[env("SLACK_CLIENT_SECRET")]
    pub client_secret: Option<String>,
    /// How long one request to Slack may take. The default is ten seconds.
    #[section(default = ExactDuration::new(Duration::from_secs(10)))]
    pub timeout: ExactDuration,
}

impl fmt::Debug for Slack {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redacted = |secret: &Option<String>| secret.as_ref().map(|_| "[redacted]");
        f.debug_struct("Slack")
            .field("bot_token", &redacted(&self.bot_token))
            .field("signing_secret", &redacted(&self.signing_secret))
            .field("client_id", &self.client_id)
            .field("client_secret", &redacted(&self.client_secret))
            .field("timeout", &self.timeout)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Env;

    #[test]
    fn the_bot_token_falls_back_to_the_oauth_token_variable() {
        let fallback = Slack::from_env(&Env::from_iter([("SLACK_BOT_USER_OAUTH_TOKEN", "xoxb-fallback")]));
        let both = Slack::from_env(&Env::from_iter([
            ("SLACK_BOT_TOKEN", "xoxb-new"),
            ("SLACK_BOT_USER_OAUTH_TOKEN", "xoxb-fallback"),
            ("SLACK_SIGNING_SECRET", "shh"),
            ("SLACK_CLIENT_ID", "123.456"),
            ("SLACK_CLIENT_SECRET", "oauth-secret"),
        ]));

        assert_eq!(fallback.bot_token.as_deref(), Some("xoxb-fallback"));
        assert_eq!(both.bot_token.as_deref(), Some("xoxb-new"));
        assert_eq!(both.client_id.as_deref(), Some("123.456"));
        assert_eq!(both.client_secret.as_deref(), Some("oauth-secret"));
        let debug = format!("{both:?}");
        assert!(debug.contains("123.456"));
        assert!(!debug.contains("xoxb") && !debug.contains("shh") && !debug.contains("oauth-secret"));
    }
}
