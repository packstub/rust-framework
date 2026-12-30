//! Seeders, which are functions marked [`#[seeder]`](crate::db::seeder) that fill a database with
//! rows.
//!
//! A seeding run calls one seeder in a transaction on the default connection. Every seeder that it
//! calls runs at most once in the run, and a failure rolls back the whole run.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use futures_util::future::BoxFuture;
use tokio::sync::mpsc::UnboundedSender;

use super::DatabaseManager;
use crate::Result;

/// A seeder, registered by [`#[seeder]`](crate::db::seeder) for discovery.
#[doc(hidden)]
#[derive(Debug)]
pub struct __Seeder {
    pub crate_name: &'static str,
    pub name: &'static str,
    pub path: fn() -> &'static str,
    pub default: bool,
    pub run: fn() -> BoxFuture<'static, Result<()>>,
}
inventory::collect!(__Seeder);

/// The seeders that `db:seed` and `migrate --seed` can run by name.
///
/// An application discovers the seeders in its `app` crate. You may add seeders from other crates
/// with [`with_seeders`](crate::foundation::ApplicationBuilder::with_seeders).
#[derive(Debug, Default)]
pub struct Seeders {
    seeders: BTreeMap<&'static str, &'static __Seeder>,
    discovered: HashSet<String>,
    conflicts: Vec<String>,
}

impl Seeders {
    /// Add the [`#[seeder]`](macro@crate::db::seeder) functions of the crate named `crate_name`,
    /// and return `self` so that you may discover more crates. Discovering the same crate again
    /// does nothing.
    ///
    /// ```
    /// laravel::Application::configure().with_seeders(|seeders, _| {
    ///     seeders.discover(env!("CARGO_CRATE_NAME"));
    /// });
    /// ```
    pub fn discover(&mut self, crate_name: &str) -> &mut Self {
        if !self.discovered.insert(crate_name.to_owned()) {
            return self;
        }

        let mut seeders: Vec<_> = inventory::iter::<__Seeder>
            .into_iter()
            .filter(|seeder| seeder.crate_name == crate_name)
            .collect();
        seeders.sort_unstable_by_key(|seeder| (seeder.path)());
        for seeder in seeders {
            if let Some(previous) = self.seeders.insert(seeder.name, seeder) {
                self.conflicts.push(format!(
                    "seeder `{}` is defined by both `{}` and `{}`",
                    seeder.name,
                    (previous.path)(),
                    (seeder.path)()
                ));
            }
        }

        self
    }

    /// Check the discovered seeders.
    ///
    /// # Errors
    /// Fails when two seeders share a name, or when more than one seeder is the default.
    #[doc(hidden)]
    pub fn validate(&self) -> Result<(), String> {
        if let Some(conflict) = self.conflicts.first() {
            return Err(conflict.clone());
        }
        let defaults: Vec<_> = self
            .seeders
            .values()
            .filter(|seeder| seeder.default)
            .map(|seeder| format!("`{}`", (seeder.path)()))
            .collect();
        if defaults.len() > 1 {
            return Err(format!(
                "only one seeder may be `#[seeder(default)]`, but {} are",
                defaults.join(" and ")
            ));
        }
        Ok(())
    }
}

/// Framework-only operations on [`Seeders`], unexported by `laravel`.
pub trait SeedersInternals {
    /// The seeder named `name`, or the default seeder without one.
    fn find(&self, name: Option<&str>) -> Result<&'static __Seeder>;
}

impl SeedersInternals for Seeders {
    fn find(&self, name: Option<&str>) -> Result<&'static __Seeder> {
        let found = match name {
            Some(name) => self.seeders.get(name),
            None => self.seeders.values().find(|seeder| seeder.default),
        };
        found.copied().ok_or_else(|| {
            let message = match (name, self.seeders.is_empty()) {
                (_, true) => "there are no seeders; mark an async function with `#[seeder]`".to_owned(),
                (None, false) => "there's no default seeder; mark one with `#[seeder(default)]`".to_owned(),
                (Some(name), false) => {
                    let names: Vec<_> = self.seeders.keys().map(|name| format!("`{name}`")).collect();
                    format!("seeder `{name}` isn't defined; the seeders are {}", names.join(", "))
                }
            };
            crate::error::fail(message)
        })
    }
}

tokio::task_local! {
    static RUN: Arc<Run>;
}

/// One seeding run: the seeders that have run, and where to report each one as it finishes.
struct Run {
    ran: Mutex<BTreeSet<String>>,
    failed: AtomicBool,
    finished: Option<UnboundedSender<Finished>>,
}

/// A seeder that finished, for the console to show.
#[derive(Debug)]
pub struct Finished {
    pub name: &'static str,
    pub duration: Duration,
    pub failed: bool,
    pub error: Option<String>,
}

/// Run a seeder's body once per run. Outside a run, such as when
/// a command calls a seeder, the body runs every time.
#[doc(hidden)]
pub async fn __seed(name: &'static str, body: impl Future<Output = Result<()>>) -> Result<()> {
    let Ok(run) = RUN.try_with(Arc::clone) else {
        return body.await;
    };
    if !run
        .ran
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(name.to_owned())
    {
        return Ok(());
    }

    let started = Instant::now();
    let result = body.await;
    let first_failure = result.is_err() && !run.failed.swap(true, Ordering::Relaxed);
    if let Some(finished) = &run.finished {
        let _ = finished.send(Finished {
            name,
            duration: started.elapsed(),
            failed: result.is_err(),
            error: first_failure
                .then(|| result.as_ref().err().map(|error| format!("{error:#}")))
                .flatten(),
        });
    }
    result.map_err(|error| match first_failure {
        false => error,
        true => error.context(format!("seeder `{name}` failed")),
    })
}

/// Run a seeder, and the seeders it calls, in one transaction on the default connection. The seeders
/// in `ran` count as already run. Returns them with every seeder that ran.
///
/// The seeder's future is boxed, because seeders' futures are large in debug builds, and a run nests
/// inside the boot, command, and test futures, which a test thread's 2 MiB stack can't hold.
pub async fn run(
    seeder: BoxFuture<'static, Result<()>>,
    ran: BTreeSet<String>,
    finished: Option<UnboundedSender<Finished>>,
) -> Result<BTreeSet<String>> {
    let run = Arc::new(Run {
        ran: Mutex::new(ran),
        failed: AtomicBool::new(false),
        finished,
    });
    Box::pin(super::transaction(async |_| RUN.scope(Arc::clone(&run), seeder).await)).await?;

    let mut ran = run.ran.lock().unwrap_or_else(PoisonError::into_inner);
    Ok(std::mem::take(&mut *ran))
}

/// Seed a test's database, inside its transaction. The seeders that seeded the database before, with
/// `seed_once` or earlier in the test, count as already run.
///
/// # Errors
///
/// Fails without [`refresh_database`](crate::foundation::ApplicationBuilder::refresh_database), so a
/// test never seeds a development database, or when the seeder fails.
pub async fn seed_test(manager: &DatabaseManager, seeder: BoxFuture<'static, Result<()>>) -> Result<()> {
    let Some(seeded) = manager.seeded() else {
        return Err(crate::error::fail(
            "seeding a test needs `refresh_database`, so it can't write to your development database",
        ));
    };
    manager.add_seeded(run(seeder, seeded, None).await?);
    Ok(())
}

/// The registration of a [`#[seeder]`](crate::db::seeder) function, found by its type.
pub fn registered<S>(_: &S) -> Option<&'static __Seeder> {
    let path = std::any::type_name::<S>();
    inventory::iter::<__Seeder>
        .into_iter()
        .find(|seeder| (seeder.path)() == path)
}

/// The seeder that seeds each test database once, set by
/// [`ApplicationBuilder::seed_once`](crate::foundation::ApplicationBuilder::seed_once).
#[derive(Debug)]
pub struct SeedOnce(pub &'static __Seeder);
