use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Duration;

use jiff::Timestamp;

use super::{
    Claim, Created, Delivery, Entry, EntryStatus, Filter, Kind, Lease, NewRun, Outcome, RunRecord, Store, Waited,
};
use crate::Result;
use crate::config::workflow::DatabaseStore as DatabaseStoreConfig;
use crate::db::{Builder, Connection, DatabaseManager, col, values};
use crate::workflow::{RunId, Status};

/// How many runs one prune statement deletes, within every database's limit on placeholders.
const CHUNK: usize = 200;

/// How many times a resume tries to number its value while other resumes for the token take
/// the number it read, and how many times a claim tries to take a token that changes hands.
const RESUME_TRIES: usize = 10;

const RUN_COLUMNS: [&str; 13] = [
    "id",
    "workflow",
    "input",
    "context",
    "connection",
    "queue",
    "status",
    "output",
    "error",
    "wake_at",
    "created_at",
    "finished_at",
    "purge_data",
];

type RunRow = (
    String,
    String,
    String,
    String,
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    Option<Timestamp>,
    Timestamp,
    Option<Timestamp>,
    bool,
);

type EntryRow = (
    String,
    String,
    String,
    i64,
    Option<String>,
    Option<String>,
    Option<Timestamp>,
    Timestamp,
    Option<Timestamp>,
);

/// Keeps runs in five database tables. Times are date-times.
///
/// A run's `unique_key` is set while it's unfinished, and a unique index on it keeps two
/// unfinished runs from holding one key. `lease_token` holds the active [`Lease`] token while a
/// worker holds the run, so stale advances whose lease expired can't write to the run, its steps,
/// its waits, or its attributes. The attributes table holds one row per run and name.
///
/// A row of the waits table means the run owns the token, and the primary key on the token keeps
/// two runs from owning it. Its `number` is the value the run waits for now, or NULL when it
/// doesn't wait, and `resumed_at` is set once a resume has given that value. The resumes table
/// numbers the values each run keeps for each token, and the primary key on the run, token, and
/// number keeps two resumes from taking one number.
///
/// A run gives up its tokens in the statement after the one that finishes it. If the process
/// stops in between, the next run that claims one of those tokens finds its owner finished and
/// takes the token over.
///
/// Every statement commits by itself. `wait` and `resume` depend on that: each writes its own row
/// and then reads the other's, so at least one of them sees the other.
#[derive(Debug)]
pub(crate) struct DatabaseStore {
    database: Arc<DatabaseManager>,
    connection: Option<String>,
    runs_table: String,
    steps_table: String,
    waits_table: String,
    resumes_table: String,
    attributes_table: String,
}

impl DatabaseStore {
    pub(crate) fn new(database: Arc<DatabaseManager>, config: &DatabaseStoreConfig) -> Result<Self> {
        for table in [
            &config.runs_table,
            &config.steps_table,
            &config.waits_table,
            &config.resumes_table,
            &config.attributes_table,
        ] {
            if !crate::db::identifier::is_identifier_path(table) {
                return Err(crate::error::fail(format!(
                    "the workflow table `{table}` must be letters, digits and underscores, optionally schema-qualified"
                )));
            }
        }

        Ok(Self {
            database,
            connection: config.connection.clone(),
            runs_table: config.runs_table.clone(),
            steps_table: config.steps_table.clone(),
            waits_table: config.waits_table.clone(),
            resumes_table: config.resumes_table.clone(),
            attributes_table: config.attributes_table.clone(),
        })
    }

    fn connection(&self) -> Result<Connection> {
        self.connection.as_ref().map_or_else(
            || self.database.default_connection(),
            |name| self.database.connection(name),
        )
    }

    fn runs(&self) -> Result<Builder> {
        Ok(self.connection()?.table(self.runs_table.as_str()))
    }

    fn run(&self, id: &str) -> Result<Builder> {
        Ok(self.runs()?.filter(col("id").eq(id)))
    }

    fn holding(&self, id: &str, lease: &Lease) -> Result<Builder> {
        Ok(self
            .run(id)?
            .filter(col("status").eq(Status::Running.as_str()) & col("lease_token").eq(lease.as_str())))
    }

    async fn holds(&self, id: &str, lease: &Lease) -> Result<bool> {
        self.holding(id, lease)?.use_write_connection().exists().await
    }

    fn steps(&self) -> Result<Builder> {
        Ok(self.connection()?.table(self.steps_table.as_str()))
    }

    fn waits(&self) -> Result<Builder> {
        Ok(self.connection()?.table(self.waits_table.as_str()))
    }

    fn wait_row(&self, token: &str, run: &str) -> Result<Builder> {
        Ok(self.waits()?.filter(col("token").eq(token) & col("run_id").eq(run)))
    }

    fn resumes(&self) -> Result<Builder> {
        Ok(self.connection()?.table(self.resumes_table.as_str()))
    }

    fn attributes(&self) -> Result<Builder> {
        Ok(self.connection()?.table(self.attributes_table.as_str()))
    }

    async fn write_attributes(&self, run: &str, attributes: &BTreeMap<String, String>) -> Result<()> {
        if attributes.is_empty() {
            return Ok(());
        }
        let rows: Vec<_> = attributes
            .iter()
            .map(|(name, value)| values! { run_id: run, name: name.as_str(), value: value.as_str() })
            .collect();
        self.attributes()?.insert(rows).await?;

        Ok(())
    }

    fn kept(&self, run: &str, token: &str) -> Result<Builder> {
        Ok(self.resumes()?.filter(col("run_id").eq(run) & col("token").eq(token)))
    }

    /// Give up the runs' tokens.
    async fn release_tokens(&self, ids: &[String]) -> Result<()> {
        self.waits()?.filter(col("run_id").is_in(ids)).delete().await?;

        Ok(())
    }

    /// Delete the values the runs keep.
    async fn forget_values(&self, ids: &[String]) -> Result<()> {
        self.resumes()?.filter(col("run_id").is_in(ids)).delete().await?;

        Ok(())
    }

    /// The unfinished run that owns the token, taking the token from an owner that finished
    /// without giving it up.
    async fn owner(&self, token: &str) -> Result<Option<String>> {
        let owner: Option<String> = self
            .waits()?
            .filter(col("token").eq(token))
            .use_write_connection()
            .value("run_id")
            .await?;
        let Some(owner) = owner else {
            return Ok(None);
        };
        if self
            .run(&owner)?
            .filter(col("status").is_in(unfinished()))
            .use_write_connection()
            .exists()
            .await?
        {
            return Ok(Some(owner));
        }
        self.wait_row(token, &owner)?.delete().await?;

        Ok(None)
    }

    /// Make the run own the token, waiting for `number`, unless another unfinished run owns it.
    async fn take(&self, token: &str, run: &str, number: Option<u32>) -> Result<Option<RunId>> {
        let number = number.map(i64::from);
        for _ in 0..RESUME_TRIES {
            let row = values! { token: token, run_id: run, number: number, resumed_at: None::<Timestamp> };
            if self.waits()?.insert_or_ignore(row).await? == 1 {
                return Ok(None);
            }
            match self.owner(token).await? {
                Some(owner) if owner == run => {
                    self.wait_row(token, run)?
                        .update(values! { number: number, resumed_at: None::<Timestamp> })
                        .await?;
                    return Ok(None);
                }
                Some(owner) => return run_id(&owner).map(Some),
                // The owner finished, so try to take the token again...
                None => {}
            }
        }

        Err(crate::error::fail(format!(
            "the workflow token `{token}` changed hands too often to claim"
        )))
    }

    async fn select(&self, runs: Builder) -> Result<Vec<RunRecord>> {
        let rows: Vec<RunRow> = runs.select(RUN_COLUMNS).use_write_connection().get().await?;
        let mut runs: Vec<RunRecord> = rows.into_iter().map(run_record).collect::<Result<_>>()?;

        let ids: Vec<String> = runs.iter().map(|run| run.id.to_string()).collect();
        let by_id: HashMap<&str, usize> = ids.iter().enumerate().map(|(index, id)| (id.as_str(), index)).collect();
        for ids in ids.chunks(CHUNK) {
            let attributes: Vec<(String, String, String)> = self
                .attributes()?
                .filter(col("run_id").is_in(ids))
                .select(["run_id", "name", "value"])
                .use_write_connection()
                .get()
                .await?;
            for (id, name, value) in attributes {
                if let Some(&index) = by_id.get(id.as_str()) {
                    runs[index].attributes.insert(name, value);
                }
            }
        }

        Ok(runs)
    }

    /// Save a finished run's fields, as `record` holds them, while its status is still one of
    /// `from` and, when `lease` is given, while `lease` is still the active lease. Gives up the
    /// run's unique key and lease.
    async fn finish(&self, record: &RunRecord, from: &[Status], lease: Option<&Lease>) -> Result<bool> {
        let key = record.id.to_string();
        let mut query = self
            .run(&key)?
            .filter(col("status").is_in(from.iter().map(|status| status.as_str()).collect::<Vec<_>>()));
        if let Some(lease) = lease {
            query = query.filter(col("lease_token").eq(lease.as_str()));
        }
        let finished = query
            .update(values! {
                status: record.status.as_str(),
                output: record.output.as_deref(),
                error: record.error.as_deref(),
                wake_at: None::<Timestamp>,
                finished_at: record.finished_at,
                leased_until: None::<Timestamp>,
                lease_token: None::<String>,
                unique_key: None::<String>,
            })
            .await?;
        if finished == 0 {
            return Ok(false);
        }

        if record.purge {
            self.run(&key)?
                .update(values! { input: record.input.as_str(), context: record.context.as_str() })
                .await?;
            self.steps()?
                .filter(col("run_id").eq(key.as_str()))
                .update(values! { output: None::<String>, error: None::<String> })
                .await?;
        }
        let ids = [key];
        self.release_tokens(&ids).await?;
        if record.status != Status::Failed || record.purge {
            self.forget_values(&ids).await?;
        }

        Ok(true)
    }
}

impl Store for DatabaseStore {
    async fn create(&self, run: NewRun) -> Result<Created> {
        let unique = run.unique.clone();
        let tokens = run.tokens.clone();
        let run = RunRecord::new(run);
        let key = run.id.to_string();
        let row = || {
            values! {
                id: key.as_str(),
                workflow: run.workflow.as_str(),
                input: run.input.as_str(),
                context: run.context.as_str(),
                connection: run.connection.as_str(),
                queue: run.queue.as_str(),
                status: run.status.as_str(),
                wake_at: run.wake_at,
                created_at: run.created_at,
                unique_key: unique.as_deref(),
                purge_data: run.purge,
            }
        };
        match &unique {
            None => {
                self.runs()?.insert(row()).await?;
            }
            Some(unique) => {
                let mut created = false;
                for _ in 0..RESUME_TRIES {
                    if self.runs()?.insert_or_ignore(row()).await? == 1 {
                        created = true;
                        break;
                    }
                    // The run holding the key may finish before it's read, so try again then...
                    let holder: Option<String> = self
                        .runs()?
                        .filter(col("unique_key").eq(unique.as_str()))
                        .use_write_connection()
                        .value("id")
                        .await?;
                    if let Some(holder) = holder {
                        return Ok(Created::Existing(run_id(&holder)?));
                    }
                }
                if !created {
                    return Err(crate::error::fail(format!(
                        "the workflow run with the unique key `{unique}` couldn't be saved"
                    )));
                }
            }
        }
        for token in &tokens {
            if let Some(owner) = self.take(token, &key, None).await? {
                let ids = [key];
                self.release_tokens(&ids).await?;
                self.forget_values(&ids).await?;
                self.runs()?.filter(col("id").is_in(&ids)).delete().await?;

                return Ok(Created::Taken {
                    token: token.clone(),
                    owner,
                });
            }
        }
        self.write_attributes(&key, &run.attributes).await?;

        Ok(Created::Saved)
    }

    async fn claim(&self, id: RunId, lease: Duration) -> Result<Claim> {
        let key = id.to_string();
        let now = system_now();
        let token = Lease::generate();
        let claimed = self
            .run(&key)?
            .filter(col("status").is_in(unfinished()) & (col("leased_until").is_null() | col("leased_until").le(now)))
            .update(values! {
                status: Status::Running.as_str(),
                leased_until: after(now, lease),
                lease_token: token.as_str(),
            })
            .await?;
        if claimed == 0 {
            let status: Option<String> = self.run(&key)?.use_write_connection().value("status").await?;
            let ended = status
                .as_deref()
                .and_then(Status::from_name)
                .is_none_or(Status::has_ended);

            return Ok(if ended { Claim::Ended } else { Claim::Held });
        }

        let Some(run) = self.find(id).await? else {
            return Ok(Claim::Ended);
        };

        Ok(Claim::Claimed {
            run: Box::new(run),
            entries: self.entries(id).await?,
            lease: token,
        })
    }

    async fn record(&self, id: RunId, lease: &Lease, entry: Entry) -> Result<bool> {
        let key = id.to_string();
        if !self.holds(&key, lease).await? {
            return Ok(false);
        }

        self.steps()?
            .upsert(
                values! {
                    run_id: key.as_str(),
                    kind: entry.kind.as_str(),
                    name: entry.name,
                    status: entry.status.as_str(),
                    tries: i64::from(entry.tries),
                    output: entry.output,
                    error: entry.error,
                    wake_at: entry.wake_at,
                    started_at: entry.started_at,
                    finished_at: entry.finished_at,
                },
                ["run_id", "kind", "name"],
                ["status", "tries", "output", "error", "wake_at", "finished_at"],
            )
            .await?;

        Ok(true)
    }

    async fn wait(&self, id: RunId, lease: &Lease, token: &str, number: u32) -> Result<Waited> {
        let key = id.to_string();
        if !self.holds(&key, lease).await? {
            return Ok(Waited::Lost);
        }
        if let Some(owner) = self.take(token, &key, Some(number)).await? {
            return Ok(Waited::Taken(owner));
        }

        let value: Option<String> = self
            .kept(&key, token)?
            .filter(col("number").eq(i64::from(number)))
            .use_write_connection()
            .value("value")
            .await?;
        let Some(value) = value else {
            return Ok(Waited::Waiting);
        };
        if !self.stop_waiting(id, lease, token).await? {
            return Ok(Waited::Lost);
        }

        Ok(Waited::Value(value))
    }

    async fn stop_waiting(&self, id: RunId, lease: &Lease, token: &str) -> Result<bool> {
        let key = id.to_string();
        if !self.holds(&key, lease).await? {
            return Ok(false);
        }
        self.wait_row(token, &key)?
            .update(values! { number: None::<i64>, resumed_at: None::<Timestamp> })
            .await?;

        Ok(true)
    }

    async fn resume(&self, token: &str, value: String) -> Result<Delivery> {
        let Some(owner) = self.owner(token).await? else {
            return Ok(Delivery::NotFound);
        };
        let mut numbered = false;
        for _ in 0..RESUME_TRIES {
            let last: Option<i64> = self.kept(&owner, token)?.use_write_connection().max("number").await?;
            let row = values! {
                run_id: owner.as_str(),
                token: token,
                number: last.unwrap_or(0) + 1,
                value: value.as_str(),
                created_at: system_now(),
            };
            if self.resumes()?.insert_or_ignore(row).await? == 1 {
                numbered = true;
                break;
            }
        }
        if !numbered {
            return Err(crate::error::fail(format!(
                "the workflow token `{token}` got too many resumes at once to number its value"
            )));
        }

        let arrived =
            i64::try_from(self.kept(&owner, token)?.use_write_connection().count().await?).unwrap_or(i64::MAX);
        let answered = col("token").eq(token)
            & col("run_id").eq(owner.as_str())
            & !col("number").is_null()
            & col("number").le(arrived);
        self.waits()?
            .filter(answered.clone())
            .update(values! { resumed_at: system_now() })
            .await?;
        let due = self.waits()?.filter(answered).use_write_connection().exists().await?;
        let owner = run_id(&owner)?;

        Ok(if due {
            Delivery::Due(owner)
        } else {
            Delivery::Queued(owner)
        })
    }

    async fn waiting(&self, token: &str) -> Result<Option<RunId>> {
        let run: Option<String> = self
            .waits()?
            .filter(col("token").eq(token) & !col("number").is_null())
            .use_write_connection()
            .value("run_id")
            .await?;

        run.as_deref().map(run_id).transpose()
    }

    async fn set_attributes(&self, id: RunId, lease: &Lease, attributes: BTreeMap<String, String>) -> Result<bool> {
        let key = id.to_string();
        if !self.holds(&key, lease).await? {
            return Ok(false);
        }
        self.attributes()?
            .filter(col("run_id").eq(key.as_str()))
            .delete()
            .await?;

        self.write_attributes(&key, &attributes).await?;

        Ok(true)
    }

    async fn renew(&self, id: RunId, lease: &Lease, duration: Duration) -> Result<bool> {
        let renewed = self
            .holding(&id.to_string(), lease)?
            .update(values! { leased_until: after(system_now(), duration) })
            .await?;

        Ok(renewed > 0)
    }

    async fn release(&self, id: RunId, lease: &Lease, outcome: Outcome, now: Timestamp) -> Result<bool> {
        let key = id.to_string();
        if let Outcome::Waiting { wake_at } = outcome {
            let released = self
                .holding(&key, lease)?
                .update(values! {
                    status: Status::Waiting.as_str(),
                    wake_at: wake_at,
                    leased_until: None::<Timestamp>,
                    lease_token: None::<String>,
                })
                .await?;

            return Ok(released > 0);
        }

        let Some(mut record) = self.find(id).await?.filter(|run| run.status == Status::Running) else {
            return Ok(false);
        };
        record.end(outcome, now);

        self.finish(&record, &[Status::Running], Some(lease)).await
    }

    async fn find(&self, id: RunId) -> Result<Option<RunRecord>> {
        Ok(self.select(self.run(&id.to_string())?).await?.pop())
    }

    async fn entries(&self, id: RunId) -> Result<Vec<Entry>> {
        let rows: Vec<EntryRow> = self
            .steps()?
            .filter(col("run_id").eq(id.to_string()))
            .select([
                "kind",
                "name",
                "status",
                "tries",
                "output",
                "error",
                "wake_at",
                "started_at",
                "finished_at",
            ])
            .order_by("id")
            .use_write_connection()
            .get()
            .await?;

        rows.into_iter().map(|row| entry(id, row)).collect()
    }

    async fn list(&self, filter: Filter) -> Result<Vec<RunRecord>> {
        let mut runs = self.runs()?;
        if let Some(status) = filter.status {
            runs = runs.filter(col("status").eq(status.as_str()));
        }
        if let Some(workflow) = filter.workflow {
            runs = runs.filter(col("workflow").eq(workflow));
        }
        for (name, value) in filter.attributes {
            let labelled = self
                .attributes()?
                .filter(col("name").eq(name) & col("value").eq(value))
                .select(["run_id"]);
            runs = runs.filter(col("id").is_in(labelled));
        }

        self.select(runs.order_by(col("id").desc()).limit(filter.limit as u64))
            .await
    }

    async fn cancel(&self, id: RunId, reason: Option<String>, now: Timestamp) -> Result<bool> {
        let Some(mut record) = self.find(id).await?.filter(|run| !run.status.has_ended()) else {
            return Ok(false);
        };
        record.cancel(reason, now);

        self.finish(&record, &UNFINISHED, None).await
    }

    async fn retry(&self, id: RunId, now: Timestamp) -> Result<bool> {
        let key = id.to_string();
        let retried = self
            .run(&key)?
            .filter(col("status").eq(Status::Failed.as_str()) & col("purge_data").eq(false))
            .update(values! {
                status: Status::Pending.as_str(),
                error: None::<String>,
                wake_at: now,
                finished_at: None::<Timestamp>,
            })
            .await?;
        if retried == 0 {
            return Ok(false);
        }
        self.steps()?
            .filter(col("run_id").eq(key) & col("status").eq(EntryStatus::Failed.as_str()))
            .delete()
            .await?;

        Ok(true)
    }

    async fn overdue(&self, now: Timestamp) -> Result<Vec<RunRecord>> {
        let waiting = [Status::Pending, Status::Waiting].map(Status::as_str);
        let due = col("status").is_in(waiting) & col("wake_at").le(now);
        let abandoned = col("status").eq(Status::Running.as_str())
            & (col("leased_until").is_null() | col("leased_until").le(system_now()));
        let resumed: Vec<String> = self
            .waits()?
            .filter(!col("number").is_null() & !col("resumed_at").is_null())
            .use_write_connection()
            .pluck("run_id")
            .await?;
        let mut overdue = due | abandoned;
        if !resumed.is_empty() {
            overdue |= col("status").eq(Status::Waiting.as_str()) & col("id").is_in(&resumed);
        }

        self.select(self.runs()?.filter(overdue).order_by("id")).await
    }

    async fn prune(&self, before: Timestamp) -> Result<u64> {
        let mut deleted = 0;
        loop {
            let ids: Vec<String> = self
                .runs()?
                .filter(col("finished_at").lt(before))
                .order_by("finished_at")
                .limit(CHUNK as u64)
                .use_write_connection()
                .pluck("id")
                .await?;
            if ids.is_empty() {
                return Ok(deleted);
            }

            self.steps()?.filter(col("run_id").is_in(&ids)).delete().await?;
            self.attributes()?.filter(col("run_id").is_in(&ids)).delete().await?;
            self.release_tokens(&ids).await?;
            self.forget_values(&ids).await?;
            deleted += self.runs()?.filter(col("id").is_in(&ids)).delete().await?;
        }
    }
}

/// The statuses of a run that hasn't finished.
const UNFINISHED: [Status; 3] = [Status::Pending, Status::Waiting, Status::Running];

fn unfinished() -> [&'static str; 3] {
    UNFINISHED.map(Status::as_str)
}

/// The time on the system's clock, which leases use.
fn system_now() -> Timestamp {
    Timestamp::now()
}

fn after(now: Timestamp, lease: Duration) -> Timestamp {
    now.checked_add(lease).unwrap_or(Timestamp::MAX)
}

fn run_id(id: &str) -> Result<RunId> {
    id.parse()
        .map_err(|error| crate::error::fail(format!("the workflow run ID `{id}` is invalid: {error}")))
}

fn run_record(
    (id, workflow, input, context, connection, queue, status, output, error, wake_at, created_at, finished_at, purge): RunRow,
) -> Result<RunRecord> {
    let status = Status::from_name(&status)
        .ok_or_else(|| crate::error::fail(format!("the workflow run `{id}` has an invalid status `{status}`")))?;

    Ok(RunRecord {
        status,
        output,
        error,
        wake_at,
        created_at,
        finished_at,
        attributes: BTreeMap::new(),
        purge,
        id: run_id(&id)?,
        workflow,
        input,
        context,
        connection,
        queue,
    })
}

fn entry(
    run: RunId,
    (kind, name, status, tries, output, error, wake_at, started_at, finished_at): EntryRow,
) -> Result<Entry> {
    let invalid = |what: &str, value: &str| {
        crate::error::fail(format!(
            "the workflow run `{run}` has an entry with an invalid {what} `{value}`"
        ))
    };

    Ok(Entry {
        kind: Kind::from_name(&kind).ok_or_else(|| invalid("kind", &kind))?,
        status: EntryStatus::from_name(&status).ok_or_else(|| invalid("status", &status))?,
        tries: u32::try_from(tries).unwrap_or(0),
        output,
        error,
        wake_at,
        started_at,
        finished_at,
        name,
    })
}
