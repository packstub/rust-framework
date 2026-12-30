use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime};

use futures_util::future::BoxFuture;

use super::store::{ErasedStore, Store, UnusableValue};
use crate::error::Result;

/// How long a store that failed is skipped before an operation tries it again.
const COOLDOWN: Duration = Duration::from_secs(10);

pub(super) struct FailoverStore {
    name: String,
    members: Vec<Member>,
}

struct Member {
    name: String,
    store: Arc<dyn ErasedStore>,
    /// When an operation may try the store again, after it failed.
    retry_at: Mutex<Option<SystemTime>>,
}

impl FailoverStore {
    pub(super) fn new(name: &str, stores: Vec<(String, Arc<dyn ErasedStore>)>) -> Self {
        let members = stores
            .into_iter()
            .map(|(name, store)| Member {
                name,
                store,
                retry_at: Mutex::default(),
            })
            .collect();

        Self {
            name: name.to_owned(),
            members,
        }
    }

    async fn attempt<'a, T>(
        &'a self,
        operation: impl Fn(&'a dyn ErasedStore) -> BoxFuture<'a, Result<T>>,
    ) -> Result<T> {
        let mut last_error = None;
        let last = self.members.len() - 1;

        for (index, member) in self.members.iter().enumerate() {
            // The last store is always tried, so an operation has an answer even during a full outage...
            if index < last && member.should_skip() {
                continue;
            }

            match operation(member.store.as_ref()).await {
                Ok(value) => {
                    member.recovered();
                    return Ok(value);
                }
                Err(error) if error.is::<UnusableValue>() => {
                    member.recovered();
                    return Err(error);
                }
                Err(error) => {
                    if member.started_failing() {
                        crate::foundation::telemetry::logging(&error, || {
                            tracing::warn!(
                                target: crate::foundation::telemetry::CACHE_TARGET,
                                store = %self.name,
                                failed_store = %member.name,
                                %error,
                                "The cache failed over to its next store",
                            )
                        });
                    }
                    last_error = Some(error);
                }
            }
        }

        Err(last_error.expect("the last store is always tried"))
    }

    /// The first store, which holds every lock.
    ///
    /// Locks don't fail over. A lock taken in a later store during an outage would let a second
    /// owner take the same lock in the first store once it recovers.
    fn lock_store(&self) -> &dyn ErasedStore {
        self.members[0].store.as_ref()
    }
}

impl Member {
    /// Whether to skip the store, because it failed less than [`COOLDOWN`] ago. Once the cooldown
    /// passes, the first operation to ask tries the store again, and the others skip it for another
    /// cooldown.
    fn should_skip(&self) -> bool {
        let now = crate::clock::system_now();
        let mut retry_at = self.retry_at();
        match *retry_at {
            Some(at) if now < at => true,
            Some(_) => {
                *retry_at = Some(now + COOLDOWN);
                false
            }
            None => false,
        }
    }

    /// Skip the store for a cooldown, and say whether it was working until now.
    fn started_failing(&self) -> bool {
        self.retry_at().replace(crate::clock::system_now() + COOLDOWN).is_none()
    }

    fn recovered(&self) {
        *self.retry_at() = None;
    }

    fn retry_at(&self) -> MutexGuard<'_, Option<SystemTime>> {
        self.retry_at.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Store for FailoverStore {
    async fn get(&self, key: &str) -> Result<Option<String>> {
        self.attempt(|store| store.get(key)).await
    }

    async fn put(&self, key: &str, value: String, ttl: Duration) -> Result<()> {
        self.attempt(|store| store.put(key, value.clone(), ttl)).await
    }

    async fn add(&self, key: &str, value: String, ttl: Duration) -> Result<bool> {
        self.attempt(|store| store.add(key, value.clone(), ttl)).await
    }

    async fn increment(&self, key: &str, by: i64) -> Result<Option<i64>> {
        self.attempt(|store| store.increment(key, by)).await
    }

    async fn forget(&self, key: &str) -> Result<bool> {
        self.attempt(|store| store.forget(key)).await
    }

    async fn flush(&self) -> Result<()> {
        self.attempt(|store| store.flush()).await
    }

    async fn increment_or_add(&self, key: &str, by: i64, ttl: Duration) -> Result<i64> {
        self.attempt(|store| store.increment_or_add(key, by, ttl)).await
    }

    async fn compare_and_swap(&self, key: &str, current: Option<&str>, new: String, ttl: Duration) -> Result<bool> {
        self.attempt(|store| store.compare_and_swap(key, current, new.clone(), ttl))
            .await
    }

    async fn touch(&self, key: &str, ttl: Duration) -> Result<bool> {
        self.attempt(|store| store.touch(key, ttl)).await
    }

    async fn many(&self, keys: &[String]) -> Result<Vec<Option<String>>> {
        self.attempt(|store| store.many(keys)).await
    }

    async fn put_many(&self, values: Vec<(String, String)>, ttl: Duration) -> Result<()> {
        self.attempt(|store| store.put_many(values.clone(), ttl)).await
    }

    async fn prune(&self) -> Result<bool> {
        self.attempt(|store| store.prune()).await
    }

    async fn acquire_lock(&self, name: &str, owner: &str, ttl: Duration) -> Result<bool> {
        self.lock_store().acquire_lock(name, owner, ttl).await
    }

    async fn release_lock(&self, name: &str, owner: &str) -> Result<bool> {
        self.lock_store().release_lock(name, owner).await
    }

    async fn force_release_lock(&self, name: &str) -> Result<()> {
        self.lock_store().force_release_lock(name).await
    }

    async fn refresh_lock(&self, name: &str, owner: &str, ttl: Duration) -> Result<bool> {
        self.lock_store().refresh_lock(name, owner, ttl).await
    }

    async fn lock_owner(&self, name: &str) -> Result<Option<String>> {
        self.lock_store().lock_owner(name).await
    }
}
