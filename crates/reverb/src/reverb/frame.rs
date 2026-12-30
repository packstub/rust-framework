//! The messages the server sends over a connection, in the Pusher protocol's format.
//!
//! An event's `data` is itself JSON, encoded as a string inside the message, which is how Pusher
//! clients such as `pusher-js` read it.

use axum::extract::ws::Utf8Bytes;
use serde::Serialize;
use serde_json::{Map, Value, json};

/// A message ready to send. Cloning one is cheap, so a broadcast encodes its message once for
/// every connection it reaches.
pub(super) type Frame = Utf8Bytes;

#[derive(Serialize)]
struct Envelope<'a> {
    event: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    data: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    channel: Option<&'a str>,
}

/// Encodes a message whose `data`, if it has one, is already encoded as JSON.
fn encode(event: &str, data: Option<&str>, channel: Option<&str>) -> Frame {
    json(&Envelope { event, data, channel }).into()
}

/// Encodes `value` as JSON.
pub(super) fn json(value: &impl Serialize) -> String {
    serde_json::to_string(value).expect("the server's messages always serialize")
}

pub(super) fn connection_established(socket_id: &str, activity_timeout: u64) -> Frame {
    let data = json!({ "socket_id": socket_id, "activity_timeout": activity_timeout });

    encode("pusher:connection_established", Some(&json(&data)), None)
}

pub(super) fn ping() -> Frame {
    encode("pusher:ping", None, None)
}

pub(super) fn pong() -> Frame {
    encode("pusher:pong", None, None)
}

/// The answer to a subscription, with the channel's `data` already encoded.
pub(super) fn subscription_succeeded(channel: &str, data: &str) -> Frame {
    encode("pusher_internal:subscription_succeeded", Some(data), Some(channel))
}

/// The answer to a subscription the server refuses without closing the connection, such as one
/// over the connection's channel limit.
pub(super) fn subscription_error(channel: &str, kind: &str, error: &str) -> Frame {
    let data = json!({ "type": kind, "error": error, "status": 4300 });

    encode("pusher:subscription_error", Some(&json(&data)), Some(channel))
}

/// The answer to a subscription to a cache channel that has no event to replay yet.
pub(super) fn cache_miss(channel: &str) -> Frame {
    encode("pusher:cache_miss", None, Some(channel))
}

pub(super) fn member_added(channel: &str, member: &Map<String, Value>) -> Frame {
    encode("pusher_internal:member_added", Some(&json(member)), Some(channel))
}

pub(super) fn member_removed(channel: &str, user_id: &Value) -> Frame {
    encode(
        "pusher_internal:member_removed",
        Some(&json(&json!({ "user_id": user_id }))),
        Some(channel),
    )
}

/// An event the application published, whose `data` the application already encoded.
pub(super) fn event(name: &str, data: &str, channel: &str) -> Frame {
    encode(name, Some(data), Some(channel))
}

/// A client event, which carries its `data` as JSON rather than as an encoded string.
pub(super) fn client_event(event: &Map<String, Value>) -> Frame {
    json(event).into()
}

/// An error the server reports to a connection with a `pusher:error` message. Codes from 4000 to
/// 4099 tell Pusher clients not to reconnect, and codes from 4200 to 4299 tell them to reconnect
/// right away.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PusherError {
    /// The connection named an application key the server doesn't serve.
    UnknownApplication,
    /// The application already holds its maximum number of connections.
    OverConnectionQuota,
    /// The subscription's `auth` signature doesn't match the channel.
    Unauthorized,
    /// The connection's `Origin` isn't one of the application's allowed origins.
    OriginNotAllowed,
    /// The connection sent a client event to a channel it isn't subscribed to.
    NotAMember,
    /// The message isn't JSON, or doesn't have the fields its event needs.
    InvalidMessage,
    /// The connection didn't answer the server's ping.
    PongNotReceived,
    /// The application doesn't accept client events.
    ClientEventsDisabled,
    /// The connection sent more messages than its rate limit allows.
    RateLimited,
}

impl PusherError {
    pub(crate) fn code(self) -> u16 {
        match self {
            Self::UnknownApplication => 4001,
            Self::OverConnectionQuota => 4004,
            Self::Unauthorized | Self::OriginNotAllowed | Self::NotAMember => 4009,
            Self::InvalidMessage => 4200,
            Self::PongNotReceived => 4201,
            Self::ClientEventsDisabled | Self::RateLimited => 4301,
        }
    }

    pub(crate) fn message(self) -> &'static str {
        match self {
            Self::UnknownApplication => "Application does not exist",
            Self::OverConnectionQuota => "Application is over connection quota",
            Self::Unauthorized => "Connection is unauthorized",
            Self::OriginNotAllowed => "Origin not allowed",
            Self::NotAMember => "The client is not a member of the specified channel.",
            Self::InvalidMessage => "Invalid message format",
            Self::PongNotReceived => "Pong reply not received in time",
            Self::ClientEventsDisabled => "The app does not have client messaging enabled.",
            Self::RateLimited => "Rate limit exceeded",
        }
    }

    pub(super) fn frame(self) -> Frame {
        let data = json!({ "code": self.code(), "message": self.message() });

        encode("pusher:error", Some(&json(&data)), None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_data_as_a_json_string_and_omits_empty_fields() {
        assert_eq!(
            connection_established("1.2", 30).as_str(),
            r#"{"event":"pusher:connection_established","data":"{\"socket_id\":\"1.2\",\"activity_timeout\":30}"}"#
        );
        assert_eq!(pong().as_str(), r#"{"event":"pusher:pong"}"#);
        assert_eq!(
            cache_miss("cache-prices").as_str(),
            r#"{"event":"pusher:cache_miss","channel":"cache-prices"}"#
        );
        assert_eq!(
            PusherError::InvalidMessage.frame().as_str(),
            r#"{"event":"pusher:error","data":"{\"code\":4200,\"message\":\"Invalid message format\"}"}"#
        );
        assert_eq!(
            event("OrderShipped", r#"{"id":1}"#, "orders").as_str(),
            r#"{"event":"OrderShipped","data":"{\"id\":1}","channel":"orders"}"#
        );
    }
}
