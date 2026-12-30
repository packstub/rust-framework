use std::sync::Arc;
use std::time::Duration;

use super::drivers::StoreDefinition;
use super::store::{ErasedStore, Store};
use crate::container::LazyDriver;
use crate::error::Result;

pub(super) type LazyStore = LazyDriver<StoreDefinition, Arc<dyn ErasedStore>>;

impl Store for LazyStore {
    async fn get(&self, key: &str) -> Result<Option<String>> {
        self.get().await?.get(key).await
    }

    async fn put(&self, key: &str, value: String, ttl: Duration) -> Result<()> {
        self.get().await?.put(key, value, ttl).await
    }

    async fn add(&self, key: &str, value: String, ttl: Duration) -> Result<bool> {
        self.get().await?.add(key, value, ttl).await
    }

    async fn increment(&self, key: &str, by: i64) -> Result<Option<i64>> {
        self.get().await?.increment(key, by).await
    }

    async fn forget(&self, key: &str) -> Result<bool> {
        self.get().await?.forget(key).await
    }

    async fn flush(&self) -> Result<()> {
        self.get().await?.flush().await
    }

    async fn increment_or_add(&self, key: &str, by: i64, ttl: Duration) -> Result<i64> {
        self.get().await?.increment_or_add(key, by, ttl).await
    }

    async fn compare_and_swap(&self, key: &str, current: Option<&str>, new: String, ttl: Duration) -> Result<bool> {
        self.get().await?.compare_and_swap(key, current, new, ttl).await
    }

    async fn touch(&self, key: &str, ttl: Duration) -> Result<bool> {
        self.get().await?.touch(key, ttl).await
    }

    async fn many(&self, keys: &[String]) -> Result<Vec<Option<String>>> {
        self.get().await?.many(keys).await
    }

    async fn put_many(&self, values: Vec<(String, String)>, ttl: Duration) -> Result<()> {
        self.get().await?.put_many(values, ttl).await
    }

    async fn prune(&self) -> Result<bool> {
        self.get().await?.prune().await
    }

    async fn acquire_lock(&self, name: &str, owner: &str, ttl: Duration) -> Result<bool> {
        self.get().await?.acquire_lock(name, owner, ttl).await
    }

    async fn release_lock(&self, name: &str, owner: &str) -> Result<bool> {
        self.get().await?.release_lock(name, owner).await
    }

    async fn force_release_lock(&self, name: &str) -> Result<()> {
        self.get().await?.force_release_lock(name).await
    }

    async fn refresh_lock(&self, name: &str, owner: &str, ttl: Duration) -> Result<bool> {
        self.get().await?.refresh_lock(name, owner, ttl).await
    }

    async fn lock_owner(&self, name: &str) -> Result<Option<String>> {
        self.get().await?.lock_owner(name).await
    }
}
