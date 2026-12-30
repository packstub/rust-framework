#![cfg(feature = "database-sqlite")]

use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::time::Duration;

use futures_util::FutureExt;
use laravel::Application;
use laravel::config::Env;
use laravel::config::database::{ConnectionConfig, Database, Source};
use laravel::context::Context;
use laravel::db::{self, DatabaseError, DatabaseManager};

fn application() -> Application {
    Application::configure()
        .replace_env(Env::default())
        .with_config(|config, _| {
            config.database.default = "primary".into();
            for name in ["primary", "reporting"] {
                config
                    .database
                    .connections
                    .insert(name.into(), ConnectionConfig::new("sqlite::memory:"));
            }
        })
        .create()
}

#[test]
fn introspection_is_lazy_and_tracks_runtime_definitions() -> laravel::Result<()> {
    let manager = DatabaseManager::new(&Database::default(), ".");
    assert_eq!(manager.default_connection_name(), "postgres");
    assert!(manager.connection_names().is_empty());
    manager.add_connection("invalid", ConnectionConfig::new("not a URL"));
    assert_eq!(manager.connection_names(), ["invalid"]);
    let url = |config: ConnectionConfig| match config.source {
        Source::Url(url) => url,
        _ => unreachable!("only URL sources are defined"),
    };
    let mut copy = manager.configuration("invalid")?;
    copy.source = Source::Url("changed".into());
    assert_eq!(url(manager.configuration("invalid")?), "not a URL");
    manager.purge("invalid");
    assert_eq!(url(manager.configuration("invalid")?), "not a URL");
    manager.add_connection("invalid", ConnectionConfig::new("replacement"));
    assert_eq!(url(manager.configuration("invalid")?), "replacement");
    manager.remove_connection("invalid");
    assert!(manager.configuration("invalid").is_err());
    Ok(())
}

#[tokio::test]
async fn defaults_restore_and_concurrent_branches_are_isolated() -> laravel::Result<()> {
    let app = application();
    let manager = app.resolve::<DatabaseManager>().await;
    let other = DatabaseManager::new(&Database::default(), ".");
    let branch = |name: &'static str| {
        let manager = &manager;
        let other = &other;
        async move {
            manager
                .using_connection(name, async {
                    tokio::task::yield_now().await;
                    assert_eq!(manager.default_connection_name(), name);
                    assert_eq!(manager.default_connection()?.name(), name);
                    assert_eq!(other.default_connection_name(), "postgres");
                    Ok::<_, laravel::Error>(())
                })
                .await
        }
    };
    let (first, second) = tokio::join!(branch("primary"), branch("reporting"));
    first?;
    second?;
    manager
        .using_connection("reporting", async {
            manager
                .using_connection("missing", async {
                    assert!(manager.default_connection().is_err());
                })
                .await;
            assert_eq!(manager.default_connection_name(), "reporting");
            let panic = AssertUnwindSafe(manager.using_connection("panic", async { panic!("scope panic") }))
                .catch_unwind()
                .await;
            assert!(panic.is_err());
            assert_eq!(manager.default_connection_name(), "reporting");
            let timeout = tokio::time::timeout(
                Duration::from_millis(10),
                manager.using_connection("cancelled", async {
                    assert_eq!(manager.default_connection_name(), "cancelled");
                    std::future::pending::<()>().await;
                }),
            )
            .await;
            assert!(timeout.is_err());
            assert_eq!(manager.default_connection_name(), "reporting");
            manager.set_default_connection("updated");
            assert_eq!(manager.default_connection_name(), "reporting");
        })
        .await;
    assert_eq!(manager.default_connection_name(), "updated");
    Ok(())
}

#[tokio::test]
async fn shutdown_closes_all_generations_without_opening_unused_definitions() -> laravel::Result<()> {
    let app = application();
    let manager = app.resolve::<DatabaseManager>().await;
    let original = manager.default_connection()?;
    let lease = original.begin().await?;
    original.disconnect();
    assert_eq!(original.query("SELECT 1").scalar::<i64>().await?, Some(1));
    let mut transaction = manager.connection("reporting")?.begin().await?;
    let reporting = manager.connection("reporting")?;
    let mut split = ConnectionConfig::new("sqlite::memory:");
    split.read = Some(laravel::config::database::Endpoint::new("sqlite::memory:"));
    manager.add_connection("split", split);
    let split = manager.connection("split")?;
    app.scope(async || split.query("SELECT 1").select().await).await?;
    manager.add_connection("unused", ConnectionConfig::new("not a database URL"));

    let mut closing = Box::pin(manager.shutdown());
    assert!(
        closing.as_mut().now_or_never().is_none(),
        "outstanding leases delay completion"
    );
    drop(closing);
    assert!(
        app.scope(async || split.query("SELECT 1").select().await)
            .await
            .is_err()
    );
    original.disconnect();
    manager.disconnect("reporting");
    manager.add_connection("late", ConnectionConfig::new("sqlite::memory:"));
    for connection in [original, reporting, split, manager.connection("late")?] {
        let error = connection.query("SELECT 1").scalar::<i64>().await.unwrap_err();
        assert!(matches!(
            error.downcast_ref::<DatabaseError>(),
            Some(DatabaseError::PoolClosed)
        ));
    }

    assert_eq!(transaction.query("SELECT 42").scalar::<i64>().await?, Some(42));
    transaction.commit().await?;
    let mut waiting = Box::pin(manager.shutdown());
    assert!(
        waiting.as_mut().now_or_never().is_none(),
        "a disconnected generation remains tracked"
    );
    drop(lease);
    tokio::time::timeout(Duration::from_secs(5), waiting).await.unwrap();
    manager.shutdown().await;
    Ok(())
}

/// A SQLite file in WAL mode, whose `-wal` file exists only while a physical connection is open.
fn wal_database(directory: &tempfile::TempDir, name: &str) -> (ConnectionConfig, PathBuf) {
    let path = directory.path().join(format!("{name}.sqlite"));
    let url = format!("sqlite://{}?mode=rwc&journal_mode=wal", path.display());
    (ConnectionConfig::new(url), path.with_extension("sqlite-wal"))
}

async fn create_marker(connection: &db::Connection) -> laravel::Result<()> {
    connection.query("CREATE TABLE marker (id INTEGER)").statement().await?;
    Ok(())
}

async fn assert_closed(wal: &Path) {
    for _ in 0..100 {
        if !wal.exists() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("{} still has an open connection", wal.display());
}

#[tokio::test]
async fn replaced_purged_and_removed_definitions_close_their_pools_once_released() -> laravel::Result<()> {
    let directory = tempfile::tempdir()?;
    let app = application();
    let manager = app.resolve::<DatabaseManager>().await;

    let (replaced, wal) = wal_database(&directory, "replaced");
    manager.add_connection("tenant", replaced);
    create_marker(&manager.connection("tenant")?).await?;
    assert!(wal.exists());
    manager.add_connection("tenant", wal_database(&directory, "replacement").0);
    assert_closed(&wal).await;

    let (purged, wal) = wal_database(&directory, "purged");
    manager.add_connection("tenant", purged);
    let held = manager.connection("tenant")?;
    create_marker(&held).await?;
    manager.purge("tenant");
    assert_eq!(
        held.query("SELECT COUNT(*) FROM marker").scalar::<i64>().await?,
        Some(0)
    );
    assert!(wal.exists());
    drop(held);
    assert_closed(&wal).await;

    let (removed, wal) = wal_database(&directory, "removed");
    manager.add_connection("tenant", removed);
    let connection = manager.connection("tenant")?;
    create_marker(&connection).await?;
    let mut transaction = connection.begin().await?;
    drop(connection);
    manager.remove_connection("tenant");
    transaction.query("INSERT INTO marker (id) VALUES (1)").insert().await?;
    assert!(wal.exists());
    transaction.commit().await?;
    assert_closed(&wal).await;
    Ok(())
}

#[tokio::test]
async fn queries_join_a_transaction_after_its_connection_is_replaced_or_purged() -> laravel::Result<()> {
    let directory = tempfile::tempdir()?;
    let app = application();
    let manager = app.resolve::<DatabaseManager>().await;
    let (tenant, _) = wal_database(&directory, "tenant");
    manager.add_connection("tenant", tenant.clone());
    create_marker(&manager.connection("tenant")?).await?;
    let count = async || {
        db::query!(db::connection("tenant")?, "SELECT COUNT(*) FROM marker")
            .scalar::<i64>()
            .await
    };

    app.scope(async || {
        let rolled_back = db::connection("tenant")?
            .transaction(async |tx| {
                db::query!(tx, "INSERT INTO marker (id) VALUES (1)").insert().await?;
                manager.add_connection("tenant", tenant.clone());
                assert_eq!(count().await?, Some(1), "a replaced connection joins the transaction");
                manager.purge("tenant");
                assert_eq!(count().await?, Some(1), "a purged connection joins the transaction");
                db::query!(db::connection("tenant")?, "INSERT INTO marker (id) VALUES (2)")
                    .insert()
                    .await?;
                Err::<(), _>(laravel::abort_with(500, "roll back"))
            })
            .await;
        assert!(rolled_back.is_err());
        assert_eq!(count().await?, Some(0), "the joined insert rolls back too");
        Ok(())
    })
    .await
}

#[tokio::test]
async fn dropped_one_off_connections_close_their_pools_once_transactions_return() -> laravel::Result<()> {
    let directory = tempfile::tempdir()?;
    let app = application();
    let manager = app.resolve::<DatabaseManager>().await;

    let (dropped, wal) = wal_database(&directory, "dropped");
    create_marker(&manager.connect(dropped)?).await?;
    assert_closed(&wal).await;

    let (held, wal) = wal_database(&directory, "held");
    let mut tx = manager.connect(held)?.begin().await?;
    tx.query("CREATE TABLE marker (id INTEGER)").statement().await?;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(wal.exists());
    tx.query("INSERT INTO marker (id) VALUES (1)").insert().await?;
    tx.commit().await?;
    assert_closed(&wal).await;
    Ok(())
}

#[tokio::test]
async fn context_snapshots_inherit_defaults_but_fresh_scopes_and_raw_tasks_do_not() -> laravel::Result<()> {
    let app = application();
    let manager = app.resolve::<DatabaseManager>().await;
    let captured = app
        .scope(async || {
            manager
                .using_connection("reporting", async {
                    assert_eq!(db::default_connection()?.name(), "reporting");
                    assert_eq!(
                        laravel::task::spawn(async { db::manager().default_connection_name() }).await?,
                        "reporting"
                    );
                    assert_eq!(
                        laravel::task::spawn_blocking(|| db::manager().default_connection_name()).await?,
                        "reporting"
                    );
                    let raw_manager = app.resolve::<DatabaseManager>().await;
                    assert_eq!(
                        tokio::spawn(async move { raw_manager.default_connection_name() }).await?,
                        "primary"
                    );
                    app.scope(async || {
                        assert_eq!(db::manager().default_connection_name(), "primary");
                    })
                    .await;
                    assert_eq!(db::manager().default_connection_name(), "reporting");
                    Ok::<_, laravel::Error>(Context::current().unwrap())
                })
                .await
        })
        .await?;
    assert_eq!(manager.default_connection_name(), "primary");
    captured
        .scope(async {
            assert_eq!(db::manager().default_connection_name(), "reporting");
        })
        .await;
    Ok(())
}
