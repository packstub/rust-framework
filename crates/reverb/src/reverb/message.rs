//! The messages a connection sends to the server, parsed once as they arrive.

use serde_json::{Map, Value};

use super::frame::PusherError;

/// A message from a connection.
#[derive(Debug, PartialEq)]
pub(super) enum Message {
    /// `pusher:ping`, which the server answers with `pusher:pong`.
    Ping,
    /// `pusher:pong`, the answer to the server's ping.
    Pong,
    /// `pusher:connection_established`, which the server answers by repeating the handshake.
    ConnectionEstablished,
    /// `pusher:subscribe`.
    Subscribe(Subscription),
    /// `pusher:unsubscribe`.
    Unsubscribe { channel: String },
    /// A `client-` event for the other subscribers of a channel.
    ClientEvent(ClientEvent),
    /// An event that isn't a `pusher:` or `client-` event, which the server ignores.
    Ignored,
}

#[derive(Debug, PartialEq)]
pub(super) struct Subscription {
    pub(super) channel: String,
    /// The signature that authorizes a private or presence channel, as `key:signature`.
    pub(super) auth: Option<String>,
    /// The presence member, as the JSON the signature covers.
    pub(super) channel_data: Option<String>,
}

#[derive(Debug, PartialEq)]
pub(super) struct ClientEvent {
    pub(super) event: String,
    pub(super) channel: String,
    /// The whole message as the connection sent it, with `data` decoded.
    pub(super) message: Map<String, Value>,
}

impl Message {
    /// Parses a message, decoding a `data` field that holds JSON as a string.
    pub(super) fn parse(text: &[u8]) -> Result<Self, PusherError> {
        let Ok(Value::Object(mut message)) = serde_json::from_slice::<Value>(text) else {
            return Err(PusherError::InvalidMessage);
        };
        if let Some(data) = message.get_mut("data")
            && let Value::String(encoded) = data
            && let Ok(decoded) = serde_json::from_str::<Value>(encoded)
        {
            *data = decoded;
        }
        let Some(Value::String(event)) = message.get("event") else {
            return Err(PusherError::InvalidMessage);
        };

        match event.strip_prefix("pusher:") {
            Some(event) => Self::pusher(event, message.get("data")),
            None => Self::client(message),
        }
    }

    fn pusher(event: &str, data: Option<&Value>) -> Result<Self, PusherError> {
        let empty = Map::new();
        let data = match data {
            None | Some(Value::Null) => &empty,
            Some(Value::Object(data)) => data,
            Some(_) => return Err(PusherError::InvalidMessage),
        };

        match event {
            "ping" => Ok(Self::Ping),
            "pong" => Ok(Self::Pong),
            "connection_established" => Ok(Self::ConnectionEstablished),
            "subscribe" => {
                let channel = string(data, "channel")?.ok_or(PusherError::InvalidMessage)?;
                let auth = string(data, "auth")?;
                let channel_data = string(data, "channel_data")?;

                Ok(Self::Subscribe(Subscription {
                    channel,
                    auth,
                    channel_data,
                }))
            }
            "unsubscribe" => Ok(Self::Unsubscribe {
                channel: string(data, "channel")?.ok_or(PusherError::InvalidMessage)?,
            }),
            _ => Err(PusherError::InvalidMessage),
        }
    }

    fn client(message: Map<String, Value>) -> Result<Self, PusherError> {
        let Some(Value::String(channel)) = message.get("channel") else {
            return Err(PusherError::InvalidMessage);
        };
        if !matches!(
            message.get("data"),
            None | Some(Value::Null | Value::Object(_) | Value::Array(_))
        ) {
            return Err(PusherError::InvalidMessage);
        }
        let event = message["event"].as_str().unwrap_or_default();
        if !event.starts_with("client-") {
            return Ok(Self::Ignored);
        }

        Ok(Self::ClientEvent(ClientEvent {
            event: event.to_owned(),
            channel: channel.clone(),
            message,
        }))
    }
}

/// The string field `key`, or `None` when it's missing or `null`.
fn string(data: &Map<String, Value>, key: &str) -> Result<Option<String>, PusherError> {
    match data.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(PusherError::InvalidMessage),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn parse(message: &Value) -> Result<Message, PusherError> {
        Message::parse(message.to_string().as_bytes())
    }

    #[test]
    fn parses_subscriptions_with_their_authorization() {
        assert_eq!(
            parse(&json!({
                "event": "pusher:subscribe",
                "data": { "channel": "presence-team.1", "auth": "key:abc", "channel_data": "{\"user_id\":1}" },
            })),
            Ok(Message::Subscribe(Subscription {
                channel: "presence-team.1".into(),
                auth: Some("key:abc".into()),
                channel_data: Some("{\"user_id\":1}".into()),
            }))
        );
    }

    #[test]
    fn decodes_data_sent_as_a_json_string() {
        let Ok(Message::ClientEvent(event)) = parse(&json!({
            "event": "client-typing",
            "channel": "private-chat",
            "data": "{\"name\":\"Taylor\"}",
        })) else {
            panic!("expected a client event");
        };

        assert_eq!(event.message["data"], json!({ "name": "Taylor" }));
    }

    #[test]
    fn rejects_malformed_messages_and_ignores_unknown_events() {
        for message in [
            json!("ping"),
            json!({ "data": {} }),
            json!({ "event": "pusher:subscribe" }),
            json!({ "event": "pusher:subscribe", "data": { "channel": 5 } }),
            json!({ "event": "pusher:subscribe", "data": { "channel": "presence-a", "channel_data": 5 } }),
            json!({ "event": "pusher:unknown" }),
            json!({ "event": "client-typing" }),
            json!({ "event": "client-typing", "channel": "private-a", "data": 5 }),
        ] {
            assert_eq!(parse(&message), Err(PusherError::InvalidMessage), "{message}");
        }

        assert_eq!(
            parse(&json!({ "event": "typing", "channel": "a" })),
            Ok(Message::Ignored)
        );
    }
}
