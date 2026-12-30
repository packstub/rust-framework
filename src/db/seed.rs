//! The `db:seed` command.

use std::collections::BTreeSet;

use tokio::sync::mpsc::unbounded_channel;

use super::DatabaseManager;
use super::commands::on_database;
use super::seeders::{__Seeder, Seeders, SeedersInternals as _, run};
use crate::Result;
use crate::console::ConsoleInternals as _;
use crate::console::markup::clean;
use crate::console::theme::elapsed;
use crate::console::{Commands, Console, clap};
use crate::container::Inject;
use crate::context::{Context, Internals as _};

pub(crate) fn register(commands: &mut Commands) {
    commands.add::<Seed>();
}

/// Seed the database.
#[derive(clap::Parser)]
#[command(name = "db:seed")]
struct Seed {
    /// The seeder to run, instead of the default.
    seeder: Option<String>,
    /// The database connection to use.
    #[arg(long, value_name = "CONNECTION")]
    database: Option<String>,
    /// Run without asking for confirmation in production.
    #[arg(long)]
    force: bool,
}

#[crate::console::command]
impl Seed {
    async fn handle(
        self,
        manager: Inject<DatabaseManager>,
        seeders: Inject<Seeders>,
        console: &mut Console,
    ) -> Result<u8> {
        let seeder = seeders.find(self.seeder.as_deref())?;
        if let Some(database) = &self.database {
            manager.connection(database)?;
        }
        if !console.confirm_to_proceed(self.force).await? {
            return Ok(1);
        }

        on_database(&manager, self.database, seed(seeder, console)).await
    }
}

/// Run a seeder for a console command, with a line for it and each seeder it calls as each finishes.
pub(crate) async fn seed(seeder: &'static __Seeder, console: &mut Console) -> Result<u8> {
    let (sender, mut receiver) = unbounded_channel();
    let seeding = run((seeder.run)(), BTreeSet::new(), Some(sender));
    let showing = async {
        let mut reported = false;
        while let Some(finished) = receiver.recv().await {
            let duration = console.muted(&elapsed(finished.duration));
            match (finished.failed, finished.error) {
                (false, _) => console.success(format!("{}  {duration}", finished.name)),
                (true, Some(error)) => {
                    reported = true;
                    console.error(format!("{} failed  {duration}\n{}", finished.name, clean(&error)));
                }
                (true, None) => console.error(format!("{} failed  {duration}", finished.name)),
            }
        }
        reported
    };
    let (seeded, reported) = tokio::join!(seeding, showing);
    if let Err(error) = seeded {
        if reported {
            Context::expect("db:seed").report_rendered(&error);
            return Ok(1);
        }
        return Err(error);
    }

    console.success("Database seeded.");
    Ok(0)
}
