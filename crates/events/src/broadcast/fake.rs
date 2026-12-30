use std::any::{TypeId, type_name};
use std::fmt;
use std::sync::{Mutex, MutexGuard, PoisonError};

use serde_json::Value;

use super::Broadcast;
use crate::context::{Context, Internals};
use crate::testing::fake_stack::{FakeGuard, FakeStack};

/// A broadcast that a [`BroadcastFake`] recorded.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Broadcasted {
    /// The event name subscribers listen for.
    pub name: String,
    /// The channels, with their `private-` or `presence-` prefixes, such as `private-orders.42`.
    pub channels: Vec<String>,
    /// The JSON object subscribers receive.
    pub payload: Value,
    /// The socket ID left out of the broadcast, if any.
    pub socket: Option<String>,
    /// The broadcast connection's name.
    pub connection: String,
    /// Whether the broadcast would go through the queue, rather than publish immediately.
    pub queued: bool,
}

/// Record broadcasts in a test instead of queueing them or publishing to Reverb.
///
/// The event's listeners still run. The fake records a queued broadcast at the moment it would
/// be queued, which inside a database transaction is when the transaction commits. It records a
/// broadcast that publishes immediately as soon as the broadcast is sent. Every request and scope
/// of this application shares the fake, and other applications don't see it. Dropping the
/// returned [`BroadcastFake`] stops recording and restores any fake that was active before.
///
/// ```no_run
/// use laravel::broadcast;
/// use laravel::event::Event;
///
/// #[derive(Event)]
/// #[event(broadcast(private = "orders.{order_id}"))]
/// pub struct OrderShipped {
///     pub order_id: i64,
/// }
///
/// # async fn example() -> laravel::Result<()> {
/// let broadcasts = broadcast::fake();
///
/// OrderShipped { order_id: 42 }.dispatch().await?;
///
/// broadcasts.assert_broadcasted_where::<OrderShipped>(|broadcast| {
///     broadcast.channels == ["private-orders.42"]
/// });
/// # Ok(()) }
/// ```
///
/// # Panics
///
/// Panics outside an application context.
#[track_caller]
pub fn fake() -> BroadcastFake {
    BroadcastFake {
        recording: Context::expect("laravel::broadcast::fake()")
            .part::<crate::broadcast::Fakes>()
            .push(),
    }
}

/// The broadcasts recorded since [`fake()`] returned this handle, with assertions by event type
/// or name.
#[must_use = "bind the broadcast fake to a name, as in `let broadcasts = broadcast::fake();`, because dropping it restores broadcasting, and `let _ = ..` drops it straight away"]
pub struct BroadcastFake {
    recording: FakeGuard<Recording>,
}

impl BroadcastFake {
    /// Return the recorded broadcasts of event `E`, oldest first.
    pub fn broadcasted<E: Broadcast>(&self) -> Vec<Broadcasted> {
        self.recording
            .records()
            .iter()
            .filter(|(id, _)| *id == Some(TypeId::of::<E>()))
            .map(|(_, record)| record.clone())
            .collect()
    }

    /// Return the recorded broadcasts with this event name, oldest first.
    ///
    /// The result includes broadcasts of events and messages sent with
    /// [`send`](super::PendingChannel::send).
    pub fn broadcast_named(&self, name: &str) -> Vec<Broadcasted> {
        self.recording
            .records()
            .iter()
            .filter(|(_, record)| record.name == name)
            .map(|(_, record)| record.clone())
            .collect()
    }

    /// Assert that event `E` was broadcast at least once.
    ///
    /// # Panics
    ///
    /// Panics if no broadcast of this type was recorded, listing the recorded broadcasts.
    #[track_caller]
    pub fn assert_broadcasted<E: Broadcast>(&self) -> &Self {
        assert!(
            !self.broadcasted::<E>().is_empty(),
            "event `{}` wasn't broadcast; recorded broadcasts: {:?}",
            type_name::<E>(),
            self.recorded(),
        );
        self
    }

    /// Assert that a broadcast of event `E` matches the predicate.
    ///
    /// # Panics
    ///
    /// Panics if no recorded broadcast matches, listing the payloads of this type's broadcasts.
    #[track_caller]
    pub fn assert_broadcasted_where<E: Broadcast>(&self, predicate: impl Fn(&Broadcasted) -> bool) -> &Self {
        let broadcasts = self.broadcasted::<E>();
        assert!(
            broadcasts.iter().any(predicate),
            "no matching broadcast of `{}`; recorded payloads of this type: {:?}",
            type_name::<E>(),
            broadcasts
                .iter()
                .map(|record| record.payload.to_string())
                .collect::<Vec<_>>(),
        );
        self
    }

    /// Assert that event `E` was broadcast exactly `expected` times.
    ///
    /// # Panics
    ///
    /// Panics when the count differs, listing the recorded broadcasts.
    #[track_caller]
    pub fn assert_broadcasted_times<E: Broadcast>(&self, expected: usize) -> &Self {
        assert_eq!(
            self.broadcasted::<E>().len(),
            expected,
            "unexpected broadcast count for `{}`; recorded broadcasts: {:?}",
            type_name::<E>(),
            self.recorded(),
        );
        self
    }

    /// Assert that event `E` wasn't broadcast.
    ///
    /// # Panics
    ///
    /// Panics if this event was broadcast.
    #[track_caller]
    pub fn assert_not_broadcasted<E: Broadcast>(&self) -> &Self {
        self.assert_broadcasted_times::<E>(0)
    }

    /// Assert that nothing was broadcast, neither events nor messages.
    ///
    /// # Panics
    ///
    /// Panics if any broadcast was recorded, listing them.
    #[track_caller]
    pub fn assert_nothing_broadcasted(&self) -> &Self {
        let recorded = self.recorded();
        assert!(recorded.is_empty(), "unexpected broadcasts were recorded: {recorded:?}");
        self
    }

    fn recorded(&self) -> Vec<String> {
        self.recording
            .records()
            .iter()
            .map(|(_, record)| format!("{} on {}", record.name, record.channels.join(", ")))
            .collect()
    }
}

impl fmt::Debug for BroadcastFake {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BroadcastFake")
            .field("recorded_broadcasts", &self.recorded())
            .finish_non_exhaustive()
    }
}

pub type Fakes = FakeStack<Recording>;

#[derive(Debug, Default)]
pub struct Recording(Mutex<Vec<(Option<TypeId>, Broadcasted)>>);

impl Recording {
    pub(super) fn record(&self, event_type: Option<TypeId>, record: Broadcasted) {
        self.records().push((event_type, record));
    }

    fn records(&self) -> MutexGuard<'_, Vec<(Option<TypeId>, Broadcasted)>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}
