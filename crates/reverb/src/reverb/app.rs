//! One application's open connections and channels.
//!
//! Each channel has its own lock, held only to change its subscribers and queue its messages,
//! so connections on different channels never wait for each other. Holding a channel's lock
//! while queueing its messages keeps each change atomic: a new presence member either appears in
//! a subscriber's member list or reaches it as `member_added`, never both, and the subscribers of
//! a channel receive its messages in the order the server handled them.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use serde_json::{Map, Value};

use super::channel::{Channel, Info, Kind, SocketId, Subscriber, vacant_info};
use super::connection::Outbox;
use super::frame::{self, Frame, PusherError};
use super::message::{ClientEvent, Subscription};
use super::shards::Shards;
use super::{Activity, Log};
use crate::config::reverb::{App as Settings, ClientEvents};
use crate::crypt::hmac;

/// The longest channel name a connection may subscribe to.
const MAX_CHANNEL_NAME: usize = 164;

/// A channel that connections share, behind its own lock.
type SharedChannel = Arc<Mutex<Channel>>;

fn lock(channel: &Mutex<Channel>) -> MutexGuard<'_, Channel> {
    channel.lock().unwrap_or_else(PoisonError::into_inner)
}

/// An application's connections and channels.
pub(super) struct App {
    pub(super) settings: Settings,
    /// The channels with subscribers, by name. A channel's lock is only ever taken after its
    /// shard's, or with no shard locked.
    channels: Shards<String, SharedChannel>,
    /// How many connections are open.
    connections: AtomicUsize,
    /// How many connections are subscribed to at least one channel.
    subscribed: AtomicUsize,
    pub(super) log: Log,
}

impl App {
    pub(super) fn new(settings: Settings, log: Log) -> Self {
        Self {
            settings,
            channels: Shards::new(),
            connections: AtomicUsize::new(0),
            subscribed: AtomicUsize::new(0),
            log,
        }
    }

    /// Admits a new connection, whose messages go to `outbox`, and queues its
    /// `pusher:connection_established` message.
    pub(super) fn open(self: &Arc<Self>, outbox: Outbox) -> Result<Session, PusherError> {
        let admitted = match self.settings.max_connections {
            Some(max) => self
                .connections
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |open| {
                    (open < max).then_some(open + 1)
                })
                .is_ok(),
            None => {
                self.connections.fetch_add(1, Ordering::Relaxed);
                true
            }
        };
        if !admitted {
            return Err(PusherError::OverConnectionQuota);
        }

        let id = SocketId::unique();
        outbox.send(frame::connection_established(
            id.as_str(),
            self.settings.activity_timeout.as_secs(),
        ));
        self.log.record(|| Activity::Opened { socket: id.clone() });

        Ok(Session {
            app: Arc::clone(self),
            id,
            outbox,
            channels: HashMap::new(),
        })
    }

    /// Runs `f` on the channel named `name`, which it creates if it doesn't exist, and returns
    /// the channel.
    fn enter(&self, name: &str, f: impl FnOnce(&mut Channel)) -> SharedChannel {
        let mut shard = self.channels.lock(name);
        let channel = match shard.get(name) {
            Some(channel) => Arc::clone(channel),
            None => {
                let channel = Arc::new(Mutex::new(Channel::new(name)));
                shard.insert(name.to_owned(), Arc::clone(&channel));
                channel
            }
        };
        // Lock the channel before the shard lets go of it, so it can't be forgotten first...
        let mut locked = lock(&channel);
        drop(shard);
        f(&mut locked);
        drop(locked);

        channel
    }

    /// Runs `f` on the channel named `name`, if it has subscribers.
    fn with<R>(&self, name: &str, f: impl FnOnce(&mut Channel) -> R) -> Option<R> {
        let channel = Arc::clone(self.channels.lock(name).get(name)?);
        let mut channel = lock(&channel);

        (!channel.is_empty()).then(|| f(&mut channel))
    }

    /// Removes `socket` from `channel`, telling the channel's other members when a presence
    /// member's last connection leaves, and forgets the channel once it's empty.
    fn leave(&self, socket: &SocketId, name: &str, channel: &SharedChannel) {
        let mut locked = lock(channel);
        if let Some(user_id) = locked.unsubscribe(socket) {
            locked.broadcast(&frame::member_removed(name, &user_id), None);
        }
        if !locked.is_empty() {
            return;
        }
        drop(locked);

        // Lock the shard first, as everything else does, then check the channel is still empty...
        // and wasn't already forgotten and replaced...
        let mut shard = self.channels.lock(name);
        if shard.get(name).is_some_and(|current| Arc::ptr_eq(current, channel)) && lock(channel).is_empty() {
            shard.remove(name);
        }
    }

    /// Checks a private or presence subscription's signature, which the application's channel
    /// authorization endpoint made with the secret.
    fn authorize(
        &self,
        socket: &SocketId,
        channel: &str,
        auth: Option<&str>,
        channel_data: Option<&str>,
    ) -> Result<(), PusherError> {
        let signature = auth.map_or("", |auth| auth.split_once(':').map_or(auth, |(_, signature)| signature));
        let mut message = vec![socket.as_str(), ":", channel];
        if let Some(data) = channel_data {
            message.extend([":", data]);
        }

        hmac::verify(self.settings.secret.as_bytes(), message, signature)
            .then_some(())
            .ok_or(PusherError::Unauthorized)
    }

    /// Sends an event the application published to the subscribers of each channel, except the
    /// connection with the socket ID `except`.
    pub(super) fn publish(&self, event: &str, data: &str, channels: &[String], except: Option<&str>) {
        // Cache channels replay the application's events, not the server's own...
        let remembered = !event.starts_with("pusher_internal:");
        for name in channels {
            let frame = frame::event(event, data, name);
            let Some(recipients) = self.with(name, |channel| {
                if remembered {
                    channel.remember(&frame);
                }
                channel.broadcast(&frame, except)
            }) else {
                continue;
            };

            self.log.record(|| Activity::Published {
                event: event.to_owned(),
                channel: name.clone(),
                recipients,
            });
        }
    }

    /// The details of each named channel.
    pub(super) fn info(&self, channels: &[String], info: &Info) -> Map<String, Value> {
        channels
            .iter()
            .map(|name| (name.clone(), self.channel_info(name, info)))
            .collect()
    }

    pub(super) fn channel_info(&self, name: &str, info: &Info) -> Value {
        let details = self
            .with(name, |channel| channel.info(info))
            .unwrap_or_else(|| vacant_info(info));
        Value::Object(details)
    }

    /// The details of each channel with subscribers whose name starts with `prefix`.
    pub(super) fn channels(&self, prefix: &str, info: &Info) -> Map<String, Value> {
        let mut channels = Map::new();
        self.channels.for_each(|name, channel| {
            let channel = lock(channel);
            if name.starts_with(prefix) && !channel.is_empty() {
                channels.insert(name.clone(), Value::Object(channel.info(info)));
            }
        });
        channels.sort_keys();

        channels
    }

    /// The user IDs subscribed to a presence channel.
    pub(super) fn users(&self, channel: &str) -> Result<Vec<Value>, UsersError> {
        self.with(channel, |channel| match channel.kind {
            Kind::Presence => Ok(channel.user_ids()),
            Kind::Public | Kind::Private => Err(UsersError::NotPresence),
        })
        .unwrap_or(Err(UsersError::NotFound))
    }

    /// How many connections are subscribed to at least one channel.
    pub(super) fn subscribed_connections(&self) -> usize {
        self.subscribed.load(Ordering::Relaxed)
    }

    /// Closes every connection subscribed as the user `user_id`.
    pub(super) fn terminate_user(&self, user_id: &str) {
        self.channels.for_each(|_, channel| lock(channel).close_user(user_id));
    }
}

/// Why the users of a channel can't be listed.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum UsersError {
    NotFound,
    NotPresence,
}

/// An open connection's place in its application: its socket ID and its subscriptions. Dropping
/// the session unsubscribes the connection from its channels.
pub(super) struct Session {
    app: Arc<App>,
    id: SocketId,
    outbox: Outbox,
    channels: HashMap<String, Membership>,
}

/// A connection's subscription to a channel, which keeps the channel open.
struct Membership {
    channel: SharedChannel,
    /// The user ID the subscription's `channel_data` names.
    user_id: Option<Value>,
}

impl Session {
    pub(super) fn id(&self) -> &SocketId {
        &self.id
    }

    pub(super) fn app(&self) -> &App {
        &self.app
    }

    /// Queues `frame` for this connection, behind the messages already waiting for it.
    pub(super) fn send(&self, frame: Frame) {
        self.outbox.send(frame);
    }

    pub(super) fn subscribe(&mut self, subscription: Subscription) -> Result<(), PusherError> {
        let Subscription {
            channel: name,
            auth,
            channel_data,
        } = subscription;
        if name.chars().count() > MAX_CHANNEL_NAME {
            self.send(frame::subscription_error(
                &name,
                "InvalidChannelName",
                "Channel name is too long",
            ));
            return Ok(());
        }
        let kind = Channel::kind_of(&name);
        if kind != Kind::Public {
            self.app
                .authorize(&self.id, &name, auth.as_deref(), channel_data.as_deref())?;
        }
        if !self.channels.contains_key(&name) && self.channels.len() >= self.app.settings.max_channels_per_connection {
            self.send(frame::subscription_error(
                &name,
                "LimitReached",
                "Connection is over channel quota",
            ));
            return Ok(());
        }

        // Public channels have no signature, so never parse or retain their untrusted `channel_data`...
        let data = match (kind, channel_data.as_deref()) {
            (Kind::Public, _) | (_, None) => Map::new(),
            (_, Some(data)) => match serde_json::from_str(data) {
                Ok(Value::Object(member)) => member,
                _ => return Err(PusherError::InvalidMessage),
            },
        };

        // Encode what the other members receive before taking the channel's lock...
        let member = (kind == Kind::Presence).then(|| frame::member_added(&name, &data));
        let subscriber = Subscriber::new(self.outbox.clone(), data);
        let user_id = subscriber.user_id().cloned();
        let channel = self.app.enter(&name, |channel| {
            let joins = channel.subscribe(self.id.clone(), subscriber);
            self.outbox
                .send(frame::subscription_succeeded(&name, &channel.subscription_data()));
            if let Some(replay) = channel.replay(&name) {
                self.outbox.send(replay);
            }
            if joins && let Some(member) = &member {
                channel.broadcast(member, Some(self.id.as_str()));
            }
        });

        if self.channels.is_empty() {
            self.app.subscribed.fetch_add(1, Ordering::Relaxed);
        }
        self.channels.insert(name.clone(), Membership { channel, user_id });
        self.app.log.record(|| Activity::Subscribed {
            socket: self.id.clone(),
            channel: name,
        });

        Ok(())
    }

    pub(super) fn unsubscribe(&mut self, name: &str) {
        let Some(membership) = self.channels.remove(name) else {
            return;
        };
        self.app.leave(&self.id, name, &membership.channel);
        if self.channels.is_empty() {
            self.app.subscribed.fetch_sub(1, Ordering::Relaxed);
        }

        self.app.log.record(|| Activity::Unsubscribed {
            socket: self.id.clone(),
            channel: name.to_owned(),
        });
    }

    /// Relays a client event, such as a whisper, to the channel's other subscribers.
    pub(super) fn whisper(&self, event: ClientEvent) -> Result<(), PusherError> {
        let ClientEvent {
            event,
            channel: name,
            mut message,
        } = event;
        let membership = self.channels.get(&name);
        let message = match self.app.settings.client_events {
            ClientEvents::None => return Err(PusherError::ClientEventsDisabled),
            ClientEvents::All => message,
            ClientEvents::Members => {
                let membership = membership.ok_or(PusherError::NotAMember)?;
                // Rebuild the event so a member can't claim another member's user ID...
                let mut rebuilt = Map::new();
                rebuilt.insert("event".into(), event.clone().into());
                rebuilt.insert("channel".into(), name.clone().into());
                rebuilt.insert("data".into(), message.remove("data").unwrap_or(Value::Null));
                if let Some(id) = &membership.user_id {
                    rebuilt.insert("user_id".into(), id.clone());
                }

                rebuilt
            }
        };

        let frame = frame::client_event(&message);
        let relay = |channel: &mut Channel| {
            channel.remember(&frame);
            channel.broadcast(&frame, Some(self.id.as_str()))
        };
        let recipients = match membership {
            Some(membership) => relay(&mut lock(&membership.channel)),
            None => match self.app.with(&name, relay) {
                Some(recipients) => recipients,
                None => return Ok(()),
            },
        };

        self.app.log.record(|| Activity::Whispered {
            socket: self.id.clone(),
            event,
            channel: name,
            recipients,
        });

        Ok(())
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if !self.channels.is_empty() {
            self.app.subscribed.fetch_sub(1, Ordering::Relaxed);
        }
        for (name, membership) in self.channels.drain() {
            self.app.leave(&self.id, &name, &membership.channel);
        }
        self.app.connections.fetch_sub(1, Ordering::Relaxed);

        self.app.log.record(|| Activity::Closed {
            socket: self.id.clone(),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn subscription(channel: &str) -> Subscription {
        Subscription {
            channel: channel.to_owned(),
            auth: None,
            channel_data: None,
        }
    }

    #[test]
    fn public_subscriptions_discard_untrusted_channel_data() {
        let app = Arc::new(App::new(Settings::new("app", "key", "secret"), Log::default()));
        let (outbox, _inbox) = Outbox::new();
        let mut session = app.open(outbox).unwrap();

        session
            .subscribe(Subscription {
                channel: "orders".to_owned(),
                auth: None,
                channel_data: Some(r#"{"user_id":1,"extra":{"nested":"big"}}"#.to_owned()),
            })
            .unwrap();

        let membership = &session.channels["orders"];
        assert!(membership.user_id.is_none());
        app.with("orders", |channel| {
            assert!(channel.user_ids().is_empty());
        });
    }

    #[test]
    fn unauthorized_presence_subscription_rejects_before_parsing_channel_data() {
        let app = Arc::new(App::new(Settings::new("app", "key", "secret"), Log::default()));
        let (outbox, _inbox) = Outbox::new();
        let mut session = app.open(outbox).unwrap();

        let err = session
            .subscribe(Subscription {
                channel: "presence-chat".to_owned(),
                auth: Some("key:bad".to_owned()),
                channel_data: Some("not-json".to_owned()),
            })
            .unwrap_err();
        assert_eq!(err, PusherError::Unauthorized);

        let valid_auth = format!(
            "key:{}",
            hmac::sign(b"secret", [session.id().as_str(), ":presence-chat:not-json"])
        );
        let err = session
            .subscribe(Subscription {
                channel: "presence-chat".to_owned(),
                auth: Some(valid_auth),
                channel_data: Some("not-json".to_owned()),
            })
            .unwrap_err();
        assert_eq!(err, PusherError::InvalidMessage);
    }

    #[test]
    fn a_late_leave_from_an_emptied_channel_keeps_its_replacement() {
        let app = Arc::new(App::new(Settings::new("app", "key", "secret"), Log::default()));
        let (outbox, _first_inbox) = Outbox::new();
        let mut first = app.open(outbox).unwrap();
        first.subscribe(subscription("orders")).unwrap();
        let emptied = Arc::clone(&first.channels["orders"].channel);
        first.unsubscribe("orders");

        let (outbox, mut inbox) = Outbox::new();
        let mut second = app.open(outbox).unwrap();
        second.subscribe(subscription("orders")).unwrap();
        // The first connection's leave finishes only now, after the channel came back...
        app.leave(first.id(), "orders", &emptied);

        app.publish("OrderShipped", "{}", &["orders".to_owned()], None);
        let received: Vec<Frame> = std::iter::from_fn(|| inbox.try_recv().ok()).collect();
        assert_eq!(received.len(), 3, "{received:?}");
        assert!(received[2].as_str().contains("OrderShipped"));
    }
}
