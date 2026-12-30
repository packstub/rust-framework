use crate::wasm::Instant;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use jiff::Timestamp;

use super::{Claim, Created, Delivery, Entry, EntryStatus, Filter, Lease, NewRun, Outcome, RunRecord, Store, Waited};
use crate::Result;
use crate::workflow::{RunId, Status};

/// Keeps runs in the application's memory, for tests and local experiments.
#[derive(Default)]
pub(crate) struct MemoryStore {
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// Run IDs are ordered by time, so the map lists runs oldest first.
    runs: BTreeMap<RunId, Kept>,
    /// The run that owns each token, with the number of the value it waits for now.
    owners: HashMap<String, (RunId, Option<u32>)>,
    /// The values each run keeps for each of its tokens, in the order they arrived.
    values: HashMap<(RunId, String), Vec<String>>,
    /// The unique keys unfinished runs hold.
    unique: HashMap<String, RunId>,
}

struct Kept {
    run: RunRecord,
    entries: Vec<Entry>,
    leased_until: Option<Instant>,
    lease: Option<Lease>,
    next_lease: u64,
    unique: Option<String>,
}

impl Kept {
    fn is_leased(&self) -> bool {
        self.leased_until.is_some_and(|until| until > Instant::now())
    }
}

impl State {
    fn holding(&mut self, id: RunId, lease: &Lease) -> Option<&mut Kept> {
        self.runs
            .get_mut(&id)
            .filter(|kept| kept.run.status == Status::Running && kept.lease.as_ref() == Some(lease))
    }

    /// The unfinished run that owns the token, other than `id`.
    fn other_owner(&self, token: &str, id: RunId) -> Option<RunId> {
        self.owners
            .get(token)
            .map(|(owner, _)| *owner)
            .filter(|owner| *owner != id)
    }

    /// Give up the run's tokens.
    fn release_tokens(&mut self, id: RunId) {
        self.owners.retain(|_, (owner, _)| *owner != id);
    }

    /// Give up the run's unique key and tokens, and forget its data and values as the way it
    /// finished requires.
    fn finish(&mut self, id: RunId) {
        let Some(kept) = self.runs.get_mut(&id) else {
            return;
        };
        if let Some(key) = kept.unique.take() {
            self.unique.remove(&key);
        }
        let (status, purge) = (kept.run.status, kept.run.purge);
        if purge {
            for entry in &mut kept.entries {
                entry.output = None;
                entry.error = None;
            }
        }
        self.release_tokens(id);
        if status != Status::Failed || purge {
            self.values.retain(|(run, _), _| *run != id);
        }
    }

    /// Whether the `number`th value that the run keeps for the token has arrived.
    fn has_arrived(&self, id: RunId, token: &str, number: u32) -> bool {
        self.values
            .get(&(id, token.to_owned()))
            .is_some_and(|values| values.len() >= number as usize)
    }
}

impl MemoryStore {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Store for MemoryStore {
    async fn create(&self, run: NewRun) -> Result<Created> {
        let mut state = self.state();
        if let Some(existing) = run.unique.as_ref().and_then(|key| state.unique.get(key)) {
            return Ok(Created::Existing(*existing));
        }
        if let Some((token, owner)) = run
            .tokens
            .iter()
            .find_map(|token| Some((token, state.other_owner(token, run.id)?)))
        {
            return Ok(Created::Taken {
                token: token.clone(),
                owner,
            });
        }
        if let Some(key) = &run.unique {
            state.unique.insert(key.clone(), run.id);
        }
        for token in &run.tokens {
            state.owners.insert(token.clone(), (run.id, None));
        }
        let kept = Kept {
            unique: run.unique.clone(),
            run: RunRecord::new(run),
            entries: Vec::new(),
            leased_until: None,
            lease: None,
            next_lease: 0,
        };
        state.runs.insert(kept.run.id, kept);

        Ok(Created::Saved)
    }

    async fn claim(&self, id: RunId, lease: Duration) -> Result<Claim> {
        let mut state = self.state();
        let Some(kept) = state.runs.get_mut(&id).filter(|kept| !kept.run.status.has_ended()) else {
            return Ok(Claim::Ended);
        };
        if kept.is_leased() {
            return Ok(Claim::Held);
        }

        kept.run.status = Status::Running;
        kept.leased_until = Some(Instant::now() + lease);
        kept.next_lease += 1;
        let token = Lease::new(kept.next_lease.to_string());
        kept.lease = Some(token.clone());

        Ok(Claim::Claimed {
            run: Box::new(kept.run.clone()),
            entries: kept.entries.clone(),
            lease: token,
        })
    }

    async fn record(&self, id: RunId, lease: &Lease, entry: Entry) -> Result<bool> {
        let mut state = self.state();
        let Some(kept) = state.holding(id, lease) else {
            return Ok(false);
        };

        let recorded = kept
            .entries
            .iter_mut()
            .find(|recorded| recorded.kind == entry.kind && recorded.name == entry.name);
        match recorded {
            Some(recorded) => *recorded = entry,
            None => kept.entries.push(entry),
        }

        Ok(true)
    }

    async fn wait(&self, id: RunId, lease: &Lease, token: &str, number: u32) -> Result<Waited> {
        let mut state = self.state();
        if state.holding(id, lease).is_none() {
            return Ok(Waited::Lost);
        }
        if let Some(owner) = state.other_owner(token, id) {
            return Ok(Waited::Taken(owner));
        }
        let value = state
            .values
            .get(&(id, token.to_owned()))
            .and_then(|values| values.get((number as usize).checked_sub(1)?))
            .cloned();
        state
            .owners
            .insert(token.to_owned(), (id, value.is_none().then_some(number)));

        Ok(value.map_or(Waited::Waiting, Waited::Value))
    }

    async fn stop_waiting(&self, id: RunId, lease: &Lease, token: &str) -> Result<bool> {
        let mut state = self.state();
        if state.holding(id, lease).is_none() {
            return Ok(false);
        }
        if let Some((_, waiting)) = state.owners.get_mut(token).filter(|(owner, _)| *owner == id) {
            *waiting = None;
        }

        Ok(true)
    }

    async fn resume(&self, token: &str, value: String) -> Result<Delivery> {
        let mut state = self.state();
        let Some(&(owner, waiting)) = state.owners.get(token) else {
            return Ok(Delivery::NotFound);
        };
        let values = state.values.entry((owner, token.to_owned())).or_default();
        values.push(value);
        let arrived = values.len();

        Ok(if waiting.is_some_and(|number| number as usize <= arrived) {
            Delivery::Due(owner)
        } else {
            Delivery::Queued(owner)
        })
    }

    async fn waiting(&self, token: &str) -> Result<Option<RunId>> {
        Ok(self
            .state()
            .owners
            .get(token)
            .filter(|(_, number)| number.is_some())
            .map(|(owner, _)| *owner))
    }

    async fn set_attributes(&self, id: RunId, lease: &Lease, attributes: BTreeMap<String, String>) -> Result<bool> {
        let mut state = self.state();
        let Some(kept) = state.holding(id, lease) else {
            return Ok(false);
        };
        kept.run.attributes = attributes;

        Ok(true)
    }

    async fn renew(&self, id: RunId, lease: &Lease, duration: Duration) -> Result<bool> {
        let mut state = self.state();
        let Some(kept) = state.holding(id, lease) else {
            return Ok(false);
        };
        kept.leased_until = Some(Instant::now() + duration);

        Ok(true)
    }

    async fn release(&self, id: RunId, lease: &Lease, outcome: Outcome, now: Timestamp) -> Result<bool> {
        let mut state = self.state();
        let Some(kept) = state.holding(id, lease) else {
            return Ok(false);
        };
        kept.run.end(outcome, now);
        kept.leased_until = None;
        kept.lease = None;
        if kept.run.status.has_ended() {
            state.finish(id);
        }

        Ok(true)
    }

    async fn find(&self, id: RunId) -> Result<Option<RunRecord>> {
        Ok(self.state().runs.get(&id).map(|kept| kept.run.clone()))
    }

    async fn entries(&self, id: RunId) -> Result<Vec<Entry>> {
        Ok(self
            .state()
            .runs
            .get(&id)
            .map(|kept| kept.entries.clone())
            .unwrap_or_default())
    }

    async fn list(&self, filter: Filter) -> Result<Vec<RunRecord>> {
        Ok(self
            .state()
            .runs
            .values()
            .rev()
            .map(|kept| &kept.run)
            .filter(|run| filter.matches(run))
            .take(filter.limit)
            .cloned()
            .collect())
    }

    async fn cancel(&self, id: RunId, reason: Option<String>, now: Timestamp) -> Result<bool> {
        let mut state = self.state();
        let Some(kept) = state.runs.get_mut(&id).filter(|kept| !kept.run.status.has_ended()) else {
            return Ok(false);
        };
        kept.run.cancel(reason, now);
        kept.leased_until = None;
        kept.lease = None;
        state.finish(id);

        Ok(true)
    }

    async fn retry(&self, id: RunId, now: Timestamp) -> Result<bool> {
        let mut state = self.state();
        let Some(kept) = state
            .runs
            .get_mut(&id)
            .filter(|kept| kept.run.status == Status::Failed && !kept.run.purge)
        else {
            return Ok(false);
        };
        kept.run.status = Status::Pending;
        kept.run.error = None;
        kept.run.wake_at = Some(now);
        kept.run.finished_at = None;
        kept.entries.retain(|entry| entry.status != EntryStatus::Failed);

        Ok(true)
    }

    async fn overdue(&self, now: Timestamp) -> Result<Vec<RunRecord>> {
        let state = self.state();
        let resumed: HashSet<RunId> = state
            .owners
            .iter()
            .filter(|(token, (run, number))| number.is_some_and(|number| state.has_arrived(*run, token, number)))
            .map(|(_, (run, _))| *run)
            .collect();

        Ok(state
            .runs
            .values()
            .filter(|kept| match kept.run.status {
                Status::Pending => kept.run.wake_at.is_some_and(|wake_at| wake_at <= now),
                Status::Waiting => {
                    kept.run.wake_at.is_some_and(|wake_at| wake_at <= now) || resumed.contains(&kept.run.id)
                }
                Status::Running => !kept.is_leased(),
                Status::Completed | Status::Failed | Status::Cancelled => false,
            })
            .map(|kept| kept.run.clone())
            .collect())
    }

    async fn prune(&self, before: Timestamp) -> Result<u64> {
        let mut state = self.state();
        let finished: HashSet<RunId> = state
            .runs
            .values()
            .filter(|kept| kept.run.status.has_ended())
            .filter(|kept| kept.run.finished_at.is_some_and(|finished_at| finished_at < before))
            .map(|kept| kept.run.id)
            .collect();
        if !finished.is_empty() {
            state.runs.retain(|id, _| !finished.contains(id));
            state.owners.retain(|_, (owner, _)| !finished.contains(owner));
            state.values.retain(|(run, _), _| !finished.contains(run));
        }

        Ok(finished.len() as u64)
    }
}
