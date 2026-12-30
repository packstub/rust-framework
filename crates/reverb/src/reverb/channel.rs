//! A channel and its subscribers.

use std::borrow::Borrow;
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use indexmap::IndexMap;
use serde::{Serialize, Serializer};
use serde_json::{Map, Value};

use super::connection::Outbox;
use super::frame::{self, Frame};

/// The next socket ID's sequence number, which keeps every ID the process hands out unique.
static SEQUENCE: AtomicU64 = AtomicU64::new(1);

/// A connection's socket ID, such as `123456.654321`.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct SocketId(Arc<str>);

impl SocketId {
    /// A new ID, in the `digits.digits` form that Pusher clients send back in `X-Socket-ID`: a
    /// random number, then a sequence number no other connection of this process has.
    pub(super) fn unique() -> Self {
        let random = getrandom::u64().expect("the operating system provides random numbers") % 1_000_000_000 + 1;
        let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);

        Self(format!("{random}.{sequence}").into())
    }

    pub(super) fn as_str(&self) -> &str {
        &self.0
    }
}

impl Borrow<str> for SocketId {
    fn borrow(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for SocketId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Who may subscribe to a channel, decided by its name's prefix.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    /// Anyone.
    Public,
    /// Connections the application authorized, for a channel whose name starts with `private`.
    Private,
    /// Connections the application authorized as a member, for a channel whose name starts with
    /// `presence`. Subscribers learn who else is subscribed.
    Presence,
}

/// Whether a channel replays its latest event to new subscribers.
#[derive(Debug)]
enum Cache {
    /// The channel doesn't replay events.
    Off,
    /// The channel replays events, but hasn't had one yet.
    Empty,
    /// The latest event, which new subscribers receive.
    Event(Frame),
}

/// A connection's subscription to a channel.
#[derive(Debug)]
pub(super) struct Subscriber {
    outbox: Outbox,
    /// The subscription's `channel_data`: for a presence channel, the member's `user_id` and
    /// `user_info`.
    pub(super) data: Map<String, Value>,
    /// The `user_id` in `data`, as [`user_key`] compares it.
    user: Option<String>,
}

impl Subscriber {
    pub(super) fn new(outbox: Outbox, data: Map<String, Value>) -> Self {
        let mut subscriber = Self {
            outbox,
            data,
            user: None,
        };
        subscriber.user = subscriber.user_id().map(user_key);

        subscriber
    }

    pub(super) fn user_id(&self) -> Option<&Value> {
        self.data
            .get("user_id")
            .filter(|id| !matches!(id, Value::Null | Value::Array(_) | Value::Object(_)))
    }
}

/// Compares user IDs by their text, so the number `1` and the string `"1"` name the same user.
pub(super) fn user_key(id: &Value) -> String {
    match id {
        Value::String(id) => id.clone(),
        id => id.to_string(),
    }
}

#[derive(Debug)]
pub(super) struct Channel {
    pub(super) kind: Kind,
    cache: Cache,
    subscribers: IndexMap<SocketId, Subscriber>,
    /// A presence channel's members by user ID, in the order they joined, each with its
    /// connections in the order they subscribed. A member's first connection stands for them.
    members: IndexMap<String, Vec<SocketId>>,
    /// How many of a presence channel's subscribers have no user ID.
    anonymous: usize,
}

impl Channel {
    pub(super) fn new(name: &str) -> Self {
        let cached =
            name.starts_with("cache") || name.starts_with("private-cache-") || name.starts_with("presence-cache-");

        Self {
            kind: Self::kind_of(name),
            cache: if cached { Cache::Empty } else { Cache::Off },
            subscribers: IndexMap::new(),
            members: IndexMap::new(),
            anonymous: 0,
        }
    }

    pub(super) fn kind_of(name: &str) -> Kind {
        if name.starts_with("private") {
            Kind::Private
        } else if name.starts_with("presence") {
            Kind::Presence
        } else {
            Kind::Public
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.subscribers.is_empty()
    }

    /// Adds `socket`'s subscription, replacing one it already has. Returns whether the
    /// subscriber joins a presence channel as a new member, which the other members are told.
    pub(super) fn subscribe(&mut self, socket: SocketId, subscriber: Subscriber) -> bool {
        self.unsubscribe(&socket);
        let joins = self.kind == Kind::Presence
            && match &subscriber.user {
                Some(user) => {
                    let sockets = self.members.entry(user.clone()).or_default();
                    sockets.push(socket.clone());
                    sockets.len() == 1
                }
                None => {
                    self.anonymous += 1;
                    true
                }
            };
        self.subscribers.insert(socket, subscriber);

        joins
    }

    /// Removes `socket`'s subscription. Returns the subscriber's user ID when it was a presence
    /// member's last connection, so the member has left.
    pub(super) fn unsubscribe(&mut self, socket: &SocketId) -> Option<Value> {
        let subscriber = self.subscribers.swap_remove(socket)?;
        if self.kind != Kind::Presence {
            return None;
        }
        let Some(user) = &subscriber.user else {
            self.anonymous -= 1;
            return None;
        };

        let sockets = self.members.get_mut(user).expect("a member's connections are listed");
        sockets.retain(|other| other != socket);
        if !sockets.is_empty() {
            return None;
        }
        self.members.shift_remove(user);

        subscriber.user_id().cloned()
    }

    /// Queues `frame` for each subscriber other than `except`, and returns how many it reached.
    pub(super) fn broadcast(&self, frame: &Frame, except: Option<&str>) -> usize {
        let skipped = except.and_then(|socket| self.subscribers.get_index_of(socket));
        for (index, subscriber) in self.subscribers.values().enumerate() {
            if Some(index) != skipped {
                subscriber.outbox.send(frame.clone());
            }
        }

        self.subscribers.len() - usize::from(skipped.is_some())
    }

    /// Asks each connection subscribed as `user` to close.
    pub(super) fn close_user(&self, user: &str) {
        for subscriber in self.subscribers.values() {
            if subscriber.user.as_deref() == Some(user) {
                subscriber.outbox.close();
            }
        }
    }

    /// Each member, by their first connection's subscription.
    fn members(&self) -> impl Iterator<Item = (&str, &Subscriber)> {
        self.members
            .iter()
            .map(|(user, sockets)| (user.as_str(), &self.subscribers[&sockets[0]]))
    }

    pub(super) fn user_ids(&self) -> Vec<Value> {
        self.members()
            .filter_map(|(_, member)| member.user_id().cloned())
            .collect()
    }

    /// The `data` of `pusher_internal:subscription_succeeded`, as JSON: the members of a
    /// presence channel, or an empty object for other channels.
    pub(super) fn subscription_data(&self) -> String {
        if self.kind != Kind::Presence {
            return "{}".to_owned();
        }

        frame::json(&Roster::of(self))
    }

    /// Remembers `frame` for later subscribers, if this is a cache channel.
    pub(super) fn remember(&mut self, frame: &Frame) {
        if !matches!(self.cache, Cache::Off) {
            self.cache = Cache::Event(frame.clone());
        }
    }

    /// What a cache channel sends a new subscriber: its latest event, or a `pusher:cache_miss`.
    /// `None` for other channels.
    pub(super) fn replay(&self, name: &str) -> Option<Frame> {
        match &self.cache {
            Cache::Off => None,
            Cache::Empty => Some(frame::cache_miss(name)),
            Cache::Event(frame) => Some(frame.clone()),
        }
    }

    /// The channel's details that `info` asks for, from `occupied`, `user_count`,
    /// `subscription_count`, and `cache`.
    pub(super) fn info(&self, info: &Info) -> Map<String, Value> {
        let mut details = Map::new();
        if info.wants("occupied") {
            details.insert("occupied".into(), (!self.is_empty()).into());
        }
        if info.wants("user_count") && self.kind == Kind::Presence {
            details.insert("user_count".into(), self.members.len().into());
        }
        if info.wants("subscription_count") && self.kind != Kind::Presence {
            details.insert("subscription_count".into(), self.subscribers.len().into());
        }
        if info.wants("cache")
            && let Cache::Event(frame) = &self.cache
            && let Ok(event) = serde_json::from_str::<Value>(frame.as_str())
        {
            details.insert("cache".into(), event);
        }

        details
    }
}

/// A presence channel's member list, as `{"presence":{"count":…,"ids":[…],"hash":{…}}}`.
#[derive(Serialize)]
struct Roster<'a> {
    presence: Members<'a>,
}

#[derive(Serialize)]
struct Members<'a> {
    count: usize,
    ids: Vec<&'a Value>,
    hash: IndexMap<&'a str, UserInfo<'a>>,
}

/// A member's `user_info`, or an empty object when they have none.
struct UserInfo<'a>(Option<&'a Value>);

impl Serialize for UserInfo<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap as _;

        match self.0 {
            Some(info) => info.serialize(serializer),
            None => serializer.serialize_map(Some(0))?.end(),
        }
    }
}

impl<'a> Roster<'a> {
    fn of(channel: &'a Channel) -> Self {
        // A subscriber without a user ID makes the member list unknowable, so it's empty...
        let listed = if channel.anonymous > 0 {
            0
        } else {
            channel.members.len()
        };
        let members = || channel.members().take(listed);

        Self {
            presence: Members {
                count: listed,
                ids: members().filter_map(|(_, member)| member.user_id()).collect(),
                hash: members()
                    .map(|(user, member)| {
                        (
                            user,
                            UserInfo(member.data.get("user_info").filter(|info| !info.is_null())),
                        )
                    })
                    .collect(),
            },
        }
    }
}

/// The comma-separated attributes an HTTP API request asks about channels, such as
/// `user_count,subscription_count`.
#[derive(Debug, Default)]
pub(super) struct Info(Vec<String>);

impl Info {
    pub(super) fn parse(info: &str) -> Self {
        Self(info.split(',').map(|attribute| attribute.trim().to_owned()).collect())
    }

    pub(super) fn with(mut self, attribute: &str) -> Self {
        self.0.push(attribute.to_owned());

        self
    }

    fn wants(&self, attribute: &str) -> bool {
        self.0.iter().any(|wanted| wanted == attribute)
    }
}

/// The details of a channel that has no subscribers, and so doesn't exist.
pub(super) fn vacant_info(info: &Info) -> Map<String, Value> {
    let mut details = Map::new();
    if info.wants("occupied") {
        details.insert("occupied".into(), false.into());
    }

    details
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn subscribe(channel: &mut Channel, socket: &str, data: Value) -> bool {
        let Value::Object(data) = data else {
            panic!("expected an object");
        };

        channel.subscribe(SocketId(socket.into()), Subscriber::new(Outbox::new().0, data))
    }

    fn subscription_data(channel: &Channel) -> Value {
        serde_json::from_str(&channel.subscription_data()).expect("the member list is JSON")
    }

    #[test]
    fn names_choose_the_kind_and_cache() {
        let cases = [
            ("orders", Kind::Public, false),
            ("private-orders.1", Kind::Private, false),
            ("presence-team.1", Kind::Presence, false),
            ("cache-prices", Kind::Public, true),
            ("private-cache-prices", Kind::Private, true),
            ("presence-cache-room", Kind::Presence, true),
        ];

        for (name, kind, cached) in cases {
            let channel = Channel::new(name);
            assert_eq!(channel.kind, kind, "{name}");
            assert_eq!(channel.replay(name).is_some(), cached, "{name}");
        }
    }

    #[test]
    fn presence_lists_each_user_once_by_their_first_subscription() {
        let mut channel = Channel::new("presence-team.1");
        assert!(subscribe(
            &mut channel,
            "1.1",
            json!({ "user_id": 7, "user_info": { "name": "Taylor" } }),
        ));
        assert!(subscribe(&mut channel, "2.2", json!({ "user_id": "9" })));
        assert!(!subscribe(
            &mut channel,
            "3.3",
            json!({ "user_id": "7", "user_info": { "name": "Other tab" } }),
        ));

        assert_eq!(
            subscription_data(&channel),
            json!({ "presence": {
                "count": 2,
                "ids": [7, "9"],
                "hash": { "7": { "name": "Taylor" }, "9": {} },
            } })
        );
        let info = channel.info(&Info::parse("user_count,subscription_count"));
        assert_eq!(Value::Object(info), json!({ "user_count": 2 }));
    }

    #[test]
    fn a_member_leaves_with_their_last_connection_and_their_next_one_stands_for_them() {
        let mut channel = Channel::new("presence-team.1");
        subscribe(&mut channel, "1.1", json!({ "user_id": 7, "user_info": { "tab": 1 } }));
        subscribe(&mut channel, "2.2", json!({ "user_id": 9 }));
        subscribe(
            &mut channel,
            "3.3",
            json!({ "user_id": "7", "user_info": { "tab": 2 } }),
        );

        assert_eq!(channel.unsubscribe(&SocketId("1.1".into())), None);
        assert_eq!(
            subscription_data(&channel),
            json!({ "presence": { "count": 2, "ids": ["7", 9], "hash": { "7": { "tab": 2 }, "9": {} } } })
        );
        assert_eq!(channel.unsubscribe(&SocketId("3.3".into())), Some(json!("7")));
        assert_eq!(channel.unsubscribe(&SocketId("3.3".into())), None);
        assert_eq!(channel.user_ids(), [json!(9)]);
    }

    #[test]
    fn a_subscriber_without_a_user_id_empties_the_member_list() {
        let mut channel = Channel::new("presence-team.1");
        subscribe(&mut channel, "1.1", json!({ "user_id": 7 }));
        subscribe(&mut channel, "2.2", json!({}));

        assert_eq!(
            subscription_data(&channel),
            json!({ "presence": { "count": 0, "ids": [], "hash": {} } })
        );

        channel.unsubscribe(&SocketId("2.2".into()));
        assert_eq!(
            subscription_data(&channel),
            json!({ "presence": { "count": 1, "ids": [7], "hash": { "7": {} } } })
        );
    }
}
