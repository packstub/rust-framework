use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use laravel::Application;
use laravel::config::database::{ConnectionConfig, Endpoint};
use laravel::config::{Config, Env};
use laravel::container::Inject;
use laravel::db::{self, DatabaseError, DatabaseManager};
use laravel::testing::{MakesConsoleRequests, MakesHttpRequests};

#[cfg(feature = "database-postgres")]
use super::postgres_proxy;

fn memory() -> ConnectionConfig {
    let mut config = ConnectionConfig::new("sqlite::memory:");
    config.max_connections = 1;
    config
}

fn application() -> Application {
    Application::configure()
        .replace_env(Env::default())
        .with_config(|config, _| {
            config.database.default = "primary".into();
            config.database.connections.insert("primary".into(), memory());
            config.database.connections.insert("reporting".into(), memory());
        })
        .create()
}

async fn default_connection(app: &Application) -> laravel::Result<db::Connection> {
    app.resolve::<DatabaseManager>().await.default_connection()
}

#[cfg(feature = "database-postgres")]
async fn proxied_postgres(app: &Application) -> laravel::Result<(postgres_proxy::PostgresProxy, db::Connection)> {
    let proxy = postgres_proxy::PostgresProxy::new(&std::env::var("LARAVEL_TEST_POSTGRES_URL")?).await?;
    let connection = app
        .resolve::<DatabaseManager>()
        .await
        .connect(ConnectionConfig::new(&proxy.url))?;
    Ok((proxy, connection))
}

#[tokio::test]
async fn raw_queries_bind_values_and_return_rows_counts_and_insert_ids() -> laravel::Result<()> {
    let app = application();
    let manager = app.resolve::<DatabaseManager>().await;
    let connection = manager.default_connection()?;
    connection
        .query("CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT, active BOOLEAN)")
        .statement()
        .await?;
    let name = "O'Reilly'); DROP TABLE users; --";
    let inserted = connection
        .query("INSERT INTO users (name, active) VALUES (?, ?)")
        .bind(name)
        .bind(true)
        .insert()
        .await?;
    assert_eq!(inserted.rows_affected(), 1);
    assert_eq!(inserted.last_insert_id()?, Some(1));
    connection
        .query("INSERT INTO users (name, active) VALUES (?, ?)")
        .bind("Taylor")
        .bind(false)
        .insert()
        .await?;
    let rows = connection
        .query("SELECT id, name FROM users WHERE active = ?")
        .bind(true)
        .select()
        .await?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].try_get::<String>("name")?, name);
    assert_eq!(
        connection
            .query("UPDATE users SET active = ? WHERE name = ?")
            .bind(true)
            .bind("Taylor")
            .update()
            .await?,
        1
    );
    assert_eq!(
        connection
            .query("DELETE FROM users WHERE id = ?")
            .bind(99_i64)
            .delete()
            .await?,
        0
    );
    assert_eq!(
        connection
            .query("DELETE FROM users WHERE id = ?")
            .bind(1_i64)
            .delete()
            .await?,
        1
    );
    assert!(
        connection
            .query("SELECT * FROM users WHERE id = ?")
            .bind(1_i64)
            .select_one()
            .await?
            .is_none()
    );
    let error = connection
        .query("SELECT * FROM missing_table")
        .select()
        .await
        .unwrap_err();
    assert!(error.is::<DatabaseError>());
    assert_eq!(
        error.to_string(),
        "no such table: missing_table (Connection: primary, Driver: SQLite, SQL: SELECT * FROM missing_table)"
    );
    assert_eq!(format!("{error:#}"), error.to_string());
    Ok(())
}

#[tokio::test]
async fn connection_failures_name_the_connection() -> laravel::Result<()> {
    let app = application();
    let manager = app.resolve::<DatabaseManager>().await;
    manager.add_connection(
        "archive",
        ConnectionConfig::new("sqlite://missing/dir/archive.sqlite?mode=ro"),
    );
    let connection = manager.connection("archive")?;

    let query = connection.query("SELECT 1").select().await.unwrap_err();
    let begin = connection.begin().await.err().unwrap();

    for error in [query, begin] {
        assert!(format!("{error:#}").contains("`archive`"), "{error:#}");
        assert!(error.is::<DatabaseError>());
    }
    Ok(())
}

#[tokio::test]
async fn named_connections_are_isolated_and_concurrent_lookups_share_a_pool() -> laravel::Result<()> {
    let app = application();
    let manager = app.resolve::<DatabaseManager>().await;
    let primary = manager.default_connection()?;
    let another = manager.connection("primary")?;
    // Each pool holds one in-memory database, so `another` sees the table only through the same pool...
    let (first, second) = tokio::join!(
        primary.query("SELECT 1").scalar::<i64>(),
        another.query("SELECT 1").scalar::<i64>()
    );
    assert_eq!((first?, second?), (Some(1), Some(1)));
    primary
        .query("CREATE TABLE records (value INTEGER)")
        .statement()
        .await?;
    primary.query("INSERT INTO records VALUES (17)").insert().await?;
    let reporting = manager.connection("reporting")?;
    assert!(reporting.query("SELECT * FROM records").select().await.is_err());
    let row = another.query("SELECT value FROM records").select_one().await?.unwrap();
    assert_eq!(row.try_get::<i64>("value")?, 17);
    let missing_line = line!() + 1;
    let missing = manager.connection("missing").unwrap_err();
    assert_eq!(missing.to_string(), "database connection `missing` isn't defined");
    assert_eq!(missing.location().unwrap().file(), file!());
    assert_eq!(missing.location().unwrap().line(), missing_line);
    manager.set_default_connection("missing-default");
    let default_line = line!() + 1;
    let missing = manager.default_connection().unwrap_err();
    assert_eq!(
        missing.to_string(),
        "database connection `missing-default` isn't defined"
    );
    assert_eq!(missing.location().unwrap().file(), file!());
    assert_eq!(missing.location().unwrap().line(), default_line);
    manager.set_default_connection("reporting");
    assert_eq!(manager.default_connection()?.name(), "reporting");
    Ok(())
}

#[tokio::test]
async fn transactions_commit_rollback_and_release_the_connection_on_drop() -> laravel::Result<()> {
    let app = application();
    let connection = default_connection(&app).await?;
    connection
        .query("CREATE TABLE records (value INTEGER)")
        .statement()
        .await?;
    let mut transaction = connection.begin().await?;
    transaction
        .query("INSERT INTO records VALUES (?)")
        .bind(11_i64)
        .insert()
        .await?;
    transaction.commit().await?;
    let mut transaction = connection.begin().await?;
    transaction
        .query("INSERT INTO records VALUES (?)")
        .bind(29_i64)
        .insert()
        .await?;
    transaction.rollback().await?;
    let mut transaction = connection.begin().await?;
    transaction
        .query("INSERT INTO records VALUES (?)")
        .bind(43_i64)
        .insert()
        .await?;
    drop(transaction);
    let rows = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        connection.query("SELECT value FROM records").select(),
    )
    .await??;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].try_get::<i64>("value")?, 11);
    Ok(())
}

#[tokio::test]
async fn definitions_can_be_added_at_boot_and_runtime_without_reconfiguring_the_container() -> laravel::Result<()> {
    let app = Application::configure()
        .replace_env(Env::default())
        .booted(|app| async move {
            app.resolve::<DatabaseManager>().await?.add_connection("boot", memory());
            Ok(())
        })
        .with_routing(|routing, _| {
            routing.routes(|route| {
                route.get("/database", |manager: Inject<DatabaseManager>| async move {
                    manager.add_connection("runtime", memory());
                    let connection = db::connection("runtime")?;
                    let row = connection
                        .query("SELECT ? AS value")
                        .bind(73_i64)
                        .select_one()
                        .await?
                        .unwrap();
                    Ok::<_, laravel::Error>(row.try_get::<i64>("value")?.to_string())
                });
            });
        })
        .create();
    app.get("/database").await.assert_ok().assert_see("73");
    let manager = app.resolve::<DatabaseManager>().await;
    let boot = manager.connection("boot")?;
    boot.query("CREATE TABLE records (value INTEGER)").statement().await?;
    manager.add_connection("boot", memory());
    assert!(
        manager
            .connection("boot")?
            .query("SELECT * FROM records")
            .select()
            .await
            .is_err()
    );
    assert!(boot.query("SELECT * FROM records").select().await.is_ok());
    let replacement = manager.connection("boot")?;
    replacement
        .query("CREATE TABLE replacement (value INTEGER)")
        .statement()
        .await?;
    manager.purge("boot");
    assert!(
        manager
            .connection("boot")?
            .query("SELECT * FROM replacement")
            .select()
            .await
            .is_err()
    );
    assert!(replacement.query("SELECT * FROM replacement").select().await.is_ok());
    assert!(boot.query("SELECT * FROM records").select().await.is_ok());
    boot.close().await;
    assert!(boot.query("SELECT * FROM records").select().await.is_err());
    Ok(())
}

#[tokio::test]
async fn cli_boot_and_pool_lookup_do_not_touch_the_database_and_sqlite_uses_the_base_path() -> laravel::Result<()> {
    let directory = Arc::new(tempfile::tempdir()?);
    let path = directory.path().join("lazy.sqlite");
    let base = Arc::clone(&directory);
    let app = Application::configure()
        .replace_env(Env::default())
        .with_config(move |config, _| {
            config.app.base_path = base.path().to_owned();
            config
                .database
                .connections
                .insert("sqlite".into(), ConnectionConfig::new("sqlite://lazy.sqlite?mode=rwc"));
            config.database.default = "sqlite".into();
            config
                .database
                .connections
                .insert("unused".into(), ConnectionConfig::new("sqlite://missing/never.sqlite"));
        })
        .create();
    assert!(!path.exists());
    app.command("route:list --json").await.assert_successful();
    let manager = app.resolve::<DatabaseManager>().await;
    let connection = manager.default_connection()?;
    manager.connection("unused")?.close().await;
    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    assert!(!path.exists());
    connection
        .query("CREATE TABLE records (value INTEGER)")
        .statement()
        .await?;
    assert!(path.exists());
    assert!(manager.connection("unused")?.query("SELECT 1").select().await.is_err());
    connection.close().await;
    Ok(())
}

async fn read_write_application(sticky: bool) -> laravel::Result<(Application, tempfile::TempDir)> {
    let directory = tempfile::tempdir()?;
    let base = directory.path().to_owned();
    let app = Application::configure()
        .replace_env(Env::default())
        .with_config(move |config, _| {
            config.app.base_path = base.clone();
            config.database.default = "primary".into();
            let mut database = ConnectionConfig::new("sqlite://unused/never.sqlite");
            database.write = Some(Endpoint::new("sqlite://writer.sqlite?mode=rwc"));
            database.read = Some(Endpoint::new("sqlite://reader.sqlite?mode=rwc"));
            database.sticky = sticky;
            database.max_connections = 3;
            config.database.connections.insert("primary".into(), database.clone());
            config.database.connections.insert("reporting".into(), database);
        })
        .with_routing(|routing, _| {
            routing.routes(|route| {
                route.get("/read", || async {
                    Ok::<_, laravel::Error>(value(&db::default_connection()?).await?.to_string())
                });
                route.get("/transaction", || async {
                    let connection = db::default_connection()?;
                    let id = 1_i64;
                    connection
                        .transaction_with_attempts(2, async |tx| {
                            tx.query("UPDATE records SET value = 55 WHERE id = ?")
                                .bind(id)
                                .update()
                                .await?;
                            Ok(())
                        })
                        .await?;
                    let value = connection
                        .transaction(async |tx| {
                            tx.query("SELECT value FROM records WHERE id = ?")
                                .bind(id)
                                .select_one()
                                .await?
                                .unwrap()
                                .try_get::<i64>("value")
                        })
                        .await?;
                    Ok::<_, laravel::Error>(value.to_string())
                });
            });
        })
        .create();
    let connection = default_connection(&app).await?;
    connection
        .query("CREATE TABLE records (id INTEGER PRIMARY KEY, value INTEGER); INSERT INTO records VALUES (1, 41)")
        .unprepared()
        .await?;
    let reader = app
        .resolve::<DatabaseManager>()
        .await
        .connect(ConnectionConfig::new("sqlite://reader.sqlite?mode=rwc"))?;
    reader
        .query("CREATE TABLE records (id INTEGER PRIMARY KEY, value INTEGER); INSERT INTO records VALUES (1, 7)")
        .unprepared()
        .await?;
    reader.close().await;
    Ok((app, directory))
}

async fn value(connection: &db::Connection) -> laravel::Result<i64> {
    connection
        .query("SELECT value FROM records WHERE id = 1")
        .select_one()
        .await?
        .unwrap()
        .try_get("value")
}

/// A locked row must be the writer's current row, so a locking read skips the replica.
#[tokio::test]
async fn query_builder_locking_reads_use_the_writer() -> laravel::Result<()> {
    let (app, _directory) = read_write_application(true).await?;
    app.scope(async || {
        let record = || db::table("records").filter(db::col("id").eq(1));
        assert_eq!(record().value::<i64>("value").await?, Some(7));
        assert_eq!(record().lock_for_update().value::<i64>("value").await?, Some(41));
        assert_eq!(
            record().shared_lock().skip_locked().value::<i64>("value").await?,
            Some(41)
        );
        Ok(())
    })
    .await
}

#[tokio::test]
async fn read_write_routing_sticky_and_writer_overrides_match_operation_semantics() -> laravel::Result<()> {
    let (app, _directory) = read_write_application(true).await?;
    let connection = default_connection(&app).await?;
    let prepared_before_scope = connection.query("SELECT value FROM records WHERE id = 1");
    assert_eq!(value(&connection).await?, 41);
    app.scope(async || {
        assert_eq!(
            prepared_before_scope
                .select_one()
                .await?
                .unwrap()
                .try_get::<i64>("value")?,
            7
        );
        assert_eq!(
            connection
                .query("SELECT value FROM records WHERE id = 1")
                .use_write_connection()
                .select_one()
                .await?
                .unwrap()
                .try_get::<i64>("value")?,
            41
        );
        assert!(!connection.has_modified_records());
        connection.use_write_connection_when_reading(true);
        assert_eq!(value(&db::default_connection()?).await?, 41);
        connection.use_write_connection_when_reading(false);
        assert_eq!(value(&connection).await?, 7);

        assert_eq!(
            connection
                .query("UPDATE records SET value = 60 WHERE id = 99")
                .update()
                .await?,
            0
        );
        assert!(!connection.has_modified_records());
        assert_eq!(value(&connection).await?, 7);
        assert!(
            connection
                .query("UPDATE missing SET value = 60")
                .update()
                .await
                .is_err()
        );
        assert!(!connection.has_modified_records());
        connection
            .query("UPDATE records SET value = 60 WHERE id = 1")
            .update()
            .await?;
        assert!(connection.has_modified_records());
        assert_eq!(value(&db::default_connection()?).await?, 60);
        assert_eq!(value(&db::connection("reporting")?).await?, 7);
        connection
            .query("UPDATE records SET value = 60 WHERE id = 99")
            .update()
            .await?;
        assert!(connection.has_modified_records());

        connection.set_record_modification_state(false);
        connection
            .query("UPDATE records SET value = 60 WHERE id = 99")
            .statement()
            .await?;
        assert!(connection.has_modified_records());
        connection.set_record_modification_state(false);
        assert!(
            connection
                .query("INSERT INTO records VALUES (1, 0)")
                .insert()
                .await
                .is_err()
        );
        assert!(connection.has_modified_records());
        connection.set_record_modification_state(false);
        connection
            .query("UPDATE records SET value = 60 WHERE id = 99")
            .unprepared()
            .await?;
        assert!(connection.has_modified_records());
        connection.set_record_modification_state(false);
        assert!(
            connection
                .query("UPDATE missing SET value = 60")
                .unprepared()
                .await
                .is_err()
        );
        assert!(!connection.has_modified_records());
        assert!(connection.query("SELECT ?").bind(1_i64).unprepared().await.is_err());
        assert_eq!(value(&connection).await?, 7);
        Ok::<_, laravel::Error>(())
    })
    .await?;
    app.scope(async || {
        assert!(!connection.has_modified_records());
        assert_eq!(value(&connection).await?, 7);
        Ok::<_, laravel::Error>(())
    })
    .await?;

    let (app, _directory) = read_write_application(false).await?;
    app.scope(async || {
        let connection = db::default_connection()?;
        connection
            .query("UPDATE records SET value = 80 WHERE id = 1")
            .update()
            .await?;
        assert!(connection.has_modified_records());
        assert_eq!(value(&connection).await?, 7);
        Ok::<_, laravel::Error>(())
    })
    .await?;
    Ok(())
}

#[tokio::test]
async fn transactions_pin_the_writer_and_savepoints_do_not_commit_the_outer_transaction() -> laravel::Result<()> {
    let (app, _directory) = read_write_application(true).await?;
    app.scope(async || {
        let connection = db::default_connection()?;
        let mut transaction = connection.begin().await?;
        assert_eq!(
            transaction
                .query("SELECT value FROM records WHERE id = 1")
                .select_one()
                .await?
                .unwrap()
                .try_get::<i64>("value")?,
            41
        );
        assert_eq!(value(&connection).await?, 41);
        let mut nested = transaction.begin().await?;
        nested
            .query("UPDATE records SET value = 99 WHERE id = 1")
            .update()
            .await?;
        nested.rollback().await?;
        assert_eq!(
            transaction
                .query("SELECT value FROM records WHERE id = 1")
                .select_one()
                .await?
                .unwrap()
                .try_get::<i64>("value")?,
            41
        );
        let mut nested = transaction.begin().await?;
        nested
            .query("UPDATE records SET value = 88 WHERE id = 1")
            .update()
            .await?;
        nested.commit().await?;
        transaction.rollback().await?;
        assert!(connection.has_modified_records());
        assert_eq!(value(&connection).await?, 41);
        connection.set_record_modification_state(false);
        assert_eq!(value(&connection).await?, 7);

        let result = connection
            .transaction(async |tx| {
                tx.query("UPDATE records SET value = 70 WHERE id = 1").update().await?;
                Err::<(), _>(laravel::abort_with(409, "cancel transfer"))
            })
            .await;
        assert!(result.unwrap_err().to_string().contains("cancel transfer"));
        assert_eq!(value(&connection).await?, 41);
        connection.set_record_modification_state(false);
        let (started, written) = tokio::sync::oneshot::channel();
        let mut canceled = Box::pin(connection.transaction(async |tx| {
            tx.query("UPDATE records SET value = 90 WHERE id = 1").update().await?;
            started.send(()).unwrap();
            std::future::pending::<laravel::Result<()>>().await
        }));
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            tokio::select! {
                result = &mut canceled => panic!("transaction completed before cancellation: {result:?}"),
                result = written => result.unwrap(),
            }
        })
        .await?;
        drop(canceled);
        assert_eq!(value(&connection).await?, 41);
        connection.set_record_modification_state(false);
        assert_eq!(value(&connection).await?, 7);
        Ok::<_, laravel::Error>(())
    })
    .await?;
    app.get("/transaction").await.assert_ok().assert_see("55");
    app.get("/read").await.assert_ok().assert_see("7");
    Ok(())
}

#[tokio::test]
async fn returning_inserts_use_the_writer_and_activate_sticky_reads() -> laravel::Result<()> {
    let (app, _directory) = read_write_application(true).await?;
    app.scope(async || {
        let typed = db::default_connection()?;
        assert_eq!(value(&typed).await?, 7);
        assert!(!typed.has_modified_records());
        assert_eq!(
            typed
                .query("INSERT INTO records VALUES (2, 77) RETURNING id")
                .insert_returning_id()
                .await?,
            Some(2)
        );
        assert!(typed.has_modified_records());
        assert_eq!(
            typed
                .query("SELECT value FROM records WHERE id = 2")
                .scalar::<i64>()
                .await?,
            Some(77)
        );

        typed.set_record_modification_state(false);
        let connection = db::default_connection()?;
        let row = connection
            .query("INSERT INTO records VALUES (3, 88) RETURNING id, value")
            .insert_returning()
            .await?
            .unwrap();
        assert_eq!(row.try_get::<i64>("id")?, 3);
        assert_eq!(row.try_get::<i64>("value")?, 88);
        assert!(connection.has_modified_records());
        assert_eq!(
            connection
                .query("SELECT value FROM records WHERE id = 3")
                .scalar::<i64>()
                .await?,
            Some(88)
        );

        typed.set_record_modification_state(false);
        assert_eq!(
            typed
                .query("INSERT INTO records VALUES (2, 99) ON CONFLICT DO NOTHING RETURNING id")
                .insert_returning_id()
                .await?,
            None
        );
        assert!(typed.has_modified_records());
        typed.set_record_modification_state(false);
        assert!(
            connection
                .query("INSERT INTO records VALUES (2, 99) RETURNING id, value")
                .insert_returning()
                .await
                .is_err()
        );
        assert!(connection.has_modified_records());
        #[derive(Debug, db::FromRow)]
        struct Record {
            id: i64,
            value: i64,
        }
        connection.set_record_modification_state(false);
        let updated = connection
            .query("UPDATE records SET value = 91 WHERE id = 3 RETURNING id, value")
            .update_returning_as::<Record>()
            .await?
            .unwrap();
        assert_eq!((updated.id, updated.value), (3, 91));
        assert!(connection.has_modified_records());
        connection.set_record_modification_state(false);
        assert!(
            connection
                .query("UPDATE records SET value = 99 WHERE id = 999 RETURNING id, value")
                .update_returning_all_as::<Record>()
                .await?
                .is_empty()
        );
        assert!(!connection.has_modified_records());
        assert!(
            connection
                .query("DELETE FROM records WHERE id = 999 RETURNING id, value")
                .delete_returning_as::<Record>()
                .await?
                .is_none()
        );
        assert!(!connection.has_modified_records());
        assert!(
            connection
                .query("UPDATE records SET value = 92 WHERE id = 3")
                .update_returning_all()
                .await?
                .is_empty()
        );
        assert!(
            connection.has_modified_records(),
            "native affected rows count even without returned rows"
        );
        connection.set_record_modification_state(false);
        assert!(
            connection
                .query("UPDATE records SET value = 93 WHERE id = 3 RETURNING id")
                .update_returning_as::<Record>()
                .await
                .is_err()
        );
        assert!(
            connection.has_modified_records(),
            "decoding failure must not undo write bookkeeping"
        );
        assert_eq!(
            connection
                .query("SELECT value FROM records WHERE id = 3")
                .scalar::<i64>()
                .await?,
            Some(93)
        );
        connection.set_record_modification_state(false);
        let removed = connection
            .query("DELETE FROM records WHERE id = 3 RETURNING id, value")
            .delete_returning_as::<Record>()
            .await?
            .unwrap();
        assert_eq!((removed.id, removed.value), (3, 93));
        assert!(connection.has_modified_records());
        Ok::<_, laravel::Error>(())
    })
    .await
}

#[tokio::test]
async fn routing_is_isolated_between_concurrent_scopes_and_shared_with_inherited_tasks() -> laravel::Result<()> {
    let (app, _directory) = read_write_application(true).await?;
    let barrier = tokio::sync::Barrier::new(2);
    let (writer, reader) = tokio::join!(
        app.scope(async || {
            let connection = db::default_connection()?;
            connection.use_write_connection_when_reading(true);
            barrier.wait().await;
            assert_eq!(value(&connection).await?, 41);
            let inherited = laravel::task::spawn(async { value(&db::default_connection()?).await });
            assert_eq!(inherited.await??, 41);
            Ok::<_, laravel::Error>(())
        }),
        app.scope(async || {
            barrier.wait().await;
            assert_eq!(value(&db::default_connection()?).await?, 7);
            Ok::<_, laravel::Error>(())
        }),
    );
    writer?;
    reader?;
    Ok(())
}

#[tokio::test]
async fn disconnect_refreshes_both_pools_without_invalidating_active_transactions_or_losing_routing_state()
-> laravel::Result<()> {
    let (app, _directory) = read_write_application(true).await?;
    app.scope(async || {
        let manager = db::manager();
        let connection = db::default_connection()?;
        let mut transaction = connection.begin().await?;
        manager.disconnect("primary");
        transaction
            .query("UPDATE records SET value = 61 WHERE id = 1")
            .update()
            .await?;
        transaction.commit().await?;
        assert_eq!(value(&connection).await?, 61);
        manager.disconnect("primary");
        assert!(connection.has_modified_records());
        assert_eq!(value(&connection).await?, 61);
        connection.use_write_connection_when_reading(true);
        manager.purge("primary");
        let fresh = db::default_connection()?;
        assert!(fresh.has_modified_records());
        assert_eq!(value(&fresh).await?, 61);
        assert_eq!(value(&connection).await?, 61);
        manager.remove_connection("primary");
        assert!(db::default_connection().is_err());
        assert_eq!(value(&fresh).await?, 61);
        let on_demand = manager.connect(memory())?;
        assert_eq!(
            on_demand
                .query("SELECT 73 AS value")
                .select_one()
                .await?
                .unwrap()
                .try_get::<i64>("value")?,
            73
        );
        connection.close().await;
        assert!(value(&connection).await.is_err());
        connection.disconnect();
        assert_eq!(value(&connection).await?, 61);
        Ok::<_, laravel::Error>(())
    })
    .await?;
    Ok(())
}

#[tokio::test]
async fn configured_reader_failures_do_not_fall_back_to_the_writer_and_unused_sides_remain_lazy() -> laravel::Result<()>
{
    let app = Application::configure()
        .replace_env(Env::default())
        .with_config(|config, _| {
            let mut database = memory();
            database.read = Some(Endpoint::new("sqlite://missing/reader.sqlite"));
            config.database.connections.insert("sqlite".into(), database);
            config.database.default = "sqlite".into();
        })
        .create();
    app.command("route:list --json").await.assert_successful();
    app.scope(async || {
        let connection = db::default_connection()?;
        assert!(connection.query("SELECT 1").select().await.is_err());
        assert_eq!(
            connection
                .query("SELECT 23 AS value")
                .use_write_connection()
                .select_one()
                .await?
                .unwrap()
                .try_get::<i64>("value")?,
            23
        );
        let mut config = memory();
        config.read = Some(Endpoint::new("postgres://unused:secret@localhost/app"));
        db::manager().add_connection("wrong-reader", config);
        let wrong_reader = db::connection("wrong-reader")?;
        assert!(wrong_reader.query("SELECT 1").select().await.is_err());
        assert!(
            wrong_reader
                .query("SELECT 1")
                .use_write_connection()
                .select()
                .await
                .is_ok()
        );
        Ok::<_, laravel::Error>(())
    })
    .await?;
    Ok(())
}

#[test]
fn environment_defines_only_the_named_default_and_debug_redacts_credentials() {
    let mut config = Config::from_env(&Env::from_iter([
        ("DB_CONNECTION", "primary"),
        ("DATABASE_URL", "postgres://user:database-password-marker@localhost/app"),
    ]));
    assert_eq!(config.database.default, "primary");
    assert_eq!(config.database.connections.len(), 1);
    let primary = config.database.connections.get_mut("primary").unwrap();
    primary.read = Some(Endpoint::new("postgres://reader:reader-secret@localhost/app"));
    primary.write = Some(Endpoint::new("postgres://writer:writer-secret@localhost/app"));
    let debug = format!("{config:?}");
    for credential in ["database-password-marker", "reader-secret", "writer-secret"] {
        assert!(!debug.contains(credential));
    }
    assert!(Config::default().database.connections.is_empty());
}

/// An after-commit callback that appends `value` to `records`.
fn push(
    records: &Arc<Mutex<Vec<i64>>>,
    value: i64,
) -> impl FnOnce() -> std::future::Ready<laravel::Result<()>> + Send + 'static {
    let records = Arc::clone(records);
    move || {
        records.lock().unwrap().push(value);
        std::future::ready(Ok(()))
    }
}

async fn record_after_commit(records: Arc<Mutex<Vec<i64>>>, value: i64) -> laravel::Result<()> {
    db::after_commit(push(&records, value)).await
}

#[tokio::test]
async fn after_commit_preserves_nested_order_and_discards_rolled_back_descendants() -> laravel::Result<()> {
    let app = application();
    let connection = default_connection(&app).await?;
    let records = Arc::new(Mutex::new(Vec::new()));
    connection
        .transaction({
            let records = Arc::clone(&records);
            async move |tx| {
                record_after_commit(Arc::clone(&records), 10).await?;
                let mut child = tx.begin().await?;
                child
                    .scope({
                        let records = Arc::clone(&records);
                        async move |_| {
                            record_after_commit(Arc::clone(&records), 20).await?;
                            record_after_commit(records, 21).await
                        }
                    })
                    .await?;
                child.commit().await?;

                let mut failed = tx.begin().await?;
                failed.after_commit(push(&records, 30)).await?;
                let grandchild = failed.begin().await?;
                grandchild.after_commit(push(&records, 40)).await?;
                grandchild.commit().await?;
                record_after_commit(Arc::clone(&records), 31).await?;
                failed.rollback().await?;

                let sibling = tx.begin().await?;
                sibling.after_commit(push(&records, 50)).await?;
                record_after_commit(Arc::clone(&records), 51).await?;
                sibling.commit().await?;
                record_after_commit(Arc::clone(&records), 11).await?;
                assert!(records.lock().unwrap().is_empty());
                Ok(())
            }
        })
        .await?;
    assert_eq!(*records.lock().unwrap(), [20, 21, 50, 51, 10, 11]);

    let result: laravel::Result<()> = connection
        .transaction({
            let records = Arc::clone(&records);
            async move |tx| {
                let child = tx.begin().await?;
                child.after_commit(push(&records, 60)).await?;
                child.commit().await?;
                Err(laravel::abort_with(400, "Rollback outer transaction"))
            }
        })
        .await;
    assert!(result.is_err());
    assert_eq!(*records.lock().unwrap(), [20, 21, 50, 51, 10, 11]);
    record_after_commit(Arc::clone(&records), 99).await?;
    assert_eq!(*records.lock().unwrap(), [20, 21, 50, 51, 10, 11, 99]);
    Ok(())
}

#[tokio::test]
async fn observers_follow_released_savepoints_but_keep_rolled_back_outcomes() -> laravel::Result<()> {
    use db::TransactionOutcome::{Committed, RolledBack};

    let app = application();
    let connection = default_connection(&app).await?;
    assert!(db::observe_transaction().is_none());
    let mut tx = connection.begin().await?;
    let root = tx.observe();
    let mut child = tx.begin().await?;
    let parent = child.observe();
    let nested = child
        .scope(async |child| {
            let savepoint = child.begin().await?;
            let observer = db::observe_transaction().unwrap();
            savepoint.rollback().await?;
            Ok(observer)
        })
        .await?;
    assert_eq!(nested.outcome(), Some(RolledBack));
    assert_eq!(parent.outcome(), None);
    child.commit().await?;
    assert_eq!(root.outcome(), None);

    let mut sibling = tx.begin().await?;
    let savepoint = sibling.begin().await?;
    let released = savepoint.observe();
    savepoint.commit().await?;
    assert_eq!(released.outcome(), None);
    sibling.rollback().await?;
    assert_eq!(released.outcome(), Some(RolledBack));

    assert_eq!(parent.outcome(), None);
    let copy = parent.clone();
    let (outcome, result) =
        tokio::join!(biased; tokio::time::timeout(Duration::from_secs(5), copy.wait()), tx.commit());
    result?;
    assert_eq!(outcome?, Committed);
    assert_eq!(parent.outcome(), Some(Committed));
    assert_eq!(root.wait().await, Committed);
    assert_eq!(nested.wait().await, RolledBack);
    Ok(())
}

#[tokio::test]
async fn observers_in_a_restored_context_follow_the_transaction_its_queries_join() -> laravel::Result<()> {
    use db::TransactionOutcome::{Committed, RolledBack};

    let app = application();
    app.scope(async || {
        let connection = db::default_connection()?;
        connection
            .query("CREATE TABLE orders (id INTEGER PRIMARY KEY)")
            .statement()
            .await?;
        let mut tx = connection.begin().await?;
        let mut child = tx.begin().await?;
        let (context, original) = child
            .scope(async |_| {
                Ok((
                    laravel::context::Context::current().unwrap(),
                    db::observe_transaction().unwrap(),
                ))
            })
            .await?;
        child.rollback().await?;

        let restored = context
            .scope(async {
                connection.query("INSERT INTO orders VALUES (1)").insert().await?;
                Ok::<_, laravel::Error>(db::observe_transaction().unwrap())
            })
            .await?;
        assert_eq!(restored.outcome(), None);
        tx.commit().await?;
        assert_eq!(
            connection.query("SELECT id FROM orders").scalar::<i64>().await?,
            Some(1)
        );
        assert_eq!(restored.outcome(), Some(Committed));
        assert_eq!(original.outcome(), Some(RolledBack));
        Ok(())
    })
    .await
}

#[tokio::test]
async fn restored_contexts_register_work_on_the_savepoint_that_receives_the_write() -> laravel::Result<()> {
    use db::TransactionOutcome::RolledBack;

    let app = application();
    app.scope(async || {
        let connection = db::default_connection()?;
        connection
            .query("CREATE TABLE orders (id INTEGER PRIMARY KEY)")
            .statement()
            .await?;
        let records = Arc::new(Mutex::new(Vec::new()));
        let mut tx = connection.begin().await?;
        let mut first = tx.begin().await?;
        let context = first
            .scope(async |_| Ok(laravel::context::Context::current().unwrap()))
            .await?;
        first.commit().await?;

        let second = tx.begin().await?;
        let (direct, inherited) = context
            .scope(async {
                connection.query("INSERT INTO orders VALUES (1)").insert().await?;
                record_after_commit(Arc::clone(&records), 1).await?;
                let direct = db::observe_transaction().unwrap();
                let inherited = laravel::task::spawn(async { db::observe_transaction().unwrap() }).await?;
                Ok::<_, laravel::Error>((direct, inherited))
            })
            .await?;
        second.rollback().await?;
        tx.commit().await?;
        assert!(connection.query("SELECT id FROM orders").select().await?.is_empty());
        assert_eq!(direct.outcome(), Some(RolledBack));
        assert_eq!(inherited.outcome(), Some(RolledBack));
        assert!(records.lock().unwrap().is_empty());
        Ok(())
    })
    .await
}

#[tokio::test]
async fn spawned_tasks_keep_the_transaction_they_inherited_when_a_savepoint_opens() -> laravel::Result<()> {
    use db::TransactionOutcome::{Committed, RolledBack};
    use laravel::task;

    async fn observe(records: Arc<Mutex<Vec<i64>>>, id: i64) -> laravel::Result<db::TransactionObserver> {
        record_after_commit(records, id).await?;
        Ok(db::observe_transaction().unwrap())
    }

    let app = application();
    app.scope(async || {
        let records = Arc::new(Mutex::new(Vec::new()));
        let mut tx = db::begin().await?;
        let (first, nested) = tx
            .scope(async |tx| {
                let (opened, ready) = tokio::sync::oneshot::channel();
                let inherited = Arc::clone(&records);
                let task = task::spawn(async move {
                    ready.await?;
                    let first = observe(Arc::clone(&inherited), 1).await?;
                    let nested = task::spawn(observe(inherited, 2)).await??;
                    Ok::<_, laravel::Error>((first, nested))
                });

                let savepoint = tx.begin().await?;
                opened.send(()).unwrap();
                let observers = task.await??;
                let inside = task::spawn(observe(Arc::clone(&records), 3)).await??;
                savepoint.rollback().await?;
                assert_eq!(inside.outcome(), Some(RolledBack));
                Ok(observers)
            })
            .await?;
        assert_eq!(first.outcome(), None);
        assert_eq!(nested.outcome(), None);
        assert!(records.lock().unwrap().is_empty());
        tx.commit().await?;
        assert_eq!(first.outcome(), Some(Committed));
        assert_eq!(nested.outcome(), Some(Committed));
        assert_eq!(*records.lock().unwrap(), [1, 2]);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn dropping_a_transaction_resolves_observers_without_holding_the_connection() -> laravel::Result<()> {
    let app = application();
    let connection = default_connection(&app).await?;
    let tx = connection.begin().await?;
    let observer = tx.observe();
    assert_eq!(format!("{observer:?}"), "TransactionObserver { outcome: None }");
    drop(tx);
    assert_eq!(observer.outcome(), Some(db::TransactionOutcome::RolledBack));
    assert_eq!(
        format!("{observer:?}"),
        "TransactionObserver { outcome: Some(RolledBack) }"
    );
    tokio::time::timeout(Duration::from_secs(2), connection.begin())
        .await??
        .rollback()
        .await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn observers_wake_only_after_the_connection_returns_to_the_pool() -> laravel::Result<()> {
    use db::TransactionOutcome::{Committed, RolledBack};

    let directory = tempfile::tempdir()?;
    let path = directory.path().join("single.sqlite");
    let manager = application().resolve::<DatabaseManager>().await;
    let mut config = ConnectionConfig::new(format!("sqlite://{}?mode=rwc", path.display()));
    config.max_connections = 1;
    config.acquire_timeout = Duration::from_secs(2).into();
    let connection = manager.connect(config)?;
    connection
        .query("CREATE TABLE orders (id INTEGER PRIMARY KEY)")
        .statement()
        .await?;

    let gate: Arc<Mutex<Option<std::sync::mpsc::Receiver<()>>>> = Arc::new(Mutex::new(None));
    connection.listen({
        let gate = Arc::clone(&gate);
        move |query| {
            if matches!(query.sql.as_str(), "COMMIT" | "ROLLBACK")
                && let Some(rx) = gate.lock().unwrap().take()
            {
                rx.recv_timeout(Duration::from_secs(2))
                    .expect("observer query should acquire the returned connection while the listener runs");
            }
        }
    });

    for (commit, expected, expected_count) in [(true, Committed, 1), (false, RolledBack, 1)] {
        let mut tx = connection.begin().await?;
        let observer = tx.observe();
        tx.query("INSERT INTO orders VALUES (?)")
            .bind(if commit { 1_i64 } else { 2_i64 })
            .insert()
            .await?;

        let (done_tx, done_rx) = std::sync::mpsc::channel();
        *gate.lock().unwrap() = Some(done_rx);

        let reader = connection.clone();
        // Run the waiter on its own thread so blocking inside `listen` can't trap it in a Tokio LIFO slot.
        let waiter = std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async move {
                    let outcome = observer.wait().await;
                    let count = reader
                        .query("SELECT COUNT(*) FROM orders")
                        .scalar::<i64>()
                        .await?
                        .unwrap_or(0);
                    let _ = done_tx.send(());
                    Ok::<_, laravel::Error>((outcome, count))
                })
        });

        if commit {
            tx.commit().await?;
        } else {
            tx.rollback().await?;
        }

        let (outcome, count) = waiter.join().expect("waiter thread panicked")?;
        assert_eq!(outcome, expected);
        assert_eq!(count, expected_count);
    }

    Ok(())
}

#[tokio::test]
async fn ambient_callbacks_are_isolated_between_joined_transactions_and_inherited_by_tasks() -> laravel::Result<()> {
    let app = application();
    app.scope(async || {
        let primary = db::default_connection()?;
        let reporting = db::connection("reporting")?;
        let mut first = primary.begin().await?;
        let mut second = reporting.begin().await?;
        let records = Arc::new(Mutex::new(Vec::new()));
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let (first_result, second_result) = tokio::join!(
            first.scope({
                let records = Arc::clone(&records);
                let barrier = Arc::clone(&barrier);
                async move |_| {
                    let inherited = laravel::task::spawn(record_after_commit(Arc::clone(&records), 0));
                    inherited.await??;
                    record_after_commit(Arc::clone(&records), 1).await?;
                    barrier.wait().await;
                    laravel::task::spawn(record_after_commit(Arc::clone(&records), 2)).await??;
                    let context =
                        laravel::task::spawn_blocking(|| laravel::context::Context::current().unwrap()).await?;
                    context.scope(record_after_commit(records, 3)).await?;
                    Ok(laravel::context::Context::current().unwrap())
                }
            }),
            second.scope({
                let records = Arc::clone(&records);
                async move |_| {
                    barrier.wait().await;
                    record_after_commit(records, 4).await?;
                    Ok(laravel::context::Context::current().unwrap())
                }
            })
        );
        let committed_context = first_result?;
        let aborted_context = second_result?;
        second.rollback().await?;
        assert!(records.lock().unwrap().is_empty());
        first.commit().await?;
        assert_eq!(*records.lock().unwrap(), [0, 1, 2, 3]);
        assert!(
            aborted_context
                .scope(record_after_commit(Arc::clone(&records), 5))
                .await
                .is_err()
        );
        committed_context
            .scope(record_after_commit(Arc::clone(&records), 6))
            .await?;
        assert_eq!(*records.lock().unwrap(), [0, 1, 2, 3, 6]);
        Ok::<_, laravel::Error>(())
    })
    .await
}

#[tokio::test]
async fn connections_report_whether_their_queries_join_a_transaction() -> laravel::Result<()> {
    let app = application();
    app.scope(async || {
        let primary = db::default_connection()?;
        assert!(!db::in_transaction()?);
        assert!(!primary.in_transaction());

        primary
            .transaction(async |_| {
                assert!(db::in_transaction()?);
                assert!(db::default_connection()?.in_transaction());
                assert!(!db::default_connection()?.outside_transaction().in_transaction());
                assert!(!db::connection("reporting")?.in_transaction());

                db::default_connection()?
                    .transaction(async |_| {
                        assert!(db::default_connection()?.in_transaction());
                        Ok(())
                    })
                    .await?;
                db::connection("reporting")?
                    .transaction(async |_| {
                        assert!(db::in_transaction()?);
                        assert!(db::connection("reporting")?.in_transaction());
                        Ok(())
                    })
                    .await?;
                assert!(!db::connection("reporting")?.in_transaction());

                let spawned = db::default_connection()?;
                assert!(!laravel::task::spawn(async move { spawned.in_transaction() }).await?);
                Ok(())
            })
            .await?;

        let rolled_back: laravel::Result<()> = primary
            .transaction(async |_| Err(laravel::abort_with(400, "Rollback the transaction")))
            .await;
        assert!(rolled_back.is_err());
        assert!(!db::in_transaction()?);
        Ok::<_, laravel::Error>(())
    })
    .await
}

#[tokio::test]
async fn dropping_a_sqlite_write_cursor_cannot_leave_later_writes_outside_the_transaction() -> laravel::Result<()> {
    use futures_util::TryStreamExt;

    let app = application();
    let connection = default_connection(&app).await?;
    connection
        .query("CREATE TABLE orders (id INTEGER PRIMARY KEY)")
        .statement()
        .await?;
    let mut tx = connection.begin().await?;
    let observer = tx.observe();
    let mut cursor = tx
        .query(
            "WITH RECURSIVE ids(id) AS (SELECT 1 UNION ALL SELECT id + 1 FROM ids WHERE id < 2000)
             INSERT INTO orders SELECT id FROM ids RETURNING id, zeroblob(4096)",
        )
        .cursor();
    assert!(cursor.try_next().await?.is_some());
    drop(cursor);

    // The worker may finish or SQLite may interrupt it and roll back the transaction.
    // In either case, dropping the transaction must leave no writes behind.
    let _ = tx.query("INSERT INTO orders VALUES (2001)").insert().await;
    drop(tx);
    assert_eq!(observer.outcome(), Some(db::TransactionOutcome::RolledBack));
    assert!(connection.query("SELECT * FROM orders").select().await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn sqlite_automatic_rollback_prevents_further_writes_in_the_transaction() -> laravel::Result<()> {
    let app = application();
    let connection = default_connection(&app).await?;
    connection
        .query("CREATE TABLE orders (id INTEGER PRIMARY KEY)")
        .statement()
        .await?;
    let mut tx = connection.begin().await?;
    let root = tx.observe();
    tx.query("INSERT INTO orders VALUES (1)").insert().await?;
    let error = tx.query("INSERT INTO orders VALUES (1)").insert().await.unwrap_err();
    assert!(db::is_unique_violation(&error));

    let mut child = tx.begin().await?;
    let nested = child.observe();
    let error = child
        .query("INSERT OR ROLLBACK INTO orders VALUES (1)")
        .insert()
        .await
        .unwrap_err();
    assert!(db::is_unique_violation(&error));
    let child_write = child.query("INSERT INTO orders VALUES (2)").insert().await;
    drop(child);
    let parent_write = tx.query("INSERT INTO orders VALUES (3)").insert().await;
    assert!(tx.commit().await.is_err());
    assert!(connection.query("SELECT * FROM orders").select().await?.is_empty());
    assert!(child_write.is_err());
    assert!(parent_write.is_err());
    assert_eq!(nested.outcome(), Some(db::TransactionOutcome::RolledBack));
    assert_eq!(root.outcome(), Some(db::TransactionOutcome::RolledBack));
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn sqlite_commit_io_error_can_leave_the_write_committed() -> laravel::Result<()> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("orders.sqlite");
    let manager = application().resolve::<DatabaseManager>().await;
    let connection = manager.connect(ConnectionConfig::new(format!(
        "sqlite://{}?mode=rwc&journal_mode=delete",
        path.display()
    )))?;
    connection.query("CREATE TABLE orders (id INTEGER)").statement().await?;
    let mut tx = connection.begin().await?;
    let observer = tx.observe();
    tx.query("INSERT INTO orders VALUES (1)").insert().await?;

    // SQLite writes the data before it tries to delete the journal at commit.
    std::fs::remove_file(directory.path().join("orders.sqlite-journal"))?;
    assert!(tx.commit().await.unwrap_err().is::<DatabaseError>());
    assert_eq!(connection.query("SELECT * FROM orders").select().await?.len(), 1);
    assert_eq!(observer.outcome(), Some(db::TransactionOutcome::Unknown));
    Ok(())
}

#[cfg(feature = "database-postgres")]
#[tokio::test]
#[ignore = "requires LARAVEL_TEST_POSTGRES_URL pointing to a disposable database"]
async fn postgres_dropped_returning_cursor_only_aborts_the_scope_that_failed() -> laravel::Result<()> {
    use futures_util::TryStreamExt;

    // PostgreSQL buffers RETURNING rows, but converts them to the client encoding as it
    // sends them. The last row contains a character that Latin-1 can't represent.
    async fn drop_before_error(tx: &mut db::Transaction<'_>) -> laravel::Result<()> {
        tx.query("SET LOCAL client_encoding = 'LATIN1'").statement().await?;
        let mut cursor = tx
            .query(
                "INSERT INTO orders SELECT generate_series(1, 10000)
                    RETURNING id, CASE WHEN id = 10000 THEN chr(8364) ELSE 'ok' END",
            )
            .cursor();
        assert_eq!(cursor.try_next().await?.unwrap().try_get::<i32>(0)?, 1);
        Ok(())
    }

    let manager = application().resolve::<DatabaseManager>().await;
    let mut config = ConnectionConfig::new(std::env::var("LARAVEL_TEST_POSTGRES_URL")?);
    config.max_connections = 1;
    let connection = manager.connect(config)?;
    connection
        .query("CREATE TEMP TABLE orders (id INTEGER PRIMARY KEY)")
        .statement()
        .await?;
    let mut tx = connection.begin().await?;
    let observer = tx.observe();
    let records = Arc::new(Mutex::new(Vec::new()));
    tx.after_commit(push(&records, 1)).await?;
    // A cursor opened in a released savepoint can be the first to see the parent's error.
    let mut child = tx.begin().await?;
    let retained = child
        .scope(async |_| {
            let mut cursor = connection.query("SELECT generate_series(1, 2500)").cursor();
            assert!(cursor.try_next().await?.is_some());
            Ok(cursor)
        })
        .await?;
    child.commit().await?;
    drop_before_error(&mut tx).await?;
    let error = retained.try_collect::<Vec<_>>().await.unwrap_err();
    assert!(error.to_string().contains("rejects further statements"), "{error}");
    let result = tx.commit().await;
    assert!(connection.query("SELECT * FROM orders").select().await?.is_empty());
    assert_eq!(observer.outcome(), Some(db::TransactionOutcome::RolledBack));
    assert!(result.is_err());
    assert!(records.lock().unwrap().is_empty());

    let mut tx = connection.begin().await?;
    let mut child = tx.begin().await?;
    drop_before_error(&mut child).await?;
    assert!(child.commit().await.is_err());
    let mut child = tx.begin().await?;
    drop_before_error(&mut child).await?;
    drop(child);

    let mut cursor = tx.query("INSERT INTO orders VALUES (1), (2) RETURNING id").cursor();
    assert!(cursor.try_next().await?.is_some());
    drop(cursor);
    tx.commit().await?;
    assert_eq!(connection.query("SELECT * FROM orders").select().await?.len(), 2);
    Ok(())
}

#[cfg(feature = "database-postgres")]
#[tokio::test]
#[ignore = "requires LARAVEL_TEST_POSTGRES_URL pointing to a disposable database"]
async fn postgres_statement_completion_unknown_at_commit_leaves_observers_uncertain() -> laravel::Result<()> {
    let manager = application().resolve::<DatabaseManager>().await;
    let mut config = ConnectionConfig::new(std::env::var("LARAVEL_TEST_POSTGRES_URL")?);
    config.max_connections = 1;
    let connection = manager.connect(config)?;
    let mut tx = connection.begin().await?;
    let backend = tx.query("SELECT pg_backend_pid()").scalar::<i32>().await?;
    let observer = tx.observe();
    tx.query(
        "CREATE TEMP TABLE orders (id INTEGER);
        CREATE FUNCTION pg_temp.fail_commit() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN RAISE EXCEPTION USING ERRCODE = '40003', MESSAGE = 'statement completion unknown'; END $$;
        CREATE CONSTRAINT TRIGGER fail_commit AFTER INSERT ON orders
        DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION pg_temp.fail_commit();
        INSERT INTO orders VALUES (1)",
    )
    .unprepared()
    .await?;
    let error = tx.commit().await.unwrap_err();
    let code = error
        .downcast_ref::<DatabaseError>()
        .and_then(DatabaseError::as_server_error)
        .and_then(|server| server.code.as_deref());
    assert_eq!(code, Some("40003"));
    assert_eq!(observer.outcome(), Some(db::TransactionOutcome::Unknown));
    assert_ne!(
        connection.query("SELECT pg_backend_pid()").scalar::<i32>().await?,
        backend
    );
    Ok(())
}

#[cfg(feature = "database-postgres")]
#[tokio::test]
#[ignore = "requires LARAVEL_TEST_POSTGRES_URL pointing to a disposable database"]
async fn postgres_canceling_the_commit_caller_leaves_the_observer_waiting_for_the_reply() -> laravel::Result<()> {
    let (proxy, connection) = proxied_postgres(&application()).await?;
    let tx = connection.begin().await?;
    let observer = tx.observe();
    proxy.pause_next.store(true, Ordering::Release);
    tokio::select! {
        result = tx.commit() => panic!("Commit completed before cancellation: {result:?}"),
        paused = tokio::time::timeout(Duration::from_secs(5), proxy.started.notified()) => paused?,
    }
    assert_eq!(observer.outcome(), None);
    proxy.release.notify_one();
    let outcome = tokio::time::timeout(Duration::from_secs(5), observer.wait()).await?;
    assert_eq!(outcome, db::TransactionOutcome::Committed);
    Ok(())
}

#[cfg(feature = "database-postgres")]
#[tokio::test]
#[ignore = "requires LARAVEL_TEST_POSTGRES_URL pointing to a disposable database"]
async fn postgres_work_registered_while_a_savepoint_ends_belongs_to_the_parent() -> laravel::Result<()> {
    use db::TransactionOutcome::{Committed, RolledBack};

    enum Finish {
        ClosureError,
        Rollback,
        Release,
    }

    let (proxy, connection) = proxied_postgres(&application()).await?;
    for finish in [Finish::ClosureError, Finish::Rollback, Finish::Release] {
        let records = Arc::new(Mutex::new(Vec::new()));
        let (sibling, child) = connection
            .transaction(async |_| {
                db::after_commit(push(&records, 1)).await?;
                let (send, receive) = tokio::sync::oneshot::channel();
                let nested = async {
                    if matches!(finish, Finish::ClosureError) {
                        let result = connection
                            .transaction(async |tx| {
                                send.send(tx.observe()).unwrap();
                                proxy.pause_next.store(true, Ordering::Release);
                                Err::<(), _>(laravel::abort_with(409, "Discard the savepoint"))
                            })
                            .await;
                        assert_eq!(result.unwrap_err().status().as_u16(), 409);
                        Ok(())
                    } else {
                        let tx = connection.begin().await?;
                        send.send(tx.observe()).unwrap();
                        proxy.pause_next.store(true, Ordering::Release);
                        if matches!(finish, Finish::Release) {
                            tx.commit().await
                        } else {
                            tx.rollback().await
                        }
                    }
                };
                tokio::pin!(nested);
                tokio::select! {
                    result = &mut nested => panic!("Savepoint finished before the reply: {result:?}"),
                    paused = tokio::time::timeout(Duration::from_secs(5), proxy.started.notified()) => paused?,
                }
                let child = receive.await?;
                assert_eq!(child.outcome(), None);
                let sibling = db::observe_transaction().unwrap();
                db::after_commit(push(&records, 2)).await?;
                proxy.release.notify_one();
                nested.await?;
                Ok((sibling, child))
            })
            .await?;
        assert_eq!(sibling.outcome(), Some(Committed));
        let expected = if matches!(finish, Finish::Release) {
            Committed
        } else {
            RolledBack
        };
        assert_eq!(child.outcome(), Some(expected));
        assert_eq!(*records.lock().unwrap(), [1, 2]);
    }
    Ok(())
}

#[cfg(feature = "database-postgres")]
#[tokio::test]
#[ignore = "requires LARAVEL_TEST_POSTGRES_URL pointing to a disposable database"]
async fn postgres_canceled_savepoint_release_rolls_back_both_levels() -> laravel::Result<()> {
    let (proxy, connection) = proxied_postgres(&application()).await?;
    let mut tx = connection.begin().await?;
    let root = tx.observe();
    let savepoint = tx.begin().await?;
    let child = savepoint.observe();
    proxy.pause_next.store(true, Ordering::Release);
    tokio::select! {
        result = savepoint.commit() => panic!("Release completed before cancellation: {result:?}"),
        paused = tokio::time::timeout(Duration::from_secs(5), proxy.started.notified()) => paused?,
    }
    proxy.release.notify_one();
    assert_eq!(child.outcome(), Some(db::TransactionOutcome::RolledBack));
    assert!(tx.commit().await.is_err());
    assert_eq!(root.outcome(), Some(db::TransactionOutcome::RolledBack));
    Ok(())
}

#[cfg(feature = "database-postgres")]
#[tokio::test]
#[ignore = "requires LARAVEL_TEST_POSTGRES_URL pointing to a disposable database"]
async fn postgres_lost_commit_reply_leaves_transaction_and_savepoint_outcomes_unknown() -> laravel::Result<()> {
    use db::TransactionOutcome::Unknown;

    let app = application();
    let (proxy, connection) = proxied_postgres(&app).await?;
    let records = Arc::new(Mutex::new(Vec::new()));
    let mut tx = connection.begin().await?;
    let root = tx.observe();
    let mut child = tx.begin().await?;
    child.after_commit(push(&records, 1)).await?;
    let captured = app
        .scope(async || {
            child
                .scope(async |_| Ok(laravel::context::Context::current().unwrap()))
                .await
        })
        .await?;
    child.commit().await?;
    proxy.pause_next.store(true, Ordering::Release);
    tokio::time::timeout(Duration::from_secs(5), async move {
        let (result, ()) = tokio::join!(tx.commit(), async move {
            proxy.started.notified().await;
            drop(proxy);
        });
        assert!(db::is_lost_connection(&result.unwrap_err()));
        assert_eq!(root.wait().await, Unknown);
    })
    .await?;
    assert!(records.lock().unwrap().is_empty());
    captured
        .scope(async {
            assert_eq!(db::observe_transaction().unwrap().outcome(), Some(Unknown));
            let error = db::after_commit(async || Ok(())).await.unwrap_err();
            assert!(error.to_string().contains("unknown"), "{error}");
        })
        .await;
    Ok(())
}

#[cfg(feature = "database-postgres")]
#[tokio::test]
#[ignore = "requires LARAVEL_TEST_POSTGRES_URL pointing to a disposable database"]
async fn postgres_canceled_begin_discards_the_lease_and_canceled_savepoint_invalidates_its_parent()
-> laravel::Result<()> {
    let url = std::env::var("LARAVEL_TEST_POSTGRES_URL")?;
    let proxy = postgres_proxy::PostgresProxy::new(&url).await?;
    let manager = application().resolve::<DatabaseManager>().await;
    let observer = manager.connect(ConnectionConfig::new(url))?;
    observer
        .query("CREATE TABLE laravel_canceled_records (value INTEGER)")
        .statement()
        .await?;
    let mut config = ConnectionConfig::new(&proxy.url);
    config.max_connections = 1;
    let connection = manager.connect(config)?;
    connection.query("SELECT 1").select().await?;
    proxy.pause_next.store(true, Ordering::Release);
    let mut begin = Box::pin(connection.begin());
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::select! {
            _ = proxy.started.notified() => {},
            _ = &mut begin => panic!("Begin completed before cancellation"),
        }
    })
    .await?;
    drop(begin);
    proxy.release.notify_one();
    connection
        .query("INSERT INTO laravel_canceled_records VALUES (1)")
        .insert()
        .await?;
    let persisted = observer
        .query("SELECT * FROM laravel_canceled_records WHERE value = 1")
        .select()
        .await?
        .len();
    connection.disconnect();

    let records = Arc::new(Mutex::new(Vec::new()));
    let mut tx = connection.begin().await?;
    tx.query("INSERT INTO laravel_canceled_records VALUES (2)")
        .insert()
        .await?;
    tx.after_commit(push(&records, 2)).await?;
    proxy.pause_next.store(true, Ordering::Release);
    let mut begin = Box::pin(tx.begin());
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::select! {
            _ = proxy.started.notified() => {},
            _ = &mut begin => panic!("Savepoint completed before cancellation"),
        }
    })
    .await?;
    drop(begin);
    proxy.release.notify_one();
    assert!(tx.query("SELECT 1").select().await.is_err());
    assert!(tx.begin().await.is_err());
    let committed = tx.commit().await.is_ok();
    let rolled_back = observer
        .query("SELECT * FROM laravel_canceled_records WHERE value = 2")
        .select()
        .await?
        .is_empty();
    assert_eq!(
        persisted, 1,
        "The next borrow must not inherit an abandoned transaction"
    );
    assert!(
        !committed,
        "A canceled savepoint cannot leave its parent eligible to commit"
    );
    assert!(records.lock().unwrap().is_empty());
    assert!(rolled_back);
    connection.close().await;
    observer
        .query("DROP TABLE laravel_canceled_records")
        .statement()
        .await?;
    observer.close().await;
    Ok(())
}

#[cfg(feature = "database-postgres")]
#[tokio::test]
#[ignore = "requires LARAVEL_TEST_POSTGRES_URL pointing to a disposable database"]
async fn postgres_rejected_savepoint_prevents_the_parent_from_committing() -> laravel::Result<()> {
    let (proxy, connection) = proxied_postgres(&application()).await?;
    let mut tx = connection.begin().await?;
    let observer = tx.observe();
    let records = Arc::new(Mutex::new(Vec::new()));
    tx.after_commit(push(&records, 1)).await?;
    proxy.reject_next_savepoint.store(true, Ordering::Release);
    let error = tx.begin().await.unwrap_err();
    let code = error
        .downcast_ref::<DatabaseError>()
        .and_then(DatabaseError::as_server_error)
        .and_then(|server| server.code.as_deref());
    assert_eq!(code, Some("42601"));
    let commit = tx.commit().await;
    assert_eq!(observer.outcome(), Some(db::TransactionOutcome::RolledBack));
    assert!(commit.is_err());
    assert!(records.lock().unwrap().is_empty());
    Ok(())
}

#[cfg(feature = "database-postgres")]
#[tokio::test]
#[ignore = "requires LARAVEL_TEST_POSTGRES_URL pointing to a disposable database"]
async fn postgres_verification_after_a_binding_error_does_not_take_a_snapshot() -> laravel::Result<()> {
    let manager = application().resolve::<DatabaseManager>().await;
    let connection = manager.connect(ConnectionConfig::new(std::env::var("LARAVEL_TEST_POSTGRES_URL")?))?;
    let mut tx = connection.begin().await?;
    let error = tx
        .query("SELECT $1")
        .bind(db::Vector::from(vec![0.0; 65_536]))
        .select()
        .await
        .unwrap_err();
    assert!(
        matches!(error.downcast_ref::<DatabaseError>(), Some(DatabaseError::Encode(_))),
        "{error}"
    );
    tx.query("SET TRANSACTION ISOLATION LEVEL SERIALIZABLE")
        .unprepared()
        .await?;
    tx.commit().await?;
    Ok(())
}

#[cfg(feature = "database-postgres")]
#[tokio::test]
#[ignore = "requires LARAVEL_TEST_POSTGRES_URL pointing to a disposable database"]
async fn postgres_response_errors_can_hide_a_later_statement_failure() -> laravel::Result<()> {
    let manager = application().resolve::<DatabaseManager>().await;
    let mut config = ConnectionConfig::new(std::env::var("LARAVEL_TEST_POSTGRES_URL")?);
    config.max_connections = 1;
    let connection = manager.connect(config)?;
    connection
        .query("CREATE TEMP TABLE orders (id INTEGER, \"é\" INTEGER)")
        .statement()
        .await?;
    // The driver can't read COPY output or decode the Latin-1 column name as UTF-8.
    for sql in [
        "COPY (SELECT 1) TO STDOUT; SELECT 1/0",
        "SELECT * FROM orders; SELECT 1/0",
    ] {
        let mut tx = connection.begin().await?;
        let observer = tx.observe();
        tx.query("INSERT INTO orders (id) VALUES (1)").insert().await?;
        tx.query("SET LOCAL client_encoding = 'LATIN1'").statement().await?;
        let error = tx.query(sql).unprepared().await.unwrap_err();
        assert!(
            matches!(
                error.downcast_ref::<DatabaseError>(),
                Some(DatabaseError::Protocol(_) | DatabaseError::Io(_))
            ),
            "{error}"
        );
        let commit = tx.commit().await;
        assert!(connection.query("SELECT * FROM orders").select().await?.is_empty());
        assert_eq!(observer.outcome(), Some(db::TransactionOutcome::RolledBack), "{sql}");
        assert!(commit.is_err());
    }

    // Without the division by zero, PostgreSQL can still commit the insert.
    let mut tx = connection.begin().await?;
    tx.query("INSERT INTO orders (id) VALUES (2)").insert().await?;
    tx.query("SET LOCAL client_encoding = 'LATIN1'").statement().await?;
    assert!(tx.query("COPY (SELECT 1) TO STDOUT").unprepared().await.is_err());
    assert!(tx.query("SELECT * FROM orders").unprepared().await.is_err());
    tx.commit().await?;
    assert_eq!(
        connection.query("SELECT id FROM orders").scalar::<i32>().await?,
        Some(2)
    );
    Ok(())
}

#[cfg(feature = "database-postgres")]
#[tokio::test]
#[ignore = "requires LARAVEL_TEST_POSTGRES_URL pointing to a disposable database"]
async fn postgres_caught_statement_error_cannot_commit_or_dispatch_callbacks() -> laravel::Result<()> {
    let manager = application().resolve::<DatabaseManager>().await;
    let connection = manager.connect(ConnectionConfig::new(std::env::var("LARAVEL_TEST_POSTGRES_URL")?))?;
    connection
        .query("CREATE TABLE laravel_aborted_records (value INTEGER PRIMARY KEY)")
        .unprepared()
        .await?;
    let records = Arc::new(Mutex::new(Vec::new()));
    let mut tx = connection.begin().await?;
    tx.query("INSERT INTO laravel_aborted_records VALUES (1)")
        .insert()
        .await?;
    tx.after_commit(push(&records, 1)).await?;
    assert!(
        tx.query("INSERT INTO laravel_aborted_records VALUES (1)")
            .insert()
            .await
            .is_err()
    );
    assert!(tx.commit().await.is_err());
    assert!(records.lock().unwrap().is_empty());
    assert!(
        connection
            .query("SELECT * FROM laravel_aborted_records")
            .select()
            .await?
            .is_empty()
    );

    let mut tx = connection.begin().await?;
    tx.query("INSERT INTO laravel_aborted_records VALUES (2)")
        .insert()
        .await?;
    let mut child = tx.begin().await?;
    assert!(
        child
            .query("INSERT INTO laravel_aborted_records VALUES (2)")
            .insert()
            .await
            .is_err()
    );
    child.rollback().await?;
    tx.after_commit(push(&records, 2)).await?;
    tx.commit().await?;
    assert_eq!(*records.lock().unwrap(), [2]);
    assert_eq!(
        connection
            .query("SELECT * FROM laravel_aborted_records")
            .select()
            .await?
            .len(),
        1
    );
    connection
        .query("DROP TABLE laravel_aborted_records")
        .unprepared()
        .await?;
    connection.close().await;
    Ok(())
}

#[cfg(feature = "database-postgres")]
#[tokio::test]
#[ignore = "requires LARAVEL_TEST_POSTGRES_URL pointing to a disposable database"]
async fn postgres_commit_failure_retries_without_retaining_failed_attempt_callbacks() -> laravel::Result<()> {
    let manager = application().resolve::<DatabaseManager>().await;
    let connection = manager.connect(ConnectionConfig::new(std::env::var("LARAVEL_TEST_POSTGRES_URL")?))?;
    connection
        .query(
            "DROP TABLE IF EXISTS laravel_retry_records; DROP SEQUENCE IF EXISTS laravel_retry_attempt;
        CREATE SEQUENCE laravel_retry_attempt; CREATE TABLE laravel_retry_records (value INTEGER);
        CREATE OR REPLACE FUNCTION laravel_fail_first_commit() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN IF nextval('laravel_retry_attempt') = 1 THEN
        RAISE EXCEPTION USING ERRCODE = '40001', MESSAGE = 'serialization failure at commit'; END IF;
        RETURN NEW; END $$;
        CREATE CONSTRAINT TRIGGER laravel_retry_commit AFTER INSERT ON laravel_retry_records
        DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION laravel_fail_first_commit()",
        )
        .unprepared()
        .await?;
    let attempts = AtomicUsize::new(0);
    let records = Arc::new(Mutex::new(Vec::new()));
    connection
        .transaction_with_attempts(3, async |tx| {
            let attempt = attempts.fetch_add(1, Ordering::SeqCst) as i64 + 1;
            tx.query("INSERT INTO laravel_retry_records VALUES (42)")
                .insert()
                .await?;
            record_after_commit(Arc::clone(&records), attempt).await?;
            Ok(())
        })
        .await?;
    assert_eq!(attempts.into_inner(), 2);
    assert_eq!(*records.lock().unwrap(), [2]);
    assert_eq!(
        connection
            .query("SELECT value FROM laravel_retry_records")
            .select_one()
            .await?
            .unwrap()
            .try_get::<i32>("value")?,
        42
    );
    assert_eq!(
        connection
            .query("SELECT * FROM laravel_retry_records")
            .select()
            .await?
            .len(),
        1
    );
    connection.query("DROP TABLE laravel_retry_records; DROP SEQUENCE laravel_retry_attempt; DROP FUNCTION laravel_fail_first_commit()").unprepared().await?;
    connection.close().await;
    Ok(())
}

#[tokio::test]
async fn released_savepoint_contexts_forward_to_the_parent_and_other_connections_finish_on_their_own()
-> laravel::Result<()> {
    let app = application();
    app.scope(async || {
        let records = Arc::new(Mutex::new(Vec::new()));
        let connection = db::default_connection()?;
        let child = connection
            .transaction({
                let records = Arc::clone(&records);
                async move |tx| {
                    record_after_commit(Arc::clone(&records), 1).await?;
                    let mut savepoint = tx.begin().await?;
                    let context = savepoint
                        .scope({
                            let records = Arc::clone(&records);
                            async move |_| {
                                record_after_commit(records, 2).await?;
                                Ok(laravel::context::Context::current().unwrap())
                            }
                        })
                        .await?;
                    savepoint.commit().await?;
                    context.scope(record_after_commit(Arc::clone(&records), 3)).await?;
                    let child = db::connection("reporting")?.begin().await?;
                    child.after_commit(push(&records, 4)).await?;
                    Ok(child)
                }
            })
            .await?;
        assert_eq!(*records.lock().unwrap(), [2, 1, 3]);
        child.commit().await?;
        assert_eq!(*records.lock().unwrap(), [2, 1, 3, 4]);
        Ok::<_, laravel::Error>(())
    })
    .await
}

#[tokio::test]
async fn background_work_begins_its_own_transaction_after_the_one_it_started_in() -> laravel::Result<()> {
    let app = application();
    app.scope(async || {
        let (sender, receiver) = tokio::sync::oneshot::channel();
        db::default_connection()?
            .transaction(async move |_| {
                let started = Arc::new(tokio::sync::Notify::new());
                laravel::task::background({
                    let started = Arc::clone(&started);
                    async move {
                        started.notify_one();
                        let result = db::default_connection()?
                            .transaction(async |tx| {
                                tx.query("SELECT 1").statement().await?;
                                Ok(())
                            })
                            .await;
                        let _ = sender.send(result.map_err(|error| error.to_string()));
                        Ok(())
                    }
                })?;
                started.notified().await;
                Ok(())
            })
            .await?;

        let result = tokio::time::timeout(Duration::from_secs(5), receiver)
            .await
            .expect("the background transaction finishes")
            .expect("the background work reports its result");
        assert_eq!(result, Ok(()));
        Ok(())
    })
    .await
}

#[tokio::test]
async fn a_query_without_tx_joins_the_transaction_that_holds_the_only_connection() -> laravel::Result<()> {
    let app = application();

    app.scope(async || {
        db::query!("CREATE TABLE notes (body TEXT)").statement().await?;
        db::transaction(async |tx| {
            tx.query("INSERT INTO notes VALUES ('through tx')").insert().await?;
            let seen = tokio::time::timeout(
                Duration::from_secs(5),
                db::query!("SELECT COUNT(*) FROM notes").scalar::<i64>(),
            )
            .await
            .expect("a joined query must not wait for the pool's only connection")?;
            assert_eq!(seen, Some(1), "the joined query sees the transaction's uncommitted row");
            db::query!("INSERT INTO notes VALUES ('joined')").insert().await?;
            Ok(())
        })
        .await?;

        let rolled_back: laravel::Result<()> = db::transaction(async |_| {
            db::query!("INSERT INTO notes VALUES ('rolled back')").insert().await?;
            Err(laravel::abort_with(409, "Roll back"))
        })
        .await;
        assert_eq!(rolled_back.unwrap_err().status().as_u16(), 409);

        let bodies: Vec<String> = db::query!("SELECT body FROM notes ORDER BY rowid")
            .select()
            .await?
            .iter()
            .map(|row| row.try_get("body"))
            .collect::<laravel::Result<_>>()?;
        assert_eq!(bodies, ["through tx", "joined"]);
        Ok(())
    })
    .await
}

async fn assert_nests_in_a_savepoint() -> laravel::Result<()> {
    let connection = db::default_connection()?;
    let savepoint = tokio::time::timeout(Duration::from_secs(5), connection.begin())
        .await
        .expect("a nested begin on the same connection must not wait for its pool")?;
    assert_eq!(savepoint.level(), 2);
    savepoint.rollback().await
}

#[tokio::test]
async fn transactions_begun_inside_another_transactions_closure_keep_their_own_callbacks() -> laravel::Result<()> {
    let app = application();
    app.scope(async || {
        let records = Arc::new(Mutex::new(Vec::new()));
        let reporting = db::connection("reporting")?;
        let result: laravel::Result<()> = db::default_connection()?
            .transaction({
                let records = Arc::clone(&records);
                let reporting = reporting.clone();
                async move |_| {
                    record_after_commit(Arc::clone(&records), 1).await?;
                    reporting
                        .transaction({
                            let records = Arc::clone(&records);
                            async move |tx| {
                                tx.query("CREATE TABLE notes (body TEXT)").statement().await?;
                                record_after_commit(Arc::clone(&records), 2).await?;
                                assert_nests_in_a_savepoint().await
                            }
                        })
                        .await?;
                    assert_eq!(*records.lock().unwrap(), [2]);

                    reporting
                        .transaction_with_attempts(2, {
                            let records = Arc::clone(&records);
                            async move |_| record_after_commit(Arc::clone(&records), 3).await
                        })
                        .await?;
                    assert_eq!(*records.lock().unwrap(), [2, 3]);
                    assert_nests_in_a_savepoint().await?;

                    record_after_commit(Arc::clone(&records), 4).await?;
                    Err(laravel::abort_with(409, "Roll back the outer transaction"))
                }
            })
            .await;
        assert_eq!(result.unwrap_err().status().as_u16(), 409);
        assert_eq!(*records.lock().unwrap(), [2, 3]);
        assert_eq!(
            reporting.query("SELECT COUNT(*) FROM notes").scalar::<i64>().await?,
            Some(0)
        );
        Ok::<_, laravel::Error>(())
    })
    .await
}

#[tokio::test]
async fn callback_factory_restores_its_captured_application_context_even_for_manual_commit() -> laravel::Result<()> {
    let app = application();
    let records = Arc::new(Mutex::new(Vec::new()));
    let tx = app
        .scope({
            let records = Arc::clone(&records);
            async move || {
                let tx = db::default_connection()?.begin().await?;
                tx.after_commit(move || {
                    assert!(laravel::context::Context::current().is_some());
                    async move {
                        records.lock().unwrap().push(1);
                        Ok(())
                    }
                })
                .await?;
                Ok::<_, laravel::Error>(tx)
            }
        })
        .await?;
    assert!(laravel::context::Context::current().is_none());
    tx.commit().await?;
    assert_eq!(*records.lock().unwrap(), [1]);

    let connection = default_connection(&app).await?;
    let tx = connection.begin().await?;
    tx.after_commit(|| {
        assert!(laravel::context::Context::current().is_none());
        async {
            assert!(laravel::context::Context::current().is_none());
            Ok(())
        }
    })
    .await?;
    app.scope(async move || tx.commit().await).await?;
    Ok(())
}

#[cfg(feature = "database-mysql")]
#[tokio::test]
#[ignore = "requires LARAVEL_TEST_MYSQL_URL pointing to a disposable InnoDB database"]
async fn mysql_binlog_error_after_commit_leaves_the_outcome_unknown() -> laravel::Result<()> {
    use std::sync::atomic::AtomicBool;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    let manager = application().resolve::<DatabaseManager>().await;
    let url = std::env::var("LARAVEL_TEST_MYSQL_URL")?;
    let reader = manager.connect(ConnectionConfig::new(&url))?;
    reader
        .query(
            "DROP TABLE IF EXISTS laravel_binlog_records;
             CREATE TABLE laravel_binlog_records (id INTEGER) ENGINE=InnoDB",
        )
        .unprepared()
        .await?;

    // Replace the server's OK packet only after InnoDB has committed the insert.
    let mut url = url::Url::parse(&url)?;
    let host = url.host_str().unwrap_or("localhost").to_owned();
    let port = url.port().unwrap_or(3306);
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    url.set_host(Some("127.0.0.1"))?;
    url.set_port(Some(listener.local_addr()?.port())).unwrap();
    url.query_pairs_mut().append_pair("ssl-mode", "disabled");
    let fail_commit = AtomicBool::new(false);
    let proxy = async {
        let (mut client, _) = listener.accept().await?;
        let mut server = TcpStream::connect((host.as_str(), port)).await?;
        let (mut requests, mut replies) = client.split();
        let (mut responses, mut commands) = server.split();
        tokio::select! {
            result = tokio::io::copy(&mut requests, &mut commands) => result.map(|_| ()),
            result = async {
                loop {
                    let mut header = [0; 4];
                    responses.read_exact(&mut header).await?;
                    let mut body = vec![0; (u32::from_le_bytes(header) & 0xffffff) as usize];
                    responses.read_exact(&mut body).await?;
                    if fail_commit.swap(false, Ordering::AcqRel) {
                        assert_eq!(body[0], 0);
                        // ER_ERROR_ON_WRITE (1026), SQLSTATE HY000.
                        body = b"\xff\x02\x04#HY000Error writing binary log".to_vec();
                        header[..3].copy_from_slice(&(body.len() as u32).to_le_bytes()[..3]);
                    }
                    replies.write_all(&header).await?;
                    replies.write_all(&body).await?;
                }
            } => result,
        }
    };
    let connection = manager.connect(ConnectionConfig::new(url.as_str()))?;
    let write = async {
        let mut tx = connection.begin().await?;
        let observer = tx.observe();
        tx.query("INSERT INTO laravel_binlog_records VALUES (1)")
            .unprepared()
            .await?;
        fail_commit.store(true, Ordering::Release);
        let error = tx.commit().await.unwrap_err();
        assert!(error.to_string().contains("Error writing binary log"), "{error}");
        Ok::<_, laravel::Error>(observer.outcome())
    };
    tokio::pin!(write);
    let outcome = tokio::select! {
        result = &mut write => result?,
        result = proxy => {
            result?;
            write.await?
        }
    };
    let rows = reader.query("SELECT * FROM laravel_binlog_records").select().await?;
    reader.query("DROP TABLE laravel_binlog_records").statement().await?;
    assert_eq!(rows.len(), 1);
    assert_eq!(outcome, Some(db::TransactionOutcome::Unknown));
    Ok(())
}

#[cfg(feature = "database-mysql")]
#[tokio::test]
#[ignore = "requires LARAVEL_TEST_MYSQL_URL pointing to a disposable InnoDB database"]
async fn mysql_rejects_further_statements_after_the_lock_table_fills() -> laravel::Result<()> {
    let manager = application().resolve::<DatabaseManager>().await;
    let connection = manager.connect(ConnectionConfig::new(std::env::var("LARAVEL_TEST_MYSQL_URL")?))?;
    let mut tx = connection.begin().await?;
    let observer = tx.observe();
    // Simulate InnoDB's error without exhausting the server's lock table.
    let error = tx
        .query("SIGNAL SQLSTATE 'HY000' SET MYSQL_ERRNO = 1206, MESSAGE_TEXT = 'Lock table full'")
        .unprepared()
        .await
        .unwrap_err();
    assert!(error.to_string().contains("Lock table full"), "{error}");
    assert!(tx.query("SELECT 1").select().await.is_err());
    assert!(tx.commit().await.is_err());
    assert_eq!(observer.outcome(), Some(db::TransactionOutcome::RolledBack));
    Ok(())
}

#[cfg(feature = "database-mysql")]
#[tokio::test]
#[ignore = "requires LARAVEL_TEST_MYSQL_URL pointing to a disposable InnoDB database"]
async fn mysql_lock_timeout_only_allows_more_writes_if_the_transaction_survived() -> laravel::Result<()> {
    use db::TransactionOutcome::{Committed, RolledBack};

    let manager = application().resolve::<DatabaseManager>().await;
    let connection = manager.connect(ConnectionConfig::new(std::env::var("LARAVEL_TEST_MYSQL_URL")?))?;
    let rolls_back = connection
        .query("SELECT CAST(@@innodb_rollback_on_timeout AS SIGNED)")
        .scalar::<i64>()
        .await?
        == Some(1);
    connection
        .query(
            "DROP TABLE IF EXISTS laravel_timeout_records;
             CREATE TABLE laravel_timeout_records (id INTEGER PRIMARY KEY) ENGINE=InnoDB;
             INSERT INTO laravel_timeout_records VALUES (1)",
        )
        .unprepared()
        .await?;
    let mut blocker = connection.begin().await?;
    blocker
        .query("DELETE FROM laravel_timeout_records WHERE id = 1")
        .delete()
        .await?;
    let mut tx = connection.begin().await?;
    let observer = tx.observe();
    tx.query("SET SESSION innodb_lock_wait_timeout = 1").statement().await?;
    tx.query("INSERT INTO laravel_timeout_records VALUES (2)")
        .insert()
        .await?;
    let error = tx
        .query("DELETE FROM laravel_timeout_records WHERE id = 1")
        .delete()
        .await
        .unwrap_err();
    assert_mysql_errno(&error, 1205);
    blocker.rollback().await?;

    let write = tx
        .query("INSERT INTO laravel_timeout_records VALUES (3)")
        .insert()
        .await;
    let commit = tx.commit().await;
    let rows = connection
        .query("SELECT id FROM laravel_timeout_records")
        .select()
        .await?;
    connection
        .query("DROP TABLE laravel_timeout_records")
        .statement()
        .await?;
    if rolls_back {
        assert!(write.is_err());
        assert!(commit.is_err());
        assert_eq!(observer.outcome(), Some(RolledBack));
        assert_eq!(rows.len(), 1);
    } else {
        write?;
        commit?;
        assert_eq!(observer.outcome(), Some(Committed));
        assert_eq!(rows.len(), 3);
    }
    Ok(())
}

#[cfg(feature = "database-mysql")]
fn assert_mysql_errno(error: &laravel::Error, expected: u16) {
    let errno = error
        .downcast_ref::<DatabaseError>()
        .and_then(DatabaseError::as_server_error)
        .and_then(|server| server.mysql_errno);
    assert_eq!(errno, Some(expected), "{error}");
}

#[cfg(feature = "database-mysql")]
#[tokio::test]
#[ignore = "requires LARAVEL_TEST_MYSQL_URL pointing to a disposable InnoDB database"]
async fn mysql_checks_whether_a_failed_procedure_rolled_back_the_transaction() -> laravel::Result<()> {
    use db::TransactionOutcome::{Committed, RolledBack};
    use futures_util::TryStreamExt;

    #[derive(Debug)]
    enum Call {
        Unprepared,
        Uncached,
        ReadToEnd,
        DropBeforeSavepoint,
        DropBeforeCommit,
        DropBeforeRollback,
    }

    async fn drop_after_first_row(tx: &mut db::Transaction<'_>, procedure: &'static str) -> laravel::Result<()> {
        let mut cursor = tx.query(procedure).cursor();
        assert!(cursor.try_next().await?.is_some());
        Ok(())
    }

    let manager = application().resolve::<DatabaseManager>().await;
    let url = std::env::var("LARAVEL_TEST_MYSQL_URL")?;
    let connection = manager.connect(ConnectionConfig::new(&url))?;
    let separator = if url.contains('?') { '&' } else { '?' };
    let uncached = manager.connect(ConnectionConfig::new(format!(
        "{url}{separator}statement_cache_capacity=0"
    )))?;
    // Return a row before raising the same error with and without a rollback.
    connection
        .query(
            "DROP TABLE IF EXISTS laravel_procedure_records;
             CREATE TABLE laravel_procedure_records (id INTEGER PRIMARY KEY) ENGINE=InnoDB;
             DROP PROCEDURE IF EXISTS laravel_fail;
             CREATE PROCEDURE laravel_fail(IN should_rollback BOOLEAN) BEGIN
                 SELECT 1;
                 IF should_rollback THEN ROLLBACK; END IF;
                 SIGNAL SQLSTATE '45000' SET MYSQL_ERRNO = 1644;
             END",
        )
        .unprepared()
        .await?;
    for (procedure, rolls_back) in [("CALL laravel_fail(FALSE)", false), ("CALL laravel_fail(TRUE)", true)] {
        for call in [
            Call::DropBeforeRollback,
            Call::DropBeforeCommit,
            Call::ReadToEnd,
            Call::DropBeforeSavepoint,
            Call::Uncached,
            Call::Unprepared,
        ] {
            let mut tx = match call {
                Call::Uncached => uncached.begin().await?,
                _ => connection.begin().await?,
            };
            let observer = tx.observe();
            tx.query("INSERT INTO laravel_procedure_records VALUES (1)")
                .insert()
                .await?;
            let error = match call {
                Call::Uncached => tx.query(procedure).select().await.unwrap_err(),
                Call::Unprepared => tx.query(procedure).unprepared().await.unwrap_err(),
                Call::ReadToEnd => tx.query(procedure).cursor().try_collect::<Vec<_>>().await.unwrap_err(),
                Call::DropBeforeRollback => {
                    let mut child = tx.begin().await?;
                    let savepoint = child.observe();
                    child
                        .query("INSERT INTO laravel_procedure_records VALUES (3)")
                        .insert()
                        .await?;
                    drop_after_first_row(&mut child, procedure).await?;
                    let error = child.rollback().await.unwrap_err();
                    assert_eq!(savepoint.outcome(), Some(RolledBack));
                    error
                }
                Call::DropBeforeCommit => {
                    drop_after_first_row(&mut tx, procedure).await?;
                    assert_mysql_errno(&tx.commit().await.unwrap_err(), 1644);
                    assert_eq!(observer.outcome(), Some(RolledBack));
                    assert!(
                        connection
                            .query("SELECT id FROM laravel_procedure_records")
                            .select()
                            .await?
                            .is_empty()
                    );
                    continue;
                }
                Call::DropBeforeSavepoint => {
                    drop_after_first_row(&mut tx, procedure).await?;
                    tx.begin().await.unwrap_err()
                }
            };
            assert_mysql_errno(&error, 1644);
            let write = tx
                .query("INSERT INTO laravel_procedure_records VALUES (2)")
                .insert()
                .await;
            let commit = tx.commit().await;
            let rows = connection
                .query("SELECT id FROM laravel_procedure_records ORDER BY id")
                .select()
                .await?
                .iter()
                .map(|row| row.try_get::<i32>(0))
                .collect::<laravel::Result<Vec<_>>>()?;
            if rolls_back {
                assert!(rows.is_empty(), "{call:?}: {rows:?}");
                assert!(write.is_err());
                assert!(commit.is_err());
                assert_eq!(observer.outcome(), Some(RolledBack));
            } else {
                write?;
                commit?;
                assert_eq!(rows, [1, 2], "{call:?}");
                assert_eq!(observer.outcome(), Some(Committed));
            }
            connection
                .query("DELETE FROM laravel_procedure_records")
                .delete()
                .await?;
        }
    }
    connection
        .query("DROP PROCEDURE laravel_fail; DROP TABLE laravel_procedure_records")
        .unprepared()
        .await?;
    Ok(())
}

#[cfg(feature = "database-mysql")]
#[tokio::test]
#[ignore = "requires LARAVEL_TEST_MYSQL_URL pointing to a disposable InnoDB database"]
async fn mysql_nested_deadlock_discards_the_lease_and_retries_the_root_transaction() -> laravel::Result<()> {
    let manager = application().resolve::<DatabaseManager>().await;
    let connection = manager.connect(ConnectionConfig::new(std::env::var("LARAVEL_TEST_MYSQL_URL")?))?;
    connection
        .query(
            "DROP TABLE IF EXISTS laravel_retry_records;
        CREATE TABLE laravel_retry_records (id INTEGER PRIMARY KEY, value INTEGER) ENGINE=InnoDB;
        INSERT INTO laravel_retry_records VALUES (1,0),(2,0),(3,0),(4,0),(5,0),(6,0),(7,0),(8,0),(9,0),(10,0)",
        )
        .unprepared()
        .await?;
    let mut peer = connection.begin().await?;
    peer.query("UPDATE laravel_retry_records SET value = 1 WHERE id > 1")
        .update()
        .await?;
    let (done, completion) = tokio::sync::oneshot::channel();
    let peer = Mutex::new(Some((peer, done)));
    let records = Arc::new(Mutex::new(Vec::new()));
    let attempts = AtomicUsize::new(0);
    tokio::time::timeout(
        Duration::from_secs(10),
        connection.transaction_with_attempts(3, async |tx| {
            let attempt = attempts.fetch_add(1, Ordering::SeqCst) as i64 + 1;
            let peer = if attempt == 1 {
                peer.lock().unwrap().take()
            } else {
                None
            };
            record_after_commit(Arc::clone(&records), attempt).await?;
            tx.query("UPDATE laravel_retry_records SET value = value + 1 WHERE id = 1")
                .update()
                .await?;
            if let Some((mut peer, done)) = peer {
                let (started, waiting) = tokio::sync::oneshot::channel();
                tokio::spawn(async move {
                    let result = async {
                        let mut query = Box::pin(
                            peer.query("UPDATE laravel_retry_records SET value = value + 1 WHERE id = 1")
                                .update(),
                        );
                        assert!(
                            tokio::time::timeout(Duration::from_millis(100), &mut query)
                                .await
                                .is_err()
                        );
                        started.send(()).unwrap();
                        query.await?;
                        peer.commit().await
                    }
                    .await;
                    done.send(result).unwrap();
                });
                waiting.await?;
            }
            let mut child = tx.begin().await?;
            child.after_commit(push(&records, 100 + attempt)).await?;
            child
                .query("UPDATE laravel_retry_records SET value = value + 1 WHERE id = 2")
                .update()
                .await?;
            child.commit().await?;
            Ok(())
        }),
    )
    .await
    .unwrap()?;
    completion.await??;
    assert_eq!(attempts.into_inner(), 2);
    assert_eq!(*records.lock().unwrap(), [102, 2]);
    for id in [1_i32, 2] {
        assert_eq!(
            connection
                .query("SELECT value FROM laravel_retry_records WHERE id = ?")
                .bind(id)
                .select_one()
                .await?
                .unwrap()
                .try_get::<i32>("value")?,
            2
        );
    }
    connection.query("DROP TABLE laravel_retry_records").statement().await?;
    connection.close().await;
    Ok(())
}

#[tokio::test]
async fn after_commit_failure_keeps_committed_data_and_never_retries_the_body() -> laravel::Result<()> {
    let app = application();
    let connection = default_connection(&app).await?;
    connection
        .query("CREATE TABLE records (value INTEGER)")
        .statement()
        .await?;
    let records = Arc::new(Mutex::new(Vec::new()));
    let attempts = Arc::new(AtomicUsize::new(0));
    let error = connection
        .transaction_with_attempts(3, {
            let records = Arc::clone(&records);
            let attempts = Arc::clone(&attempts);
            let connection = connection.clone();
            async move |tx| {
                attempts.fetch_add(1, Ordering::SeqCst);
                let records = Arc::clone(&records);
                let connection = connection.clone();
                tx.query("INSERT INTO records VALUES (42)").insert().await?;
                let observer = db::observe_transaction().unwrap();
                db::after_commit(move || async move {
                    assert_eq!(observer.outcome(), Some(db::TransactionOutcome::Committed));
                    assert_eq!(
                        connection
                            .query("SELECT value FROM records")
                            .select_one()
                            .await?
                            .unwrap()
                            .try_get::<i64>("value")?,
                        42
                    );
                    record_after_commit(Arc::clone(&records), 1).await?;
                    Err(laravel::abort_with(500, "Deferred work failed"))
                })
                .await?;
                db::after_commit(|| async { panic!("Must stop at first callback failure") }).await?;
                Ok(())
            }
        })
        .await
        .unwrap_err();
    assert!(error.is::<db::AfterCommitError>());
    let messages: Vec<_> = error.chain().map(ToString::to_string).take(2).collect();
    assert_eq!(
        messages,
        [
            "database transaction committed, but an after-commit callback failed",
            "Deferred work failed"
        ]
    );
    assert_eq!(attempts.load(Ordering::SeqCst), 1);
    assert_eq!(*records.lock().unwrap(), [1]);
    assert_eq!(connection.query("SELECT value FROM records").select().await?.len(), 1);
    Ok(())
}

#[tokio::test]
async fn failed_commit_cancellation_and_panic_discard_callbacks_and_roll_back() -> laravel::Result<()> {
    use futures_util::FutureExt;
    let app = application();
    let connection = default_connection(&app).await?;
    connection
        .query("CREATE TABLE parents (id INTEGER PRIMARY KEY)")
        .statement()
        .await?;
    connection
        .query("CREATE TABLE children (parent_id INTEGER REFERENCES parents(id) DEFERRABLE INITIALLY DEFERRED)")
        .statement()
        .await?;
    let records = Arc::new(Mutex::new(Vec::new()));
    let (send, observer) = tokio::sync::oneshot::channel();
    let result = connection
        .transaction({
            let records = Arc::clone(&records);
            async move |tx| {
                tx.query("INSERT INTO children VALUES (42)").insert().await?;
                send.send(tx.observe()).unwrap();
                record_after_commit(records, 1).await?;
                Ok(())
            }
        })
        .await;
    assert!(result.unwrap_err().is::<DatabaseError>());
    assert_eq!(observer.await?.outcome(), Some(db::TransactionOutcome::RolledBack));
    assert!(connection.query("SELECT * FROM children").select().await?.is_empty());

    let mut canceled = Box::pin(connection.transaction({
        let records = Arc::clone(&records);
        async move |tx| {
            tx.query("INSERT INTO parents VALUES (7)").insert().await?;
            record_after_commit(records, 2).await?;
            std::future::pending::<laravel::Result<()>>().await
        }
    }));
    assert!(
        tokio::time::timeout(Duration::from_millis(50), &mut canceled)
            .await
            .is_err()
    );
    drop(canceled);
    let panicked = std::panic::AssertUnwindSafe(connection.transaction::<(), _>({
        let records = Arc::clone(&records);
        async move |tx| {
            tx.query("INSERT INTO parents VALUES (8)").insert().await?;
            record_after_commit(records, 3).await?;
            panic!("Abort transaction")
        }
    }))
    .catch_unwind()
    .await;
    assert!(panicked.is_err());
    assert!(records.lock().unwrap().is_empty());
    assert!(connection.query("SELECT * FROM parents").select().await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn sqlite_transactions_serialize_concurrent_read_then_write() -> laravel::Result<()> {
    let directory = tempfile::tempdir()?;
    let manager = application().resolve::<DatabaseManager>().await;
    let mut config = ConnectionConfig::new(format!(
        "sqlite://{}?mode=rwc",
        directory.path().join("read-then-write.sqlite").display()
    ));
    config.max_connections = 1;
    let first = manager.connect(config.clone())?;
    let second = manager.connect(config)?;
    first
        .query("CREATE TABLE counters (id INTEGER PRIMARY KEY, value INTEGER)")
        .statement()
        .await?;
    first.query("INSERT INTO counters VALUES (1, 0)").insert().await?;

    let first_entered = Arc::new(tokio::sync::Notify::new());
    let signal_entered = Arc::clone(&first_entered);
    let writer_one = tokio::spawn({
        let first = first.clone();
        async move {
            first
                .transaction(async move |tx| {
                    let current = tx
                        .query("SELECT value FROM counters WHERE id = 1")
                        .scalar::<i64>()
                        .await?
                        .unwrap();
                    signal_entered.notify_one();
                    tokio::time::sleep(Duration::from_millis(150)).await;
                    tx.query("UPDATE counters SET value = ? WHERE id = 1")
                        .bind(current + 1)
                        .update()
                        .await?;
                    Ok(current)
                })
                .await
        }
    });

    first_entered.notified().await;
    let second_saw = second
        .transaction(async |tx| {
            let current = tx
                .query("SELECT value FROM counters WHERE id = 1")
                .scalar::<i64>()
                .await?
                .unwrap();
            tx.query("UPDATE counters SET value = ? WHERE id = 1")
                .bind(current + 1)
                .update()
                .await?;
            Ok(current)
        })
        .await?;

    let first_saw = writer_one.await.unwrap()?;
    assert_eq!(first_saw, 0);
    assert_eq!(
        second_saw, 1,
        "second transaction must wait for first to commit before reading"
    );
    assert_eq!(
        first
            .query("SELECT value FROM counters WHERE id = 1")
            .scalar::<i64>()
            .await?,
        Some(2)
    );
    Ok(())
}

#[tokio::test]
async fn read_only_sqlite_transaction_uses_deferred_begin() -> laravel::Result<()> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("readonly.sqlite");
    let manager = application().resolve::<DatabaseManager>().await;
    let mut rw_config = ConnectionConfig::new(format!("sqlite://{}?mode=rwc", path.display()));
    rw_config.max_connections = 1;
    let rw = manager.connect(rw_config)?;
    rw.query("CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT)")
        .statement()
        .await?;
    rw.query("INSERT INTO items VALUES (1, 'alpha')").insert().await?;

    let mut ro_config = ConnectionConfig::new(format!("sqlite://{}?mode=ro", path.display()));
    ro_config.max_connections = 1;
    let ro = manager.connect(ro_config)?;
    let queries = Arc::new(Mutex::new(Vec::new()));
    ro.listen({
        let queries = Arc::clone(&queries);
        move |query| queries.lock().unwrap().push(query.sql.clone())
    });

    let name = ro
        .transaction(async |tx| tx.query("SELECT name FROM items WHERE id = 1").scalar::<String>().await)
        .await?;
    assert_eq!(name.as_deref(), Some("alpha"));
    let queries = queries.lock().unwrap().clone();
    assert!(queries.contains(&"BEGIN".to_string()), "{queries:?}");
    assert!(!queries.contains(&"BEGIN IMMEDIATE".to_string()), "{queries:?}");
    Ok(())
}

#[tokio::test]
async fn retries_roll_back_busy_attempts_and_only_dispatch_successful_attempt_callbacks() -> laravel::Result<()> {
    let directory = tempfile::tempdir()?;
    let manager = application().resolve::<DatabaseManager>().await;
    let mut config = ConnectionConfig::new(format!(
        "sqlite://{}?mode=rwc",
        directory.path().join("retry.sqlite").display()
    ));
    config.max_connections = 1;
    let connection = manager.connect(config.clone())?;
    let blocker = manager.connect(config)?;
    let mut instant_busy = ConnectionConfig::new(format!(
        "sqlite://{}?mode=rwc&busy_timeout=0",
        directory.path().join("retry.sqlite").display()
    ));
    instant_busy.max_connections = 1;
    let contester = manager.connect(instant_busy)?;
    connection
        .query("CREATE TABLE records (id INTEGER PRIMARY KEY, value INTEGER)")
        .statement()
        .await?;
    connection.query("INSERT INTO records VALUES (1, 0)").insert().await?;

    let records = Arc::new(Mutex::new(Vec::new()));
    let attempts = Arc::new(AtomicUsize::new(0));
    let observers = Mutex::new(Vec::new());
    connection
        .transaction_with_attempts(3, {
            let attempts = Arc::clone(&attempts);
            let observers = &observers;
            let records = Arc::clone(&records);
            let contester = contester.clone();
            async move |tx| {
                let attempt = attempts.fetch_add(1, Ordering::SeqCst) as i64 + 1;
                observers.lock().unwrap().push(tx.observe());
                record_after_commit(Arc::clone(&records), attempt).await?;
                let child = tx.begin().await?;
                child.after_commit(push(&records, 100 + attempt)).await?;
                child.commit().await?;
                tx.query("UPDATE records SET value = value + 1 WHERE id = 1")
                    .update()
                    .await?;
                if attempt == 1 {
                    let busy = contester
                        .query("UPDATE records SET value = 99 WHERE id = 1")
                        .update()
                        .await
                        .unwrap_err();
                    assert!(busy.is::<DatabaseError>());
                    return Err(busy);
                }
                Ok(())
            }
        })
        .await?;
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    let observers = observers.into_inner().unwrap();
    assert_eq!(observers[0].outcome(), Some(db::TransactionOutcome::RolledBack));
    assert_eq!(observers[1].outcome(), Some(db::TransactionOutcome::Committed));
    assert_eq!(*records.lock().unwrap(), [102, 2]);
    assert_eq!(
        connection
            .query("SELECT value FROM records WHERE id = 1")
            .select_one()
            .await?
            .unwrap()
            .try_get::<i64>("value")?,
        1
    );

    let mut short = ConnectionConfig::new(format!(
        "sqlite://{}?mode=rwc&busy_timeout=50",
        directory.path().join("retry.sqlite").display()
    ));
    short.max_connections = 1;
    let waiter = manager.connect(short)?;
    let begin_attempts = Arc::new(AtomicUsize::new(0));
    waiter.before_starting_transaction({
        let begin_attempts = Arc::clone(&begin_attempts);
        move |_, _| {
            begin_attempts.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    });
    let hold = Arc::new(tokio::sync::Notify::new());
    let release = Arc::clone(&hold);
    let holder = tokio::spawn({
        let blocker = blocker.clone();
        async move {
            let mut locked = blocker.begin().await?;
            locked
                .query("UPDATE records SET value = 99 WHERE id = 1")
                .update()
                .await?;
            release.notify_one();
            tokio::time::sleep(Duration::from_millis(90)).await;
            locked.rollback().await?;
            Ok::<(), laravel::Error>(())
        }
    });
    hold.notified().await;
    waiter
        .transaction_with_attempts(4, async |tx| {
            tx.query("UPDATE records SET value = value + 1 WHERE id = 1")
                .update()
                .await?;
            Ok(())
        })
        .await?;
    holder.await.unwrap()?;
    assert_eq!(
        connection
            .query("SELECT value FROM records WHERE id = 1")
            .scalar::<i64>()
            .await?,
        Some(2)
    );

    let mut locked = blocker.begin().await?;
    locked
        .query("UPDATE records SET value = 99 WHERE id = 1")
        .update()
        .await?;
    attempts.store(0, Ordering::SeqCst);
    begin_attempts.store(0, Ordering::SeqCst);
    let result = waiter
        .transaction_with_attempts(3, {
            let attempts = Arc::clone(&attempts);
            async move |_| {
                attempts.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        })
        .await;
    assert!(result.unwrap_err().is::<DatabaseError>());
    assert_eq!(attempts.load(Ordering::SeqCst), 0, "begin fails before the callback");
    assert_eq!(
        begin_attempts.load(Ordering::SeqCst),
        3,
        "transaction_with_attempts(3) should retry busy BEGIN IMMEDIATE 3 times"
    );
    locked.rollback().await?;
    attempts.store(0, Ordering::SeqCst);
    let result = connection
        .transaction_with_attempts(3, async |tx| {
            attempts.fetch_add(1, Ordering::SeqCst);
            tx.query("INSERT INTO missing_table VALUES (1)").insert().await?;
            Ok(())
        })
        .await;
    assert!(result.is_err());
    assert_eq!(attempts.load(Ordering::SeqCst), 1);
    assert!(
        connection
            .transaction_with_attempts::<(), _>(0, async |_| { panic!("Zero attempts must not execute the body") })
            .await
            .is_err()
    );
    connection
        .transaction({
            let connection = connection.clone();
            async move |_| {
                let runs = AtomicUsize::new(0);
                let nested = connection.transaction_with_attempts(3, async |tx| {
                    runs.fetch_add(1, Ordering::SeqCst);
                    assert_eq!(tx.level(), 2, "a nested transaction is a savepoint");
                    Err::<(), _>(laravel::abort_with(409, "Fail the savepoint"))
                });
                let nested = tokio::time::timeout(Duration::from_secs(5), nested)
                    .await
                    .expect("a nested retry must not wait for the pool's only connection");
                assert_eq!(nested.unwrap_err().status().as_u16(), 409);
                assert_eq!(runs.load(Ordering::SeqCst), 1, "only the outermost transaction retries");
                Ok(())
            }
        })
        .await?;
    Ok(())
}

#[tokio::test]
async fn module_helpers_run_transactions_and_listen_on_the_default_connection() -> laravel::Result<()> {
    let app = application();
    let queries = Arc::new(Mutex::new(Vec::new()));
    let records = Arc::new(Mutex::new(Vec::new()));
    app.scope({
        let queries = Arc::clone(&queries);
        let records = Arc::clone(&records);
        async move || {
            db::listen({
                let queries = Arc::clone(&queries);
                move |query| queries.lock().unwrap().push(query.sql.clone())
            });
            db::query!("CREATE TABLE records (value INTEGER)").statement().await?;

            let id = db::transaction({
                let records = Arc::clone(&records);
                async move |tx| {
                    db::query!(tx, "INSERT INTO records VALUES (11)").insert().await?;
                    record_after_commit(records, 1).await?;
                    Ok(tx.query("SELECT last_insert_rowid()").scalar::<i64>().await?.unwrap())
                }
            })
            .await?;
            assert_eq!(id, 1);
            assert_eq!(*records.lock().unwrap(), vec![1]);

            let failed = db::transaction({
                let records = Arc::clone(&records);
                async move |tx| {
                    db::query!(tx, "INSERT INTO records VALUES (29)").insert().await?;
                    record_after_commit(records, 2).await?;
                    Err::<(), _>(laravel::abort_with(409, "roll back"))
                }
            })
            .await
            .unwrap_err();
            assert_eq!(failed.to_string(), "roll back");
            assert_eq!(*records.lock().unwrap(), vec![1]);

            let attempts = Arc::new(AtomicUsize::new(0));
            db::transaction_with_attempts(3, {
                let attempts = Arc::clone(&attempts);
                async move |tx| {
                    attempts.fetch_add(1, Ordering::SeqCst);
                    db::query!(tx, "INSERT INTO records VALUES (43)").insert().await?;
                    Ok(())
                }
            })
            .await?;
            assert_eq!(attempts.load(Ordering::SeqCst), 1);

            let mut transaction = db::begin().await?;
            db::query!(transaction, "INSERT INTO records VALUES (57)")
                .insert()
                .await?;
            transaction.rollback().await?;

            let values = db::query!("SELECT value FROM records ORDER BY value")
                .select()
                .await?
                .iter()
                .map(|row| row.try_get::<i64>("value"))
                .collect::<laravel::Result<Vec<_>>>()?;
            assert_eq!(values, vec![11, 43]);

            let queries = queries.lock().unwrap();
            assert!(
                queries.contains(&"INSERT INTO records VALUES (11)".to_string()),
                "{queries:?}"
            );
            assert!(
                queries.contains(&"INSERT INTO records VALUES (57)".to_string()),
                "{queries:?}"
            );
            assert!(
                queries.contains(&"SELECT value FROM records ORDER BY value".to_string()),
                "{queries:?}"
            );
            assert!(queries.contains(&"BEGIN IMMEDIATE".to_string()), "{queries:?}");
            Ok::<_, laravel::Error>(())
        }
    })
    .await
}

#[tokio::test]
async fn default_connection_queries_return_their_errors_where_they_run() {
    let app = application();

    let (one, missing) = app
        .scope(async || {
            // A spawned task that returns nothing, as a background job often is...
            let (sender, receiver) = tokio::sync::oneshot::channel();
            laravel::task::spawn(async move {
                let one = db::query!("SELECT 1").scalar::<i64>().await;
                let _ = sender.send(one.map_err(|error| error.to_string()));
            });
            let one = receiver.await.expect("the task sends its result");

            let missing = db::manager()
                .using_connection("missing", async { db::query!("SELECT 1").select().await })
                .await
                .map(|rows| rows.len())
                .map_err(|error| error.to_string());

            (one, missing)
        })
        .await;

    assert_eq!(one, Ok(Some(1)));
    assert_eq!(missing, Err("database connection `missing` isn't defined".to_owned()));
}

#[tokio::test]
async fn after_commit_work_finishes_when_the_caller_stops_waiting_after_the_commit() -> laravel::Result<()> {
    let app = application();
    let (started, finish) = (
        Arc::new(tokio::sync::Notify::new()),
        Arc::new(tokio::sync::Notify::new()),
    );
    let (sender, receiver) = tokio::sync::oneshot::channel();

    app.scope(async || {
        db::query!("CREATE TABLE orders (id INTEGER PRIMARY KEY)")
            .statement()
            .await?;
        let transaction = db::transaction(async |tx| {
            db::query!(tx, "INSERT INTO orders (id) VALUES (42)").insert().await?;
            let (started, finish) = (Arc::clone(&started), Arc::clone(&finish));
            db::after_commit(async move || {
                started.notify_one();
                finish.notified().await;
                Ok(())
            })
            .await?;
            db::after_commit(async move || {
                let _ = sender.send(db::query!("SELECT COUNT(*) FROM orders").scalar::<i64>().await);
                Ok(())
            })
            .await
        });

        // The client disconnects while the first callback runs, which drops the handler's future...
        tokio::select! {
            result = transaction => panic!("the transaction finished before the callback was released: {result:?}"),
            () = started.notified() => {}
        }
        Ok::<_, laravel::Error>(())
    })
    .await?;
    finish.notify_one();

    let committed = tokio::time::timeout(Duration::from_secs(5), receiver)
        .await
        .expect("the remaining callbacks run after the caller stopped waiting")
        .expect("the callback sends the count");
    assert_eq!(committed?, Some(1));
    Ok(())
}

#[tokio::test]
async fn a_panicking_after_commit_callback_returns_an_after_commit_error() -> laravel::Result<()> {
    let app = application();

    let error = app
        .scope(async || {
            db::transaction(async |_| {
                db::after_commit(async || panic!("the receipt couldn't be sent")).await?;
                Ok(())
            })
            .await
        })
        .await
        .expect_err("the callback panicked");

    assert!(error.is::<db::AfterCommitError>(), "{error:?}");
    let messages: Vec<_> = error.chain().map(ToString::to_string).take(2).collect();
    assert_eq!(
        messages[0],
        "database transaction committed, but an after-commit callback failed"
    );
    assert!(messages[1].ends_with("the receipt couldn't be sent"), "{messages:?}");
    Ok(())
}

#[tokio::test]
async fn query_errors_point_at_the_query_in_application_code() -> laravel::Result<()> {
    let app = application();

    app.scope(async || {
        let query = db::query!("SELECT * FROM missing");
        let line = line!() - 1;
        let error = query.select().await.expect_err("the table is missing");
        assert!(error.is::<DatabaseError>(), "{error:?}");
        let location = error.location().expect("the error has a location");
        assert_eq!((location.file(), location.line()), (file!(), line));

        db::transaction(async |tx| {
            tx.query("CREATE TABLE notes (body TEXT)").statement().await?;

            let query = tx.query("SELECT * FROM missing");
            let line = line!() - 1;
            let error = query.select().await.expect_err("the table is missing");
            let location = error.location().expect("the error has a location");
            assert_eq!((location.file(), location.line()), (file!(), line));

            let query = db::query!("SELECT * FROM also_missing");
            let line = line!() - 1;
            let error = query.select().await.expect_err("the joined query's table is missing");
            let location = error.location().expect("the error has a location");
            assert_eq!((location.file(), location.line()), (file!(), line));
            Ok(())
        })
        .await
    })
    .await
}
