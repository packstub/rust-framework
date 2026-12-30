use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime};

use super::store::{Store, add_to_integer};
use crate::error::Result;

/// A store that keeps values in this process's memory. `MemoryStore` is the `memory` driver.
///
/// Each application has its own memory store, so tests never see each other's values, and other
/// processes never see this one's. Clones share the values. The store removes an expired value
/// when it reads it, and removes every expired value after a batch of writes, so memory doesn't
/// grow with keys that are never read again. The store keeps locks apart from values, so
/// flushing the store leaves the locks alone.
#[derive(Debug, Clone, Default)]
pub struct MemoryStore {
    entries: Arc<Mutex<Entries>>,
}

#[derive(Debug, Default)]
struct Entries {
    values: HashMap<String, Entry>,
    locks: HashMap<String, Entry>,
    writes_since_sweep: usize,
}

#[derive(Debug)]
struct Entry {
    value: String,
    expires_at: Option<SystemTime>,
}

impl Entry {
    fn new(value: String, ttl: Duration, now: SystemTime) -> Self {
        let expires_at = now.checked_add(ttl);

        Self { value, expires_at }
    }

    fn is_live(&self, now: SystemTime) -> bool {
        self.expires_at.is_none_or(|expires_at| expires_at > now)
    }

    fn increment(&mut self, key: &str, by: i64) -> Result<i64> {
        let value = add_to_integer(key, &self.value, by)?;
        self.value = value.to_string();

        Ok(value)
    }
}

impl Entries {
    fn live(&mut self, key: &str, now: SystemTime) -> Option<&mut Entry> {
        if self.values.get(key).is_some_and(|entry| !entry.is_live(now)) {
            self.values.remove(key);
        }

        self.values.get_mut(key)
    }

    fn insert(&mut self, key: &str, value: String, ttl: Duration, now: SystemTime) {
        self.values.insert(key.to_owned(), Entry::new(value, ttl, now));

        self.writes_since_sweep += 1;
        if self.writes_since_sweep >= (self.values.len() + self.locks.len()).max(64) {
            self.sweep(now);
        }
    }

    fn sweep(&mut self, now: SystemTime) {
        self.values.retain(|_, entry| entry.is_live(now));
        self.locks.retain(|_, lock| lock.is_live(now));
        self.writes_since_sweep = 0;
    }

    fn held_lock(&mut self, name: &str, now: SystemTime) -> Option<&mut Entry> {
        if self.locks.get(name).is_some_and(|lock| !lock.is_live(now)) {
            self.locks.remove(name);
        }

        self.locks.get_mut(name)
    }
}

impl MemoryStore {
    fn entries(&self) -> MutexGuard<'_, Entries> {
        self.entries.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Store for MemoryStore {
    async fn get(&self, key: &str) -> Result<Option<String>> {
        let now = crate::clock::system_now();

        Ok(self.entries().live(key, now).map(|entry| entry.value.clone()))
    }

    async fn put(&self, key: &str, value: String, ttl: Duration) -> Result<()> {
        let now = crate::clock::system_now();
        self.entries().insert(key, value, ttl, now);

        Ok(())
    }

    async fn add(&self, key: &str, value: String, ttl: Duration) -> Result<bool> {
        self.compare_and_swap(key, None, value, ttl).await
    }

    async fn increment(&self, key: &str, by: i64) -> Result<Option<i64>> {
        let now = crate::clock::system_now();

        self.entries()
            .live(key, now)
            .map(|entry| entry.increment(key, by))
            .transpose()
    }

    async fn forget(&self, key: &str) -> Result<bool> {
        let now = crate::clock::system_now();

        Ok(self
            .entries()
            .values
            .remove(key)
            .is_some_and(|entry| entry.is_live(now)))
    }

    async fn flush(&self) -> Result<()> {
        self.entries().values.clear();

        Ok(())
    }

    async fn increment_or_add(&self, key: &str, by: i64, ttl: Duration) -> Result<i64> {
        let now = crate::clock::system_now();
        let mut entries = self.entries();
        if let Some(entry) = entries.live(key, now) {
            return entry.increment(key, by);
        }

        entries.insert(key, by.to_string(), ttl, now);

        Ok(by)
    }

    async fn compare_and_swap(&self, key: &str, current: Option<&str>, new: String, ttl: Duration) -> Result<bool> {
        let now = crate::clock::system_now();
        let mut entries = self.entries();
        if entries.live(key, now).map(|entry| entry.value.as_str()) != current {
            return Ok(false);
        }

        entries.insert(key, new, ttl, now);

        Ok(true)
    }

    async fn touch(&self, key: &str, ttl: Duration) -> Result<bool> {
        let now = crate::clock::system_now();
        let mut entries = self.entries();
        let Some(entry) = entries.live(key, now) else {
            return Ok(false);
        };

        entry.expires_at = now.checked_add(ttl);

        Ok(true)
    }

    async fn many(&self, keys: &[String]) -> Result<Vec<Option<String>>> {
        let now = crate::clock::system_now();
        let mut entries = self.entries();

        Ok(keys
            .iter()
            .map(|key| entries.live(key, now).map(|entry| entry.value.clone()))
            .collect())
    }

    async fn put_many(&self, values: Vec<(String, String)>, ttl: Duration) -> Result<()> {
        let now = crate::clock::system_now();
        let mut entries = self.entries();
        for (key, value) in values {
            entries.insert(&key, value, ttl, now);
        }

        Ok(())
    }

    async fn prune(&self) -> Result<bool> {
        let now = crate::clock::system_now();
        self.entries().sweep(now);

        Ok(true)
    }

    async fn acquire_lock(&self, name: &str, owner: &str, ttl: Duration) -> Result<bool> {
        let now = crate::clock::system_now();
        let mut entries = self.entries();
        if entries.held_lock(name, now).is_some() {
            return Ok(false);
        }

        entries
            .locks
            .insert(name.to_owned(), Entry::new(owner.to_owned(), ttl, now));

        Ok(true)
    }

    async fn release_lock(&self, name: &str, owner: &str) -> Result<bool> {
        let now = crate::clock::system_now();
        let mut entries = self.entries();
        if entries.held_lock(name, now).is_none_or(|lock| lock.value != owner) {
            return Ok(false);
        }

        entries.locks.remove(name);

        Ok(true)
    }

    async fn force_release_lock(&self, name: &str) -> Result<()> {
        self.entries().locks.remove(name);

        Ok(())
    }

    async fn refresh_lock(&self, name: &str, owner: &str, ttl: Duration) -> Result<bool> {
        let now = crate::clock::system_now();
        let mut entries = self.entries();
        let Some(lock) = entries.held_lock(name, now).filter(|lock| lock.value == owner) else {
            return Ok(false);
        };

        lock.expires_at = now.checked_add(ttl);

        Ok(true)
    }

    async fn lock_owner(&self, name: &str) -> Result<Option<String>> {
        let now = crate::clock::system_now();

        Ok(self.entries().held_lock(name, now).map(|lock| lock.value.clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MINUTE: Duration = Duration::from_secs(60);

    #[tokio::test]
    async fn writes_sweep_expired_values() {
        let store = MemoryStore::default();
        for key in 0..10 {
            store
                .put(&key.to_string(), "1".into(), Duration::from_nanos(1))
                .await
                .unwrap();
        }
        std::thread::sleep(Duration::from_millis(1));

        for key in 10..80 {
            store.put(&key.to_string(), "1".into(), MINUTE).await.unwrap();
        }

        assert!(store.entries().values.len() < 80, "expired values were swept");
        assert_eq!(store.get("79").await.unwrap().as_deref(), Some("1"));
    }

    #[tokio::test]
    async fn ttls_too_long_to_represent_never_expire() {
        let store = MemoryStore::default();
        store.put("long", "1".into(), Duration::MAX).await.unwrap();

        assert_eq!(store.get("long").await.unwrap().as_deref(), Some("1"));
    }
}
