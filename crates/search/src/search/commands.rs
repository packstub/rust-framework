//! The `search:import`, `search:flush`, `search:index`, and `search:delete-index` commands.

use std::sync::Arc;

use super::config::Search as Settings;
use super::engine::{self, ErasedEngine};
use super::sync::{__Registration, Imported};
use crate::Result;
use crate::console::{Commands, Console, clap};

pub fn register(commands: &mut Commands) {
    commands
        .add::<Import>()
        .add::<Flush>()
        .add::<SyncIndex>()
        .add::<DeleteIndex>();
}

/// Import a searchable model's rows into its index.
#[derive(clap::Parser)]
#[command(name = "search:import")]
struct Import {
    /// The model's struct name, such as `Post`, or its index's name.
    #[arg(value_name = "MODEL")]
    model: String,
    /// Remove every document from the index first.
    #[arg(long)]
    fresh: bool,
}

#[crate::console::command]
impl Import {
    async fn handle(self, console: &mut Console) -> Result<()> {
        let registration = find(&self.model)?;
        let model = registration.model();
        let rows = |count: u64| if count == 1 { "row" } else { "rows" };
        match registration.import(self.fresh).await? {
            Imported::Nothing => console.info(no_indexes("database")),
            Imported::Discarded => console.info(no_indexes("discard")),
            Imported::Rows { rows: count, queued } => console.success(format!(
                "{count} `{model}` {} {} index `{}`.",
                rows(count),
                if queued {
                    "queued for import into"
                } else {
                    "imported into"
                },
                registration.index_of().name
            )),
            Imported::Embedded { rows: count, queued } => console.success(format!(
                "{count} `{model}` {} {}.",
                rows(count),
                if queued { "queued for embedding" } else { "embedded" }
            )),
        }

        Ok(())
    }
}

/// Remove all documents from a model's search index.
#[derive(clap::Parser)]
#[command(name = "search:flush")]
struct Flush {
    /// The model's struct name, such as `Post`, or its index's name.
    #[arg(value_name = "MODEL")]
    model: String,
}

#[crate::console::command]
impl Flush {
    async fn handle(self, console: &mut Console) -> Result<()> {
        let registration = find(&self.model)?;
        if let Some(engine) = indexed_engine(console).await? {
            let index = registration.index_of();
            engine.flush(&index).await?;
            console.success(format!("Index `{}` flushed.", index.name));
        }

        Ok(())
    }
}

/// Create each searchable model's index and update its settings.
///
/// Creates an index that's missing, and sends the settings the model's `#[search]` marks derive.
/// Run it on every deploy.
#[derive(clap::Parser)]
#[command(name = "search:index")]
struct SyncIndex {
    /// One model's struct name, such as `Post`, or its index's name. Without it, every searchable
    /// model's index.
    #[arg(value_name = "MODEL")]
    model: Option<String>,
}

#[crate::console::command]
impl SyncIndex {
    async fn handle(self, console: &mut Console) -> Result<()> {
        let registrations = match &self.model {
            Some(model) => vec![find(model)?],
            None => __Registration::all().collect(),
        };
        let Some(engine) = indexed_engine(console).await? else {
            return Ok(());
        };
        if registrations.is_empty() {
            console.info("No model is declared `#[model(searchable)]`, so there's no index to create.");
        }
        for registration in registrations {
            let index = registration.index_of();
            engine.sync_index(&index).await?;
            console.success(format!("Index `{}` synced.", index.name));
        }

        Ok(())
    }
}

/// Delete a search index.
#[derive(clap::Parser)]
#[command(name = "search:delete-index")]
struct DeleteIndex {
    /// A searchable model's struct name, such as `Post`, or any index's name, such as
    /// `old_posts`, which gets `SEARCH_PREFIX` unless it already starts with it.
    #[arg(value_name = "NAME")]
    model: String,
}

#[crate::console::command]
impl DeleteIndex {
    async fn handle(self, console: &mut Console) -> Result<()> {
        // An index no model uses any more, such as one left behind by a rename, is deleted by its...
        // name...
        let name = match __Registration::named(&self.model) {
            Some(registration) => registration.index_of().name,
            None => {
                let prefix = Settings::current().prefix;
                if self.model.starts_with(&prefix) {
                    self.model
                } else {
                    format!("{prefix}{}", self.model)
                }
            }
        };
        // Any name succeeds on every engine, so a deploy script that deletes an index after a...
        // rename runs in every environment, and runs again...
        let Some(engine) = indexed_engine(console).await? else {
            return Ok(());
        };
        if engine.delete_index(&name).await? {
            console.success(format!("Index `{name}` deleted."));
        } else {
            console.info(format!("Index `{name}` doesn't exist, so there's nothing to delete."));
        }

        Ok(())
    }
}

/// The line a command prints when `engine` keeps no indexes, so there's nothing to do.
fn no_indexes(engine: &str) -> String {
    format!("The `{engine}` engine keeps no indexes, so there's nothing to do.")
}

/// The searchable models' names, in order, each in backticks.
fn searchable_models() -> String {
    let mut models: Vec<String> = __Registration::all()
        .map(|registration| format!("`{}`", registration.model()))
        .collect();
    models.sort();
    models.join(", ")
}

/// The configured engine, or `None` after saying there's nothing to do when it keeps no indexes:
/// `database`, which searches each model's table, or `discard`, which keeps nothing.
async fn indexed_engine(console: &mut Console) -> Result<Option<Arc<dyn ErasedEngine>>> {
    let name = match engine::current().await? {
        Some(_) if engine::discards() => "discard",
        Some(engine) => return Ok(Some(engine)),
        None => "database",
    };
    console.info(no_indexes(name));

    Ok(None)
}

fn find(model: &str) -> Result<&'static __Registration> {
    __Registration::named(model).ok_or_else(|| {
        crate::error::fail(match searchable_models() {
            models if models.is_empty() => {
                format!("no searchable model is called `{model}`, and no model is declared `#[model(searchable)]`")
            }
            models => format!("no searchable model is called `{model}`; the searchable models are {models}"),
        })
    })
}
