use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, PoisonError};

#[derive(Debug, Default)]
pub(super) struct Memos(Mutex<HashMap<u64, HashMap<String, Option<String>>>>);

impl Memos {
    fn stores(&self) -> MutexGuard<'_, HashMap<u64, HashMap<String, Option<String>>>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn get(&self, store: u64, key: &str) -> Option<Option<String>> {
        self.stores().get(&store)?.get(key).cloned()
    }

    pub(super) fn remember(&self, store: u64, key: String, value: Option<String>) {
        self.stores().entry(store).or_default().insert(key, value);
    }

    pub(super) fn forget<'a>(&self, store: u64, keys: impl IntoIterator<Item = &'a str>) {
        let mut stores = self.stores();
        let Some(values) = stores.get_mut(&store) else {
            return;
        };

        for key in keys {
            values.remove(key);
        }
    }

    pub(super) fn clear(&self, store: u64) {
        self.stores().remove(&store);
    }
}
