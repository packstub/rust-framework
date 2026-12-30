use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use jiff::Timestamp;

use super::{Claim, Created, Delivery, Entry, Filter, Lease, NewRun, Outcome, RunRecord, Store, Waited};
use crate::Result;
use crate::container::LazyDriver;
use crate::workflow::{ErasedStore, RunId, StoreDefinition};

pub(crate) type LazyStore = LazyDriver<StoreDefinition, Arc<dyn ErasedStore>>;

impl Store for LazyStore {
    async fn create(&self, run: NewRun) -> Result<Created> {
        self.get().await?.create(run).await
    }

    async fn claim(&self, id: RunId, lease: Duration) -> Result<Claim> {
        self.get().await?.claim(id, lease).await
    }

    async fn record(&self, id: RunId, lease: &Lease, entry: Entry) -> Result<bool> {
        self.get().await?.record(id, lease, entry).await
    }

    async fn wait(&self, id: RunId, lease: &Lease, token: &str, number: u32) -> Result<Waited> {
        self.get().await?.wait(id, lease, token, number).await
    }

    async fn stop_waiting(&self, id: RunId, lease: &Lease, token: &str) -> Result<bool> {
        self.get().await?.stop_waiting(id, lease, token).await
    }

    async fn resume(&self, token: &str, value: String) -> Result<Delivery> {
        self.get().await?.resume(token, value).await
    }

    async fn waiting(&self, token: &str) -> Result<Option<RunId>> {
        self.get().await?.waiting(token).await
    }

    async fn set_attributes(&self, id: RunId, lease: &Lease, attributes: BTreeMap<String, String>) -> Result<bool> {
        self.get().await?.set_attributes(id, lease, attributes).await
    }

    async fn renew(&self, id: RunId, lease: &Lease, duration: Duration) -> Result<bool> {
        self.get().await?.renew(id, lease, duration).await
    }

    async fn release(&self, id: RunId, lease: &Lease, outcome: Outcome, now: Timestamp) -> Result<bool> {
        self.get().await?.release(id, lease, outcome, now).await
    }

    async fn find(&self, id: RunId) -> Result<Option<RunRecord>> {
        self.get().await?.find(id).await
    }

    async fn entries(&self, id: RunId) -> Result<Vec<Entry>> {
        self.get().await?.entries(id).await
    }

    async fn list(&self, filter: Filter) -> Result<Vec<RunRecord>> {
        self.get().await?.list(filter).await
    }

    async fn cancel(&self, id: RunId, reason: Option<String>, now: Timestamp) -> Result<bool> {
        self.get().await?.cancel(id, reason, now).await
    }

    async fn retry(&self, id: RunId, now: Timestamp) -> Result<bool> {
        self.get().await?.retry(id, now).await
    }

    async fn overdue(&self, now: Timestamp) -> Result<Vec<RunRecord>> {
        self.get().await?.overdue(now).await
    }

    async fn prune(&self, before: Timestamp) -> Result<u64> {
        self.get().await?.prune(before).await
    }
}
