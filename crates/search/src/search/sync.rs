//! Keeping each searchable model's index in step with its table.
//!
//! A model event collects the row's key and syncs it, inline or from a debounced job. A sync reads
//! the rows through the model's `indexed` query when it runs: the rows it finds go into the index,
//! and the keys it doesn't find leave it. A late or repeated sync therefore still leaves the index
//! matching the database.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use futures_util::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::Value as Json;
use sha2::{Digest, Sha256};

use super::Searchable;
use super::config::Search as Settings;
use super::engine::{self, ErasedEngine};
use super::index::{Document, EMBEDDING_COLUMN, Index, key_json, vector_json};
use super::semantic;
use crate::Result;
use crate::db::{Builder, Values, Vector, col};
use crate::error::ErrorContext as _;
use crate::event::{Dispatcher, Event};
use crate::model::{Created, Deleted, Updated};
use crate::queue::{Attempt, Job, JobOptions};
use crate::time::ExactDuration;

/// How many rows a bulk sync or an import reads and writes at a time.
const CHUNK: usize = 500;

/// How long a failed sync waits before each retry, so it outlasts an engine that fails for a
/// moment. The last delay repeats.
fn backoff() -> [ExactDuration; 3] {
    [1, 5, 30].map(|seconds| Duration::from_secs(seconds).into())
}

/// How long a sync may hold a row's lock.
const LOCK_TTL: Duration = Duration::from_secs(60);

tokio::task_local! {
    static MUTED: ();
}

/// Run `callback` without syncing model writes to their indexes, such as in a seeder that imports
/// afterward, and return what it returns.
///
/// A write inside a transaction syncs when the transaction commits, and a write made inside
/// `callback` stays unsynced even when the commit comes after `callback` returns, as in `db:seed`,
/// which runs the seeders in a transaction.
///
/// Other listeners of model events still run. Work that `callback` spawns with `tokio::spawn`
/// still syncs. [`sync`] still syncs inside `callback`, because you call it on purpose.
///
/// ```no_run
/// # use laravel::model::{create, model};
/// # use laravel::search::{self, Searchable};
/// # #[model(searchable)]
/// # pub struct Post {
/// #     pub id: i64,
/// #     #[search]
/// #     pub title: String,
/// # }
/// # impl Searchable for Post {}
/// # async fn seed() -> laravel::Result<()> {
/// search::without_syncing(async || {
///     create!(Post { title: "Hello" }).await?;
///     Ok(())
/// })
/// .await?;
/// # Ok(())
/// # }
/// ```
///
/// # Errors
///
/// Returns the error that `callback` returns.
pub async fn without_syncing<T>(callback: impl AsyncFnOnce() -> Result<T>) -> Result<T> {
    MUTED.scope((), callback()).await
}

fn muted() -> bool {
    MUTED.try_with(|()| ()).is_ok()
}

/// Make the index match the database for `rows`: a model, a list of models, or a model query.
///
/// Writes through a query, `insert`, and `upsert` dispatch no model events, so sync their rows
/// yourself. The sync reads each row through the model's `indexed` query, indexes the rows it
/// finds, and removes the others. With `SEARCH_QUEUE=true`, it dispatches a job for each 500
/// rows instead.
///
/// On the `database` engine the index is the table, so there's nothing to sync, except a model's
/// embeddings: a model that declares `#[model(searchable(embedding(dimensions = N)))]` embeds the
/// rows on every engine.
///
/// ```no_run
/// # use laravel::model::{model, BelongsTo};
/// # use laravel::search::Searchable;
/// # #[model(searchable)] pub struct Post { pub id: i64, #[search] pub title: String, pub user_id: i64, pub published: bool }
/// # impl Searchable for Post {}
/// # async fn example() -> laravel::Result<()> {
/// use laravel::search;
///
/// Post::query().filter(Post::user_id.eq(7)).update().published(false).await?;
///
/// search::sync(Post::query().filter(Post::user_id.eq(7))).await?;
/// # Ok(()) }
/// ```
///
/// # Errors
///
/// Fails when the query fails, when the engine fails, or when a job can't be dispatched.
pub async fn sync<M: Searchable>(rows: impl IntoSync<M>) -> Result<()> {
    let keys = rows.__keys().await?;
    let target = engine::current().await?;
    if target.is_none() && !embeds::<M>() {
        return Ok(());
    }
    let queued = Settings::current().queue;
    for chunk in keys.chunks(CHUNK) {
        if queued {
            dispatch_chunk::<M>(chunk.to_vec()).await?;
        } else {
            write::<M>(target.as_ref(), chunk.to_vec()).await?;
        }
    }

    Ok(())
}

/// The rows that [`sync`] takes: a model, a list of models, or a model query.
#[diagnostic::on_unimplemented(
    message = "`search::sync` can't sync `{Self}`",
    label = "expected a model, a list of models, or a model query",
    note = "pass a searchable model, such as `&post`, a `Vec` or slice of them, or a query such as `Post::query()`"
)]
pub trait IntoSync<M: Searchable> {
    #[doc(hidden)]
    fn __keys(self) -> BoxFuture<'static, Result<Vec<Json>>>;
}

fn keys_of<'a, M: Searchable>(models: impl IntoIterator<Item = &'a M>) -> BoxFuture<'static, Result<Vec<Json>>> {
    let keys = models
        .into_iter()
        .map(|model| key_json::<M>(M::META.key.get(model)))
        .collect::<Result<Vec<_>>>();
    Box::pin(async move { keys })
}

impl<M: Searchable> IntoSync<M> for M {
    fn __keys(self) -> BoxFuture<'static, Result<Vec<Json>>> {
        keys_of([&self])
    }
}

impl<M: Searchable> IntoSync<M> for &M {
    fn __keys(self) -> BoxFuture<'static, Result<Vec<Json>>> {
        keys_of([self])
    }
}

impl<M: Searchable> IntoSync<M> for Vec<M> {
    fn __keys(self) -> BoxFuture<'static, Result<Vec<Json>>> {
        keys_of(&self)
    }
}

impl<M: Searchable> IntoSync<M> for &[M] {
    fn __keys(self) -> BoxFuture<'static, Result<Vec<Json>>> {
        keys_of(self)
    }
}

impl<M: Searchable> IntoSync<M> for &Vec<M> {
    fn __keys(self) -> BoxFuture<'static, Result<Vec<Json>>> {
        keys_of(self)
    }
}

impl<M: Searchable> IntoSync<M> for Builder<M> {
    fn __keys(self) -> BoxFuture<'static, Result<Vec<Json>>> {
        let keys = self.pluck(M::META.key);
        Box::pin(async move { keys.await?.iter().map(key_json::<M>).collect::<Result<Vec<_>>>() })
    }
}

/// A searchable model, which `#[model(searchable)]` registers so that its writes sync, its jobs
/// find it, and the commands can name it.
#[doc(hidden)]
#[derive(Debug)]
pub struct __Registration {
    index: &'static str,
    model: &'static str,
    listen: fn(&mut Dispatcher),
    sync_row: fn(Json, Wait) -> BoxFuture<'static, Result<bool>>,
    sync_chunk: fn(Vec<Json>) -> BoxFuture<'static, Result<()>>,
    import: fn(bool) -> BoxFuture<'static, Result<Imported>>,
    index_of: fn() -> Index,
}

inventory::collect!(__Registration);

impl __Registration {
    #[must_use]
    pub const fn new<M: Searchable>() -> Self {
        Self {
            index: M::__INDEX,
            model: M::META.name,
            listen: listen_to::<M>,
            sync_row: sync_row::<M>,
            sync_chunk: sync_chunk::<M>,
            import: import::<M>,
            index_of: Index::of::<M>,
        }
    }

    fn find(index: &str) -> Result<&'static Self> {
        inventory::iter::<Self>
            .into_iter()
            .find(|registration| registration.index == index)
            .ok_or_else(|| {
                crate::error::fail(format!(
                    "no searchable model has the index `{index}`: was it renamed after the sync was queued?"
                ))
            })
    }

    /// The searchable model whose struct or index is named `name`. The index's name may include
    /// the configured prefix, as the commands print it, or leave it out.
    pub(crate) fn named(name: &str) -> Option<&'static Self> {
        inventory::iter::<Self>.into_iter().find(|registration| {
            registration.model == name || registration.index == name || registration.index_of().name == name
        })
    }

    pub(crate) const fn model(&self) -> &'static str {
        self.model
    }

    /// Index and embed every row that `indexed` returns, after flushing the index when `fresh`.
    pub(crate) fn import(&self, fresh: bool) -> BoxFuture<'static, Result<Imported>> {
        (self.import)(fresh)
    }

    /// The model's index, with the current application's prefix.
    pub(crate) fn index_of(&self) -> Index {
        (self.index_of)()
    }

    /// Every searchable model.
    pub(crate) fn all() -> impl Iterator<Item = &'static Self> {
        inventory::iter::<Self>.into_iter()
    }
}

/// Sync every searchable model's writes, as the search service provider does.
pub fn listen(events: &mut Dispatcher) {
    for registration in inventory::iter::<__Registration> {
        (registration.listen)(events);
    }
}

/// Fail when two searchable models share an index, because a queued sync finds its model by the
/// index's name.
///
/// # Errors
///
/// Fails with the two models and the index they share.
pub fn check_registrations() -> Result<()> {
    crate::queue::duplicate_names(
        "searchable models",
        "#[model(searchable(index = \"..\"))]",
        inventory::iter::<__Registration>
            .into_iter()
            .map(|registration| (registration.index, registration.model)),
    )
    .map_err(crate::error::fail)
}

/// Listen at dispatch, inside the write's transaction, so [`without_syncing`] around the write
/// mutes its sync, and sync after the commit.
fn listen_to<M: Searchable>(events: &mut Dispatcher) {
    events
        .listen_at_dispatch(created::<M>)
        .listen_at_dispatch(updated::<M>)
        .listen_at_dispatch(deleted::<M>);
}

async fn created<M: Searchable>(event: Event<Created<M>>) -> Result<()> {
    changed::<M>(&event.model).await
}

async fn updated<M: Searchable>(event: Event<Updated<M>>) -> Result<()> {
    if !event.model.needs_reindex(&event.changes) {
        return Ok(());
    }
    changed::<M>(&event.model).await
}

async fn deleted<M: Searchable>(event: Event<Deleted<M>>) -> Result<()> {
    changed::<M>(&event.model).await
}

/// Sync one written row once its transaction commits: inline under its lock, or from a job
/// debounced by its index and key. A rollback discards the sync.
///
/// The write is already saved, so a sync that fails doesn't fail it: the error is reported, and
/// `search:import` or `search::sync` sends the index the rows it missed.
async fn changed<M: Searchable>(model: &M) -> Result<()> {
    if muted() {
        return Ok(());
    }
    let key = key_json::<M>(M::META.key.get(model))?;
    crate::db::after_commit(move || async move {
        if let Err(error) = sync_written::<M>(key.clone()).await {
            let model = M::META.name;
            let error = error.context(format!(
                "the write of `{model}` {key} is saved, but syncing it failed, so the index may be stale; sync the \
                 row again with `search::sync`, or run `search:import {model}`"
            ));
            crate::error::report_from_framework(error);
        }
        Ok(())
    })
    .await
}

async fn sync_written<M: Searchable>(key: Json) -> Result<()> {
    if engine::current().await?.is_none() && !embeds::<M>() {
        return Ok(());
    }
    if Settings::current().queue {
        crate::queue::dispatch(SyncRows {
            index: M::__INDEX.to_owned(),
            keys: vec![key],
        })
        .await?;
        return Ok(());
    }

    sync_row::<M>(key, Wait::Block).await.map(drop)
}

/// What a row's sync does when another sync of the row holds its lock.
#[derive(Debug, Clone, Copy)]
enum Wait {
    /// Wait for the other sync to finish, as an inline sync does.
    Block,
    /// Give up, so the job releases itself back onto the queue.
    Skip,
}

/// Sync one row under its lock, so a slow sync that read the row earlier can't overwrite a newer
/// one. Returns `false` when the lock is held and `wait` is `Skip`.
fn sync_row<M: Searchable>(key: Json, wait: Wait) -> BoxFuture<'static, Result<bool>> {
    Box::pin(async move {
        let target = engine::current().await?;
        if target.is_none() && !embeds::<M>() {
            return Ok(true);
        }
        let lock = crate::cache::lock(&format!("laravel:search:{}:{key}", Index::of::<M>().name), LOCK_TTL)?;
        let write = || write::<M>(target.as_ref(), vec![key]);
        match wait {
            Wait::Block => lock.block(Duration::from_secs(10)).get(write).await.map(|()| true),
            Wait::Skip => Ok(lock.get(write).await?.is_some()),
        }
    })
}

fn sync_chunk<M: Searchable>(keys: Vec<Json>) -> BoxFuture<'static, Result<()>> {
    Box::pin(async move {
        let target = engine::current().await?;
        if target.is_none() && !embeds::<M>() {
            return Ok(());
        }
        write::<M>(target.as_ref(), keys).await
    })
}

/// Whether the application embeds `M`'s rows, which a sync stores in the table on the `database`
/// engine.
const fn embeds<M: Searchable>() -> bool {
    M::__DIMENSIONS.is_some()
}

/// Read `keys` through `indexed`, embed and upsert the rows it returns, and delete the keys it
/// doesn't. `target` is `None` on the `database` engine, which only embeds.
async fn write<M: Searchable>(target: Option<&Arc<dyn ErasedEngine>>, keys: Vec<Json>) -> Result<()> {
    let typed = keys
        .iter()
        .map(|key| Ok(serde_json::from_value::<M::Key>(key.clone())?))
        .collect::<Result<Vec<_>>>()?;
    let models = M::indexed(crate::model::__query::<M>())
        .use_write_connection()
        .find_many(typed)
        .await?;
    let found = models
        .iter()
        .map(|model| Ok(key_json::<M>(M::META.key.get(model))?.to_string()))
        .collect::<Result<HashSet<String>>>()?;
    let missing: Vec<Json> = keys
        .into_iter()
        .filter(|key| !found.contains(&key.to_string()))
        .collect();

    let index = Index::of::<M>();
    index_rows(target, &index, &models).await?;
    if let Some(target) = target
        && !missing.is_empty()
    {
        target.delete(&index, &missing).await?;
    }

    Ok(())
}

/// Embed `models` and upsert their documents. `target` is `None` on the `database` engine, which
/// stores the embeddings in the table instead.
async fn index_rows<M: Searchable>(target: Option<&Arc<dyn ErasedEngine>>, index: &Index, models: &[M]) -> Result<()> {
    let mut documents = models.iter().map(Document::of).collect::<Result<Vec<_>>>()?;
    embed_rows(target.is_none(), index, models, &mut documents).await?;
    if let Some(target) = target
        && !documents.is_empty()
    {
        target.upsert(index, &documents).await?;
    }

    Ok(())
}

/// Embed each row's [`embedding_input`](Searchable::embedding_input), for a model the application
/// embeds: into the table's embedding column with a query, which dispatches no model events, when
/// `in_table`, as on the `database` engine, and otherwise into the row's document. A row with blank
/// text isn't embedded: its column is cleared, and its document holds no embedding. The `discard`
/// engine embeds nothing.
async fn embed_rows<M: Searchable>(
    in_table: bool,
    index: &Index,
    models: &[M],
    documents: &mut [Document],
) -> Result<()> {
    if index.dimensions.is_none() || engine::discards() {
        return Ok(());
    }
    let mut texts = Vec::new();
    let mut embedded = Vec::new();
    for (position, (model, document)) in models.iter().zip(documents.iter()).enumerate() {
        let text = model
            .embedding_input()
            .unwrap_or_else(|| document.text(index.fields.iter().filter(|field| field.text.is_some())));
        if !text.trim().is_empty() {
            texts.push(text);
            embedded.push(position);
        } else if in_table {
            store(model, None).await?;
        }
    }
    if texts.is_empty() {
        return Ok(());
    }

    let vectors = semantic::embed(index, "sync", texts, false).await?;
    for (position, vector) in embedded.into_iter().zip(vectors) {
        if in_table {
            store(&models[position], Some(vector)).await?;
        } else {
            documents[position]
                .fields
                .insert(EMBEDDING_COLUMN.to_owned(), vector_json(&vector));
        }
    }

    Ok(())
}

/// Write `vector`, or NULL, to `model`'s embedding column with a query on the model's connection,
/// which dispatches no model events and leaves `updated_at` alone.
async fn store<M: Searchable>(model: &M, vector: Option<Vector>) -> Result<()> {
    let key = M::META.key.get(model);
    let mut table = crate::db::table(M::META.table);
    if let Some(connection) = M::META.connection {
        table = table.connection(connection);
    }
    table
        .filter(col(M::META.key.name()).eq(key.clone()))
        .update(Values::new().set(EMBEDDING_COLUMN, vector))
        .await
        .with_context(|| format!("storing the embedding of `{}` {key}", M::META.name))?;

    Ok(())
}

/// What `search:import` did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Imported {
    /// The `database` engine searches the table, and the model has no embeddings to fill.
    Nothing,
    /// The `discard` engine keeps nothing, so nothing is indexed or embedded.
    Discarded,
    /// The rows went to the index, or to the queue when `queued`.
    Rows { rows: u64, queued: bool },
    /// On the `database` engine, which keeps no index, the rows had their embeddings stored, or
    /// went to the queue when `queued`.
    Embedded { rows: u64, queued: bool },
}

fn import<M: Searchable>(fresh: bool) -> BoxFuture<'static, Result<Imported>> {
    Box::pin(async move {
        if engine::discards() {
            return Ok(Imported::Discarded);
        }
        let target = engine::current().await?;
        let index = Index::of::<M>();
        match &target {
            None if index.dimensions.is_none() => return Ok(Imported::Nothing),
            Some(target) if fresh => target.flush(&index).await?,
            _ => {}
        }
        let queued = Settings::current().queue;
        let query = M::indexed(crate::model::__query::<M>());
        let mut rows = 0;
        let mut after: Option<M::Key> = None;
        loop {
            let mut page = query.clone();
            if let Some(last) = after.take() {
                page = page.filter(M::META.key.expr().gt(last));
            }
            let models = page
                .unordered()
                .order_by(M::META.key.expr().asc())
                .limit(CHUNK as u64)
                .get()
                .await?;
            let Some(last) = models.last() else {
                break;
            };
            after = Some(M::META.key.get(last).clone());
            rows += models.len() as u64;
            if queued {
                let keys = models
                    .iter()
                    .map(|model| key_json::<M>(M::META.key.get(model)))
                    .collect::<Result<Vec<_>>>()?;
                dispatch_chunk::<M>(keys).await?;
            } else {
                index_rows(target.as_ref(), &index, &models).await?;
            }
            if models.len() < CHUNK {
                break;
            }
        }

        Ok(if target.is_some() {
            Imported::Rows { rows, queued }
        } else {
            Imported::Embedded { rows, queued }
        })
    })
}

/// Queue the sync of up to 500 rows, from [`sync`] or `search:import`, to run without waiting
/// for more writes.
async fn dispatch_chunk<M: Searchable>(keys: Vec<Json>) -> Result<()> {
    crate::queue::dispatch(SyncRows {
        index: M::__INDEX.to_owned(),
        keys,
    })
    .delay(Duration::ZERO)
    .await?;

    Ok(())
}

/// The queued sync of rows: one written row, debounced by its index and key, or up to 500 rows
/// from [`sync`] or `search:import`, which run without waiting.
#[derive(Serialize, Deserialize)]
struct SyncRows {
    index: String,
    keys: Vec<Json>,
}

crate::queue::__queueable::serde_queueable!(SyncRows);

impl Job for SyncRows {
    const NAME: &'static str = "laravel.search.sync";

    /// A row's sync releases itself for a second while another sync of the row holds its lock,
    /// and each release counts as one of its tries.
    fn options() -> JobOptions {
        let settings = Settings::current();
        JobOptions::new()
            .tries(10)
            .backoff(backoff())
            .debounce_for(settings.debounce_for)
            .max_wait(settings.max_wait)
    }

    /// The prefixed index name and the key, so applications with different `SEARCH_PREFIX`es that
    /// share a cache don't debounce each other's syncs. A chunk's ID holds a hash of its keys,
    /// and the chunk runs without waiting, so only the same chunk replaces it.
    fn debounce_id(&self) -> String {
        let keys = match self.keys.as_slice() {
            [key] => key.to_string(),
            keys => {
                let joined: Vec<String> = keys.iter().map(ToString::to_string).collect();
                hex::encode(Sha256::digest(joined.join(",")))
            }
        };
        format!("{}{}:{keys}", Settings::current().prefix, self.index)
    }

    /// A failure names the model and the rows, so the failed job says which rows to sync again.
    async fn handle(self, attempt: &Attempt) -> Result<()> {
        let registration = __Registration::find(&self.index)?;
        let model = registration.model();
        if let [key] = self.keys.as_slice() {
            let row = format!("syncing `{model}` {key}");
            if !(registration.sync_row)(key.clone(), Wait::Skip).await.context(row)? {
                attempt.release(Duration::from_secs(1));
            }
            return Ok(());
        }
        let mut keys: Vec<String> = self.keys.iter().take(3).map(ToString::to_string).collect();
        if self.keys.len() > 3 {
            keys.push(format!("and {} more", self.keys.len() - 3));
        }
        let rows = format!(
            "syncing {} `{model}` rows, with the keys {}",
            self.keys.len(),
            keys.join(", ")
        );
        (registration.sync_chunk)(self.keys).await.context(rows)
    }
}

inventory::submit! { crate::queue::__Registration::new::<SyncRows>() }
