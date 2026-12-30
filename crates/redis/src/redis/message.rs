use std::borrow::Cow;

use ::redis::Msg;
use serde::Serialize;
use serde::de::DeserializeOwned;

/// A message received on a [subscription](super::Connection::subscribe).
///
/// ```no_run
/// # #[derive(serde::Deserialize)] struct OrderShipped { id: u64 }
/// # async fn example() -> laravel::Result<()> {
/// use laravel::stream::StreamExt;
/// use laravel::redis;
///
/// let mut messages = redis::default_connection()?.subscribe("orders").await?;
/// while let Some(message) = messages.next().await {
///     let order: OrderShipped = message.json()?;
/// }
/// # Ok(()) }
/// ```
#[derive(Debug, Clone)]
pub struct Message {
    channel: String,
    pattern: Option<String>,
    body: Vec<u8>,
}

impl Message {
    /// The channel the message was published on.
    pub fn channel(&self) -> &str {
        &self.channel
    }

    /// The pattern that matched the channel, for a [pattern subscription](super::Connection::psubscribe).
    pub fn pattern(&self) -> Option<&str> {
        self.pattern.as_deref()
    }

    /// The message as it was published.
    pub fn body(&self) -> &[u8] {
        &self.body
    }

    /// The message as text, replacing invalid UTF-8 with `�`.
    pub fn text(&self) -> Cow<'_, str> {
        String::from_utf8_lossy(&self.body)
    }

    /// Deserialize the message from JSON, as [`publish`](super::Connection::publish) sends structs and collections.
    /// `publish` sends a string as it is, not as JSON, so read a string with [`text`](Self::text).
    ///
    /// # Errors
    ///
    /// Fails when the message isn't JSON, or doesn't match `T`.
    pub fn json<T: DeserializeOwned>(&self) -> crate::Result<T> {
        Ok(serde_json::from_slice(&self.body)?)
    }

    pub(super) fn from_msg(message: &Msg) -> Self {
        Self {
            channel: message.get_channel_name().to_owned(),
            pattern: message.from_pattern().then(|| message.get_pattern().ok()).flatten(),
            body: message.get_payload_bytes().to_vec(),
        }
    }
}

pub(super) fn body(value: impl Serialize) -> serde_json::Result<String> {
    Ok(match serde_json::to_value(value)? {
        serde_json::Value::String(text) => text,
        other => other.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Serialize)]
    struct OrderShipped {
        id: u64,
        items: Vec<&'static str>,
    }

    #[derive(Serialize)]
    enum Status {
        Shipped,
    }

    #[test]
    fn publishes_primitives_as_they_are_and_structs_as_json() {
        assert_eq!(body("shipped").unwrap(), "shipped");
        assert_eq!(body(String::from("a \"quoted\" word")).unwrap(), "a \"quoted\" word");
        assert_eq!(body(42).unwrap(), "42");
        assert_eq!(body(-1.5).unwrap(), "-1.5");
        assert_eq!(body(true).unwrap(), "true");
        assert_eq!(body('x').unwrap(), "x");
        assert_eq!(body(Status::Shipped).unwrap(), "Shipped");

        let order = OrderShipped {
            id: 7,
            items: vec!["book"],
        };
        assert_eq!(body(&order).unwrap(), r#"{"id":7,"items":["book"]}"#);
        assert_eq!(body(["a", "b"]).unwrap(), r#"["a","b"]"#);
        assert_eq!(body(None::<u64>).unwrap(), "null");
    }
}
