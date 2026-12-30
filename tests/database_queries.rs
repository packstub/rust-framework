use std::net::{IpAddr, Ipv4Addr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{StreamExt, TryStreamExt};
use laravel::Application;
use laravel::config::Env;
use laravel::config::database::{ConnectionConfig, Database};
use laravel::db::{
    self, AssertSqlSafe, Connection, DatabaseError, DatabaseManager, Decode, Driver, Nullable, QueryError, Row, Value,
    col,
};
use laravel::time::civil::Time;

fn connection() -> laravel::Result<Connection> {
    let mut config = ConnectionConfig::new("sqlite::memory:").initialize("PRAGMA foreign_keys = ON");
    config.max_connections = 1;
    DatabaseManager::new(&Database::default(), "/tmp").connect(config)
}

#[tokio::test]
async fn captured_queries_borrow_values_and_connections_and_expand_lists_safely() -> laravel::Result<()> {
    let connection = connection()?;
    db::query!(connection, "CREATE TABLE users (id INTEGER, email TEXT)")
        .statement()
        .await?;
    let email = String::from("é' OR 1=1 -- {untrusted}");
    let id = 17_i64;
    db::query!(connection, "INSERT INTO users VALUES ({id}, {email})")
        .insert()
        .await?;
    let other = 29_i64;
    db::query!(connection, "INSERT INTO users VALUES ({other}, 'other')")
        .insert()
        .await?;
    let ids = vec![other, id];
    let rows = db::query!(
        connection,
        "SELECT id FROM users WHERE id IN ({...ids}) AND email = {email} AND email = {email}"
    )
    .select()
    .await?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].try_get::<i64>(0)?, id);
    assert_eq!(email, "é' OR 1=1 -- {untrusted}");
    assert_eq!(ids, [29, 17]);
    let literals = db::query!(connection, "SELECT '{{literal}}', 'it''s quoted' /* {{comment}} */")
        .select_one()
        .await?
        .unwrap();
    assert_eq!(literals.try_get::<String>(0)?, "{literal}");
    assert_eq!(literals.try_get::<String>(1)?, "it's quoted");
    let ids: Vec<i64> = Vec::new();
    let error = db::query!(connection, "DELETE FROM users WHERE id NOT IN ({...ids})")
        .delete()
        .await
        .unwrap_err();
    let Some(DatabaseError::Encode(source)) = error.downcast_ref::<DatabaseError>() else {
        panic!("expected a binding error, got {error:?}");
    };
    assert!(source.to_string().contains("at least one value"));
    assert_eq!(
        connection.query("SELECT COUNT(*) FROM users").scalar::<i64>().await?,
        Some(2)
    );

    Ok(())
}

#[tokio::test]
async fn borrowed_optional_query_captures_preserve_values_and_nulls() -> laravel::Result<()> {
    let connection =
        DatabaseManager::new(&Database::default(), "/tmp").connect(ConnectionConfig::new("sqlite::memory:"))?;
    let present = Some(String::from("abigail@example.com"));
    let absent: Option<String> = None;

    for value in [&present, &absent] {
        assert_eq!(
            db::query!(connection, "SELECT {value}")
                .scalar::<Option<String>>()
                .await?,
            Some(value.clone())
        );
    }
    assert_eq!(present.as_deref(), Some("abigail@example.com"));
    Ok(())
}

#[tokio::test]
async fn captured_transaction_queries_preserve_the_transaction_and_evaluate_the_source_once() -> laravel::Result<()> {
    let connection = connection()?;
    connection
        .query("CREATE TABLE records (id INTEGER)")
        .statement()
        .await?;
    let mut calls = 0;
    let id = 41_i64;
    let query = db::query!(
        {
            calls += 1;
            &connection
        },
        "SELECT {id}"
    );
    assert_eq!(calls, 1);
    assert_eq!(query.scalar::<i64>().await?, Some(41));
    let mut transaction = connection.begin().await?;
    db::query!(transaction, "INSERT INTO records VALUES ({id})")
        .insert()
        .await?;
    let records = [(23_i64,), (7,)];
    assert_eq!(
        db::query!(transaction, "INSERT INTO records VALUES {...records(0)}")
            .insert()
            .await?
            .rows_affected(),
        2
    );
    assert_eq!(records, [(23,), (7,)]);
    let ids = [id, 13];
    assert_eq!(
        db::query!(transaction, "SELECT id FROM records WHERE id IN ({...ids})")
            .scalar::<i64>()
            .await?,
        Some(41)
    );
    transaction.rollback().await?;
    let ids = ids.as_slice();
    assert_eq!(
        db::query!(connection, "SELECT {id} IN ({...ids})")
            .scalar::<i64>()
            .await?,
        Some(1)
    );
    assert_eq!(
        db::query!(connection, "SELECT COUNT(*) FROM records")
            .scalar::<i64>()
            .await?,
        Some(0)
    );

    Ok(())
}

#[tokio::test]
async fn captured_queries_expose_driver_placeholders_and_redacted_bindings_to_guards() -> laravel::Result<()> {
    macro_rules! check_driver {
        ($url:literal, $dialect:expr, $sql:literal) => {{
            let connection = DatabaseManager::new(&Database::default(), "/tmp").connect(ConnectionConfig::new($url))?;
            let observed = Arc::new(AtomicUsize::new(0));
            connection.before_executing({
                let observed = Arc::clone(&observed);
                move |info| {
                    assert_eq!(info.driver, $dialect);
                    assert_eq!(info.sql, $sql);
                    assert_eq!(info.bindings.len(), 4);
                    assert!(info.bindings.iter().all(|binding| binding.value.is_none()));
                    observed.fetch_add(1, Ordering::SeqCst);
                    Err(laravel::abort_with(403, "guard prevented execution"))
                }
            });
            let value = 11_i64;
            let values = [17_i64, 23];
            let error = db::query!(connection, "SELECT {value} IN ({...values}), {value}")
                .select()
                .await
                .unwrap_err();
            assert_eq!(error.status().as_u16(), 403);
            assert_eq!(observed.load(Ordering::SeqCst), 1);
        }};
    }

    check_driver!("sqlite::memory:", Driver::Sqlite, "SELECT ? IN (?, ?), ?");
    #[cfg(feature = "database-postgres")]
    check_driver!(
        "postgres://localhost/unused",
        Driver::Postgres,
        "SELECT $1 IN ($2, $3), $4"
    );
    #[cfg(feature = "database-mysql")]
    check_driver!("mysql://localhost/unused", Driver::MySql, "SELECT ? IN (?, ?), ?");
    #[cfg(feature = "database-mysql")]
    check_driver!("mariadb://localhost/unused", Driver::MariaDb, "SELECT ? IN (?, ?), ?");

    Ok(())
}

#[tokio::test]
async fn scalars_and_result_groups_preserve_empty_null_and_multiple_completion_semantics() -> laravel::Result<()> {
    let connection = connection()?;
    assert_eq!(
        connection.query("SELECT ?").bind(37_i64).scalar::<i64>().await?,
        Some(37)
    );
    assert_eq!(
        connection.query("SELECT NULL").scalar::<Option<i64>>().await?,
        Some(None)
    );
    assert_eq!(connection.query("SELECT 1 WHERE 0").scalar::<i64>().await?, None);
    assert!(connection.query("SELECT 1, 2").scalar::<i64>().await.is_err());
    let sets = connection
        .query("SELECT 7; SELECT 11 WHERE 0; SELECT 19")
        .select_result_sets()
        .await?;
    assert_eq!(sets.len(), 3);
    assert_eq!(sets[0].rows[0].try_get::<i64>(0)?, 7);
    assert!(sets[1].rows.is_empty());
    assert_eq!(sets[2].rows[0].try_get::<i64>(0)?, 19);
    assert_eq!(connection.driver_name(), "SQLite");
    assert!(!connection.server_version().await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn query_errors_preserve_native_classification_and_binding_privacy() -> laravel::Result<()> {
    let connection = connection()?;
    connection
        .query("CREATE TABLE users (id INTEGER UNIQUE, password TEXT)")
        .statement()
        .await?;
    connection
        .query("INSERT INTO users VALUES (?, ?)")
        .bind(4)
        .bind("secret-password")
        .insert()
        .await?;
    let error = connection
        .query("INSERT INTO users VALUES (?, ?)")
        .bind(4)
        .bind("secret-password")
        .insert()
        .await
        .expect_err("duplicate key fails");
    assert!(error.is::<DatabaseError>());
    assert!(db::is_unique_violation(&error));
    assert!(!db::is_foreign_key_violation(&error));
    assert!(!db::is_check_violation(&error));
    assert!(!db::is_lost_connection(&error));

    connection
        .query("CREATE TABLE posts (user_id INTEGER REFERENCES users(id), rating INTEGER CHECK (rating > 0))")
        .statement()
        .await?;
    let fk_error = connection
        .query("INSERT INTO posts VALUES (?, ?)")
        .bind(999)
        .bind(5)
        .insert()
        .await
        .expect_err("missing parent row fails");
    assert!(db::is_foreign_key_violation(&fk_error));
    assert!(!db::is_unique_violation(&fk_error));
    assert!(!db::is_check_violation(&fk_error));

    let check_error = connection
        .query("INSERT INTO posts VALUES (?, ?)")
        .bind(4)
        .bind(0)
        .insert()
        .await
        .expect_err("zero rating fails check constraint");
    assert!(db::is_check_violation(&check_error));
    assert!(!db::is_foreign_key_violation(&check_error));
    assert!(!db::is_unique_violation(&check_error));
    assert_eq!(
        error.to_string(),
        "UNIQUE constraint failed: users.id (Connection: on-demand, Driver: SQLite, SQL: INSERT INTO users VALUES (?, ?))"
    );
    assert_eq!(error.type_name(), std::any::type_name::<laravel::db::DatabaseError>());
    let info = &error
        .downcast_ref::<QueryError>()
        .expect("query context remains inspectable")
        .query;
    assert_eq!(info.connection, "on-demand");
    assert_eq!(info.bindings.len(), 2);
    assert!(info.bindings.iter().all(|binding| binding.value.is_none()));
    assert!(!format!("{info:?}").contains("secret-password"));
    connection.listen(|info| {
        assert_eq!(info.bindings[0].value.as_deref(), Some("13"));
    });
    connection.query("SELECT ?").bind_visible(13_i64).select().await?;
    Ok(())
}

#[tokio::test]
async fn query_listeners_and_guards_preserve_context_and_reject_queries() -> laravel::Result<()> {
    let connection = connection()?;
    let app = Application::configure().replace_env(Env::default()).create();
    let calls = Arc::new(AtomicUsize::new(0));
    connection.listen({
        let calls = Arc::clone(&calls);
        move |_| {
            assert!(laravel::context::Context::current().is_some());
            calls.fetch_add(1, Ordering::SeqCst);
        }
    });
    app.scope(async || {
        connection.query("SELECT 1").select().await?;
        connection.query("SELECT 2").select().await?;
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        Ok::<_, laravel::Error>(())
    })
    .await?;
    app.scope(async || {
        connection.query("SELECT 4").select().await?;
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        Ok::<_, laravel::Error>(())
    })
    .await?;
    connection.before_executing(|info| {
        if info.sql == "SELECT 999" {
            Err(laravel::abort_with(403, "query forbidden"))
        } else {
            Ok(())
        }
    });
    app.scope(async || {
        assert!(connection.query("SELECT 999").select().await.is_err());
    })
    .await;
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    Ok(())
}

#[tokio::test]
async fn each_streams_sequentially_stops_on_errors_and_releases_its_connection() -> laravel::Result<()> {
    let connection = connection()?;
    let values = Arc::new(Mutex::new(Vec::new()));
    connection
        .query("SELECT ? AS value UNION ALL SELECT 31 UNION ALL SELECT 43 ORDER BY value")
        .bind(17_i64)
        .each(|row| {
            let values = Arc::clone(&values);
            async move {
                tokio::task::yield_now().await;
                values.lock().unwrap().push(row.try_get::<i64>(0)?);
                Ok(())
            }
        })
        .await?;
    assert_eq!(*values.lock().unwrap(), [17, 31, 43]);

    values.lock().unwrap().clear();
    let error = connection
        .query("SELECT 17 AS value UNION ALL SELECT 31 UNION ALL SELECT 43 ORDER BY value")
        .each(|row| {
            let values = Arc::clone(&values);
            async move {
                let value = row.try_get::<i64>(0)?;
                values.lock().unwrap().push(value);
                if value == 31 {
                    return Err(laravel::abort_with(403, "callback rejected row"));
                }
                Ok(())
            }
        })
        .await
        .expect_err("callback failure stops iteration");
    assert_eq!(error.to_string(), "callback rejected row");
    assert_eq!(*values.lock().unwrap(), [17, 31]);

    values.lock().unwrap().clear();
    let error = connection
        .query("SELECT 23 UNION ALL SELECT abs(-9223372036854775808)")
        .each(|row| {
            let values = Arc::clone(&values);
            async move {
                values.lock().unwrap().push(row.try_get::<i64>(0)?);
                Ok(())
            }
        })
        .await
        .expect_err("query failure is propagated after the preceding row");
    assert!(error.is::<DatabaseError>());
    assert_eq!(*values.lock().unwrap(), [23]);

    connection
        .query("SELECT 1 WHERE 0")
        .each(|_| async { Err(laravel::abort_with(500, "an empty query must not invoke the callback")) })
        .await?;

    let mut transaction = connection.begin().await?;
    let mut rows = 0;
    tokio::time::timeout(
        Duration::from_secs(1),
        transaction.query("SELECT 71").each(|row| {
            rows += 1;
            async move {
                assert_eq!(row.try_get::<i64>(0)?, 71);
                Ok(())
            }
        }),
    )
    .await
    .expect("transaction iteration must borrow its connection rather than acquire another")?;
    assert_eq!(rows, 1);
    assert_eq!(transaction.query("SELECT 73").scalar::<i64>().await?, Some(73));
    transaction.rollback().await?;

    let started = tokio::sync::Notify::new();
    let mut running = Box::pin(connection.query("SELECT 1").each(|_| {
        started.notify_one();
        std::future::pending::<laravel::Result<()>>()
    }));
    tokio::select! {
        _ = started.notified() => {}
        result = &mut running => panic!("iteration ended before cancellation: {result:?}"),
    }
    drop(running);
    let value = tokio::time::timeout(Duration::from_secs(1), connection.query("SELECT 59").scalar::<i64>())
        .await
        .expect("completion, error and cancellation must release the sole pool connection")?;
    assert_eq!(value, Some(59));
    Ok(())
}

#[tokio::test]
async fn cursors_restore_context_and_release_leases_on_drop_and_error() -> laravel::Result<()> {
    let connection = connection()?;
    let app = Application::configure().replace_env(Env::default()).create();
    connection.before_executing(|_| {
        assert!(laravel::context::Context::current().is_some());
        Ok(())
    });
    let mut cursor = app
        .scope(async || connection.query("SELECT ? UNION ALL SELECT 31").bind(17_i64).cursor())
        .await;
    assert!(laravel::context::Context::current().is_none());
    assert_eq!(cursor.try_next().await?.unwrap().try_get::<i64>(0)?, 17);
    drop(cursor);
    app.scope(async || {
        let mut broken = connection.query("SELECT missing_column").cursor();
        let error = broken.try_next().await.expect_err("bad query fails");
        assert!(error.is::<DatabaseError>());
        assert!(broken.try_next().await?.is_none());
        assert_eq!(connection.query("SELECT 41").scalar::<i64>().await?, Some(41));
        Ok::<_, laravel::Error>(())
    })
    .await?;
    Ok(())
}

#[tokio::test]
async fn escaped_literals_round_trip_and_reject_values_sql_cannot_represent() -> laravel::Result<()> {
    let connection = connection()?;
    assert_literal_round_trips(&connection).await?;
    assert_eq!(connection.escape(None::<i64>)?.as_str(), "NULL");
    for literal in [connection.escape(-7_i64)?, connection.escape(-7.0_f64)?] {
        let sql = format!("SELECT CAST(10-{} AS INTEGER)", literal.as_str());
        assert_eq!(
            connection.query(AssertSqlSafe(sql)).scalar::<i64>().await?,
            Some(17),
            "a negative literal after a minus must not start a comment: {}",
            literal.as_str()
        );
    }
    assert!(connection.escape(f64::NAN).is_err());
    assert!(connection.escape("contains\0nul").is_err());
    Ok(())
}

async fn assert_literal_round_trips(connection: &Connection) -> laravel::Result<()> {
    let text = "O'Reilly\\雪'); SELECT 999; --";
    let literal = connection.escape(text)?;
    assert_eq!(
        connection
            .query(AssertSqlSafe(format!("SELECT {}", literal.as_str())))
            .scalar::<String>()
            .await?,
        Some(text.into())
    );

    let bytes = vec![0, 39, 92, 255];
    let literal = connection.escape(bytes.clone())?;
    assert_eq!(
        connection
            .query(AssertSqlSafe(format!("SELECT {}", literal.as_str())))
            .scalar::<Vec<u8>>()
            .await?,
        Some(bytes)
    );
    Ok(())
}

fn notice(
    log: &Arc<Mutex<Vec<&'static str>>>,
    label: &'static str,
) -> impl FnOnce() -> futures_util::future::BoxFuture<'static, laravel::Result<()>> + Send + 'static {
    let log = Arc::clone(log);
    move || {
        Box::pin(async move {
            log.lock().unwrap().push(label);
            Ok(())
        })
    }
}

#[tokio::test]
async fn before_transaction_guards_observe_physical_depth_and_can_prevent_begin() -> laravel::Result<()> {
    let connection = connection()?;
    let levels = Arc::new(Mutex::new(Vec::new()));
    connection.before_starting_transaction({
        let levels = Arc::clone(&levels);
        move |name, level| {
            assert_eq!(name, "on-demand");
            levels.lock().unwrap().push(level);
            Ok(())
        }
    });
    let mut root = connection.begin().await?;
    assert_eq!(root.level(), 1);
    let child = root.begin().await?;
    assert_eq!(child.level(), 2);
    child.rollback().await?;
    root.commit().await?;
    assert_eq!(*levels.lock().unwrap(), [0, 1]);
    connection.before_starting_transaction(|_, _| Err(laravel::abort_with(403, "begin forbidden")));
    assert!(connection.begin().await.is_err());
    assert_eq!(connection.query("SELECT 5").scalar::<i64>().await?, Some(5));
    Ok(())
}

#[tokio::test]
async fn locked_table_errors_retry_the_root_and_run_only_the_final_attempt_callbacks() -> laravel::Result<()> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("locked.sqlite");
    let config = ConnectionConfig::new(format!(
        "sqlite://{}?mode=rwc&cache=shared&busy_timeout=0",
        path.display()
    ));
    let manager = DatabaseManager::new(&Database::default(), "/tmp");
    let connection = manager.connect(config)?;
    connection
        .query("CREATE TABLE records (value INTEGER); INSERT INTO records VALUES (0)")
        .unprepared()
        .await?;
    let reader_connection = manager.connect(ConnectionConfig::new(format!(
        "sqlite://{}?mode=ro&cache=shared&busy_timeout=0",
        path.display()
    )))?;
    let reader = Mutex::new(Some(reader_connection.begin().await?));
    let log = Arc::new(Mutex::new(Vec::new()));
    let attempts = AtomicUsize::new(0);
    connection
        .transaction_with_attempts(3, async |tx| {
            attempts.fetch_add(1, Ordering::SeqCst);
            let mut reader = reader.lock().unwrap().take();
            let label = if reader.is_some() {
                "failed-attempt"
            } else {
                "final-attempt"
            };
            db::after_commit(notice(&log, label)).await?;
            if let Some(reader) = &mut reader {
                reader.query("SELECT value FROM records").scalar::<i64>().await?;
            }
            let result = tx.query("UPDATE records SET value = value + 11").update().await;
            if let Some(reader) = reader {
                let error = result
                    .as_ref()
                    .expect_err("shared-cache table read lock prevents the write");
                let code = error
                    .downcast_ref::<DatabaseError>()
                    .unwrap()
                    .as_server_error()
                    .unwrap()
                    .code
                    .as_deref()
                    .unwrap();
                assert_eq!(code.parse::<u32>().unwrap() & 0xff, 6);
                reader.rollback().await?;
            }
            result.map(|_| ())
        })
        .await?;
    assert_eq!(attempts.into_inner(), 2);
    assert_eq!(*log.lock().unwrap(), ["final-attempt"]);
    assert_eq!(
        connection.query("SELECT value FROM records").scalar::<i64>().await?,
        Some(11)
    );
    reader_connection.close().await;
    connection.close().await;
    Ok(())
}

#[cfg(feature = "database-postgres")]
use super::postgres_proxy;

#[cfg(feature = "database-postgres")]
#[tokio::test]
#[ignore = "requires LARAVEL_TEST_POSTGRES_URL pointing to a disposable database"]
async fn canceled_savepoint_finish_invalidates_the_parent_and_never_drains_callbacks() -> laravel::Result<()> {
    let url = std::env::var("LARAVEL_TEST_POSTGRES_URL")?;
    let proxy = postgres_proxy::PostgresProxy::new(&url).await?;
    let mut config = ConnectionConfig::new(proxy.url.clone());
    config.max_connections = 1;
    let connection = DatabaseManager::new(&Database::default(), "/tmp").connect(config)?;
    connection
        .query(
            "DROP TABLE IF EXISTS laravel_canceled_finish;
        CREATE TABLE laravel_canceled_finish (value INTEGER)",
        )
        .unprepared()
        .await?;
    let log = Arc::new(Mutex::new(Vec::new()));
    for (commit, rollback_parent) in [(true, false), (false, false), (true, true), (false, true)] {
        let mut parent = connection.begin().await?;
        parent.after_commit(notice(&log, "commit")).await?;
        parent
            .query("INSERT INTO laravel_canceled_finish VALUES (7)")
            .insert()
            .await?;
        let child = parent.begin().await?;
        proxy.pause_next.store(true, Ordering::Release);
        let mut finish = Box::pin(async move {
            if commit {
                child.commit().await
            } else {
                child.rollback().await
            }
        });
        tokio::select! {
            result = &mut finish => panic!("lifecycle acknowledgment should be paused: {result:?}"),
            result = tokio::time::timeout(Duration::from_secs(5), proxy.started.notified()) => result.unwrap(),
        }
        drop(finish);
        proxy.release.notify_one();
        if rollback_parent {
            parent.rollback().await?;
        } else {
            let error = parent.commit().await.unwrap_err();
            assert!(
                !error.is::<DatabaseError>(),
                "unusable parents reject work before issuing SQL"
            );
        }
    }
    assert!(log.lock().unwrap().is_empty());
    assert_eq!(
        connection
            .query("SELECT COUNT(*) FROM laravel_canceled_finish")
            .scalar::<i64>()
            .await?,
        Some(0)
    );
    connection
        .query("DROP TABLE laravel_canceled_finish")
        .unprepared()
        .await?;
    connection.close().await;
    Ok(())
}

#[test]
fn observers_can_reenter_hook_registration_without_holding_framework_locks() -> laravel::Result<()> {
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let result = runtime.block_on(async {
            let connection = Arc::new(connection()?);
            let weak = Arc::downgrade(&connection);
            connection.listen(move |_| {
                let connection = weak.upgrade().unwrap();
                connection.before_executing(|_| Ok(()));
            });
            connection.query("SELECT 1").select().await?;
            Ok(())
        });
        sender.send(result).unwrap();
    });
    receiver
        .recv_timeout(Duration::from_secs(5))
        .expect("query observers must not deadlock")
}

#[cfg(feature = "database-postgres")]
#[tokio::test]
#[ignore = "requires LARAVEL_TEST_POSTGRES_URL pointing to a disposable database"]
async fn postgres_retries_pooled_queries_once_and_preserves_session_settings() -> laravel::Result<()> {
    let mut config = ConnectionConfig::new(std::env::var("LARAVEL_TEST_POSTGRES_URL")?)
        .initialize("SET standard_conforming_strings = off")
        .initialize("SET TIME ZONE 'Asia/Tokyo'");
    config.max_connections = 1;
    let connection = DatabaseManager::new(&Database::default(), "/tmp").connect(config)?;
    connection
        .query(
            "DROP SEQUENCE IF EXISTS laravel_disconnect_sequence CASCADE;
        CREATE SEQUENCE laravel_disconnect_sequence;
        DROP TABLE IF EXISTS laravel_retried;
        CREATE TABLE laravel_retried (attempt bigint);
        CREATE OR REPLACE FUNCTION laravel_disconnect_once() RETURNS bigint LANGUAGE plpgsql AS $$
        DECLARE attempt bigint; BEGIN attempt := nextval('laravel_disconnect_sequence');
        IF attempt = 1 THEN PERFORM pg_terminate_backend(pg_backend_pid()); END IF;
        RETURN attempt; END $$",
        )
        .unprepared()
        .await?;
    connection
        .query("INSERT INTO laravel_retried VALUES (laravel_disconnect_once())")
        .insert()
        .await?;
    assert_eq!(
        connection
            .query("SELECT attempt FROM laravel_retried")
            .scalar::<i64>()
            .await?,
        Some(2)
    );
    connection
        .query("ALTER SEQUENCE laravel_disconnect_sequence RESTART WITH 1")
        .statement()
        .await?;
    assert_eq!(
        connection
            .query("SELECT laravel_disconnect_once() + $1")
            .bind(7_i64)
            .scalar::<i64>()
            .await?,
        Some(9)
    );
    // The sequence survives a disconnect, so a third attempt would succeed.
    let error = connection
        .query("SELECT pg_terminate_backend(pg_backend_pid()) WHERE nextval('laravel_disconnect_sequence') < 5")
        .select()
        .await
        .unwrap_err();
    assert!(db::is_lost_connection(&error));
    assert_eq!(
        connection
            .query("SELECT last_value FROM laravel_disconnect_sequence")
            .scalar::<i64>()
            .await?,
        Some(4)
    );
    assert_eq!(
        connection.query("SHOW TimeZone").scalar::<String>().await?.as_deref(),
        Some("Asia/Tokyo")
    );
    assert_literal_round_trips(&connection).await?;

    connection
        .query("ALTER SEQUENCE laravel_disconnect_sequence RESTART WITH 1")
        .statement()
        .await?;
    let mut cursor = connection.query("SELECT laravel_disconnect_once()").cursor();
    assert!(cursor.try_next().await.is_err());
    assert!(cursor.try_next().await?.is_none());
    drop(cursor);
    assert_eq!(
        connection
            .query("SELECT last_value FROM laravel_disconnect_sequence")
            .scalar::<i64>()
            .await?,
        Some(1)
    );
    connection
        .query("ALTER SEQUENCE laravel_disconnect_sequence RESTART WITH 1")
        .statement()
        .await?;
    let mut tx = connection.begin().await?;
    assert!(tx.query("SELECT laravel_disconnect_once()").select().await.is_err());
    tx.rollback().await?;
    assert_eq!(
        connection
            .query("SELECT last_value FROM laravel_disconnect_sequence")
            .scalar::<i64>()
            .await?,
        Some(1)
    );
    connection
        .query("DROP TABLE laravel_retried; DROP FUNCTION laravel_disconnect_once(); DROP SEQUENCE laravel_disconnect_sequence")
        .unprepared()
        .await?;
    connection.close().await;
    Ok(())
}

#[cfg(feature = "database-mysql")]
#[tokio::test]
#[ignore = "requires LARAVEL_TEST_MYSQL_URL pointing to a disposable database"]
async fn mysql_stored_procedures_preserve_all_groups_and_literals_ignore_sql_mode() -> laravel::Result<()> {
    let config = ConnectionConfig::new(std::env::var("LARAVEL_TEST_MYSQL_URL")?)
        .initialize("SET SESSION sql_mode = 'NO_BACKSLASH_ESCAPES'")
        .initialize("SET time_zone = '+09:00'");
    let connection = DatabaseManager::new(&Database::default(), "/tmp").connect(config)?;
    connection
        .query(
            "DROP PROCEDURE IF EXISTS laravel_result_groups;
        CREATE PROCEDURE laravel_result_groups(IN value INTEGER) BEGIN
        SELECT value AS result; SELECT value + 3 AS result; END",
        )
        .unprepared()
        .await?;
    let sets = connection
        .query("CALL laravel_result_groups(?)")
        .bind(8_i32)
        .use_write_connection()
        .select_result_sets()
        .await?;
    assert_eq!(sets.len(), 3);
    assert_eq!(sets[0].rows[0].try_get::<i32>(0)?, 8);
    assert_eq!(sets[1].rows[0].try_get::<i32>(0)?, 11);
    assert!(sets[2].rows.is_empty());
    assert_eq!(
        connection
            .query("SELECT @@session.time_zone")
            .scalar::<String>()
            .await?
            .as_deref(),
        Some("+09:00")
    );
    assert_literal_round_trips(&connection).await?;

    connection
        .query(
            "DROP TABLE IF EXISTS laravel_collated;
        CREATE TABLE laravel_collated (name VARCHAR(255) COLLATE utf8mb4_unicode_ci);
        INSERT INTO laravel_collated VALUES ('Taylor')",
        )
        .unprepared()
        .await?;
    let literal = connection.escape("taylor")?;
    assert_eq!(
        connection
            .query(AssertSqlSafe(format!(
                "SELECT name FROM laravel_collated WHERE name = {}",
                literal.as_str()
            )))
            .scalar::<String>()
            .await?
            .as_deref(),
        Some("Taylor"),
        "text literals take the column's collation"
    );
    connection
        .query("DROP PROCEDURE laravel_result_groups; DROP TABLE laravel_collated")
        .unprepared()
        .await?;
    connection.close().await;
    Ok(())
}

#[cfg(feature = "database-postgres")]
#[tokio::test]
#[ignore = "requires LARAVEL_TEST_POSTGRES_URL pointing to a disposable database"]
async fn postgres_replaces_connections_to_a_read_only_or_unavailable_server() -> laravel::Result<()> {
    let url = std::env::var("LARAVEL_TEST_POSTGRES_URL")?;
    let manager = DatabaseManager::new(&Database::default(), "/tmp");
    let mut config = ConnectionConfig::new(url.clone());
    config.max_connections = 1;
    let connection = manager.connect(config)?;
    let backend = async || connection.query("SELECT pg_backend_pid()").scalar::<i32>().await;

    let first = backend().await?;
    let error = connection.query("SELECT 1 / 0").scalar::<i32>().await.unwrap_err();
    assert!(!db::is_lost_connection(&error));
    assert_eq!(backend().await?, first, "an ordinary error keeps the connection");

    let error = connection
        .query("DO $$ BEGIN RAISE EXCEPTION 'no primary available for branch'; END $$")
        .statement()
        .await
        .unwrap_err();
    assert!(db::is_lost_connection(&error), "{error}");
    assert_ne!(
        backend().await?,
        first,
        "PlanetScale's lost primary replaces the connection"
    );
    connection.close().await;

    let read_only = manager.connect(ConnectionConfig::new(url).initialize("SET default_transaction_read_only = on"))?;
    let error = read_only
        .query("CREATE TEMPORARY TABLE laravel_read_only (id integer)")
        .statement()
        .await
        .unwrap_err();
    assert!(
        db::is_lost_connection(&error),
        "a read-only server is a lost primary: {error}"
    );
    read_only.close().await;
    Ok(())
}

#[cfg(feature = "database-postgres")]
#[tokio::test]
#[ignore = "requires LARAVEL_TEST_POSTGRES_URL pointing to a disposable database"]
async fn postgres_queries_waiting_for_a_connection_survive_another_querys_lost_connection() -> laravel::Result<()> {
    let manager = DatabaseManager::new(&Database::default(), "/tmp");
    let mut config = ConnectionConfig::new(std::env::var("LARAVEL_TEST_POSTGRES_URL")?);
    config.max_connections = 1;
    let connection = manager.connect(config)?;

    let lost = connection
        .query("DO $$ BEGIN PERFORM pg_sleep(0.3); RAISE EXCEPTION 'no primary available for branch'; END $$")
        .statement();
    let waiting = async {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        connection.query("SELECT 1").scalar::<i32>().await
    };
    let (lost, waiting) = tokio::join!(lost, waiting);

    assert!(db::is_lost_connection(&lost.unwrap_err()));
    assert_eq!(waiting?, Some(1), "the waiting query runs on a fresh connection");
    connection.close().await;
    Ok(())
}

#[cfg(feature = "database-postgres")]
#[tokio::test]
#[ignore = "requires LARAVEL_TEST_POSTGRES_URL pointing to a disposable database"]
async fn postgres_reports_the_idle_timeout_that_ended_a_transaction() -> laravel::Result<()> {
    let mut config = ConnectionConfig::new(std::env::var("LARAVEL_TEST_POSTGRES_URL")?);
    config.max_connections = 1;
    let connection = DatabaseManager::new(&Database::default(), "/tmp").connect(config)?;

    let error = connection
        .transaction(async |tx| {
            tx.query("SET LOCAL idle_in_transaction_session_timeout = '50ms'")
                .statement()
                .await?;
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            tx.query("SELECT 1").select().await?;
            Ok(())
        })
        .await
        .unwrap_err();

    assert!(db::is_lost_connection(&error), "{error:?}");
    assert!(
        format!("{error:#}").contains("idle-in-transaction timeout"),
        "the error names the server's reason, not the rollback's broken socket: {error:#}"
    );
    assert_eq!(connection.query("SELECT 1").scalar::<i32>().await?, Some(1));
    connection.close().await;
    Ok(())
}

#[cfg(feature = "database-mysql")]
#[tokio::test]
#[ignore = "requires LARAVEL_TEST_MYSQL_URL pointing to a disposable database"]
async fn mysql_treats_a_read_only_or_unavailable_server_as_a_lost_connection() -> laravel::Result<()> {
    let connection = DatabaseManager::new(&Database::default(), "/tmp")
        .connect(ConnectionConfig::new(std::env::var("LARAVEL_TEST_MYSQL_URL")?))?;
    let signal = async |number: u16, message: &str| {
        connection
            .query(AssertSqlSafe(format!(
                "SIGNAL SQLSTATE 'HY000' SET MYSQL_ERRNO = {number}, MESSAGE_TEXT = '{message}'"
            )))
            .unprepared()
            .await
            .unwrap_err()
    };

    let demoted = signal(
        1290,
        "The MySQL server is running with the --super-read-only option so it cannot execute this statement",
    )
    .await;
    assert!(db::is_lost_connection(&demoted), "{demoted:?}");
    let vitess = signal(1105, "target: shop.-80.primary: no healthy tablet available").await;
    assert!(db::is_lost_connection(&vitess), "{vitess}");
    let secure_file = signal(
        1290,
        "The MySQL server is running with the --secure-file-priv option so it cannot execute this statement",
    )
    .await;
    assert!(!db::is_lost_connection(&secure_file), "{secure_file}");
    connection.close().await;
    Ok(())
}

#[cfg(feature = "database-mysql")]
#[tokio::test]
#[ignore = "requires LARAVEL_TEST_MYSQL_URL pointing to a disposable database"]
async fn mysql_retries_a_query_on_a_closed_pooled_connection() -> laravel::Result<()> {
    let manager = DatabaseManager::new(&Database::default(), "/tmp");
    let url = std::env::var("LARAVEL_TEST_MYSQL_URL")?;
    let connection = manager.connect(ConnectionConfig::new(url.clone()))?;
    let admin = manager.connect(ConnectionConfig::new(url))?;
    let id = connection
        .query("SELECT CONNECTION_ID()")
        .scalar::<u64>()
        .await?
        .unwrap();
    admin
        .query(AssertSqlSafe(format!("KILL CONNECTION {id}")))
        .unprepared()
        .await?;
    let next = connection
        .query("SELECT CONNECTION_ID()")
        .scalar::<u64>()
        .await?
        .unwrap();
    assert_ne!(next, id);
    Ok(())
}

#[cfg(feature = "database-mysql")]
#[tokio::test]
#[ignore = "requires LARAVEL_TEST_MYSQL_URL pointing to a disposable database"]
async fn mysql_pings_a_reused_connection_only_after_a_second_idle() -> laravel::Result<()> {
    let mut config = ConnectionConfig::new(std::env::var("LARAVEL_TEST_MYSQL_URL")?);
    config.max_connections = 1;
    let connection = DatabaseManager::new(&Database::default(), "/tmp").connect(config)?;
    // MySQL counts the pings each connection receives in `Com_admin_commands`...
    let pings = async || -> laravel::Result<u64> {
        let row = connection
            .query("SHOW SESSION STATUS LIKE 'Com_admin_commands'")
            .select_one()
            .await?
            .expect("MySQL reports the counter");
        Ok(row.try_get::<String>(1)?.parse().expect("the counter is a number"))
    };

    let before = pings().await?;
    let before_id = connection.query("SELECT CONNECTION_ID()").scalar::<u64>().await?;
    connection
        .transaction(async |tx| {
            tx.query("SELECT 1").scalar::<i64>().await?;
            Ok(())
        })
        .await?;
    let after = pings().await?;
    assert_eq!(
        after - before,
        0,
        "queries and committed transactions reuse the connection as is"
    );
    assert_eq!(
        connection.query("SELECT CONNECTION_ID()").scalar::<u64>().await?,
        before_id
    );

    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert_eq!(pings().await?, after + 1);

    // Dropping an uncommitted root transaction closes that connection and opens a fresh one...
    drop(connection.begin().await?);
    let after_drop_id = connection.query("SELECT CONNECTION_ID()").scalar::<u64>().await?;
    assert_ne!(after_drop_id, before_id);
    connection.close().await;
    Ok(())
}

#[cfg(feature = "database-mysql")]
#[tokio::test]
#[ignore = "requires LARAVEL_TEST_MYSQL_URL pointing to a disposable database"]
async fn mysql_does_not_reuse_a_connection_whose_query_was_cancelled() -> laravel::Result<()> {
    let mut config = ConnectionConfig::new(std::env::var("LARAVEL_TEST_MYSQL_URL")?);
    config.max_connections = 1;
    let connection = DatabaseManager::new(&Database::default(), "/tmp").connect(config)?;
    assert_eq!(connection.query("SELECT 1").scalar::<i64>().await?, Some(1));

    for attempt in 0..20_i64 {
        // Polled once, the query sends its prepare and stops before reading the response, which MySQL's...
        // driver doesn't track, so a connection reused as is would read it as the next query's reply...
        tokio::select! {
            biased;
            _ = connection
                .query(AssertSqlSafe(format!("SELECT ? AS a, 'b' AS b, 'c' AS c, {attempt} AS d")))
                .bind(attempt)
                .select() => {}
            () = std::future::ready(()) => {}
        }

        assert_eq!(
            connection.query("SELECT ?").bind(attempt).scalar::<i64>().await?,
            Some(attempt)
        );
    }
    connection.close().await;
    Ok(())
}

#[cfg(feature = "database-postgres")]
#[tokio::test]
#[ignore = "requires LARAVEL_TEST_POSTGRES_URL pointing to a disposable database"]
async fn postgres_statement_cache_handles_plan_cache_mode_mixed_types_and_schema_changes() -> laravel::Result<()> {
    let url = std::env::var("LARAVEL_TEST_POSTGRES_URL")?;
    let mut config = ConnectionConfig::new(url.clone());
    config.max_connections = 1;
    let connection = DatabaseManager::new(&Database::default(), "/tmp").connect(config)?;

    assert_eq!(
        connection
            .query("SHOW plan_cache_mode")
            .scalar::<String>()
            .await?
            .as_deref(),
        Some("auto")
    );

    let custom = DatabaseManager::new(&Database::default(), "/tmp")
        .connect(ConnectionConfig::new(url.clone()).initialize("SET plan_cache_mode = 'force_custom_plan'"))?;
    assert_eq!(
        custom
            .query("SHOW plan_cache_mode")
            .scalar::<String>()
            .await?
            .as_deref(),
        Some("force_custom_plan")
    );
    custom.close().await;

    // `statement_cache_capacity=0` uses unnamed statements for PgBouncer transaction pooling.
    let separator = if url.contains('?') { '&' } else { '?' };
    let mut uncached_cfg = ConnectionConfig::new(format!("{url}{separator}statement_cache_capacity=0"));
    uncached_cfg.max_connections = 1;
    let uncached = DatabaseManager::new(&Database::default(), "/tmp").connect(uncached_cfg)?;
    assert_eq!(uncached.query("SELECT $1").bind(7_i64).scalar::<i64>().await?, Some(7));
    assert_eq!(
        uncached
            .query("SELECT $1")
            .bind("hi")
            .scalar::<String>()
            .await?
            .as_deref(),
        Some("hi")
    );
    assert_eq!(
        uncached
            .query("SELECT count(*) FROM pg_prepared_statements")
            .scalar::<i64>()
            .await?,
        Some(0)
    );
    uncached.close().await;

    // Same SQL executed with different bound Rust types must not collide in the statement cache.
    assert_eq!(
        connection.query("SELECT $1").bind(42_i64).scalar::<i64>().await?,
        Some(42)
    );
    assert_eq!(
        connection
            .query("SELECT $1")
            .bind("hello")
            .scalar::<String>()
            .await?
            .as_deref(),
        Some("hello")
    );
    assert_eq!(
        connection.query("SELECT $1").bind(true).scalar::<bool>().await?,
        Some(true)
    );

    // Cached `SELECT *` survives `ALTER TABLE ADD COLUMN` (`0A000` RevalidateCachedQuery retry).
    connection
        .query("DROP TABLE IF EXISTS laravel_pg_cache_alter; CREATE TABLE laravel_pg_cache_alter (id INT PRIMARY KEY)")
        .unprepared()
        .await?;
    connection
        .query("INSERT INTO laravel_pg_cache_alter (id) VALUES (1)")
        .insert()
        .await?;
    let before = connection
        .query("SELECT * FROM laravel_pg_cache_alter")
        .select_one()
        .await?
        .unwrap();
    assert_eq!(before.try_get::<i32>("id")?, 1);

    connection
        .query("ALTER TABLE laravel_pg_cache_alter ADD COLUMN label TEXT NOT NULL DEFAULT 'added'")
        .statement()
        .await?;
    let after = connection
        .query("SELECT * FROM laravel_pg_cache_alter")
        .select_one()
        .await?
        .unwrap();
    assert_eq!(after.try_get::<i32>("id")?, 1);
    assert_eq!(after.try_get::<String>("label")?, "added");

    connection
        .query("DROP TABLE laravel_pg_cache_alter")
        .statement()
        .await?;
    connection.close().await;
    Ok(())
}

#[cfg(feature = "database-postgres")]
#[tokio::test]
#[ignore = "requires LARAVEL_TEST_POSTGRES_URL pointing to a disposable database"]
async fn postgres_expands_wildcards_without_named_statements_when_the_cache_is_off() -> laravel::Result<()> {
    let url = std::env::var("LARAVEL_TEST_POSTGRES_URL")?;
    let separator = if url.contains('?') { '&' } else { '?' };
    let mut config = ConnectionConfig::new(format!("{url}{separator}statement_cache_capacity=0"));
    config.max_connections = 1;
    let connection = DatabaseManager::new(&Database::default(), "/tmp").connect(config)?;
    // Take the names the driver would use, as another client of the pooler might have.
    connection
        .query(
            "DO $$ BEGIN
                 FOR i IN 0..20000 LOOP EXECUTE format('PREPARE s%s AS SELECT 1', i); END LOOP;
             END $$;
             CREATE TEMPORARY TABLE wildcard_authors (id BIGINT, name TEXT);
             CREATE TEMPORARY TABLE wildcard_books (id BIGINT, author_id BIGINT, title TEXT);
             INSERT INTO wildcard_authors VALUES (1, 'Ann'), (2, 'Bea'), (3, 'Cat');
             INSERT INTO wildcard_books VALUES (1, 1, 'Go'), (2, 2, 'Rust'), (3, 3, 'Rust'), (4, 3, 'Rust')",
        )
        .unprepared()
        .await?;

    let title = "Rust";
    let authors = || {
        connection.table("wildcard_authors as a").join(
            "wildcard_books as b",
            col("b.author_id").eq(col("a.id")) & col("b.title").eq(title),
        )
    };
    let wildcard = || authors().select(["a.*"]).distinct();
    let pages: Vec<Vec<(i64, String)>> = wildcard().chunk_by_id(1, "a.id").try_collect().await?;
    assert_eq!(pages, [[(2, "Bea".to_owned())], [(3, "Cat".to_owned())]]);
    assert_eq!(wildcard().count().await?, 2);
    assert_eq!(db::union_all([wildcard(), wildcard()]).count().await?, 4);

    let prefix = "by ";
    let named = authors().select((db::raw!("{prefix} || a.name, b.title"), "b.id"));
    let pages: Vec<Vec<(String, String, i64)>> = named.chunk_by_id(2, "b.id").try_collect().await?;
    assert_eq!(
        pages,
        [
            vec![
                ("by Bea".to_owned(), title.to_owned(), 2),
                ("by Cat".to_owned(), title.to_owned(), 3)
            ],
            vec![("by Cat".to_owned(), title.to_owned(), 4)],
        ]
    );
    connection.close().await;
    Ok(())
}

#[cfg(feature = "database-postgres")]
#[tokio::test]
#[ignore = "requires LARAVEL_TEST_POSTGRES_URL pointing to a disposable database"]
async fn postgres_types_nullable_primitives_and_decimals_without_retry() -> laravel::Result<()> {
    use laravel::db::DatabaseError;
    use laravel::numeric::Decimal;
    use laravel::str::Uuid;
    use laravel::time::Timestamp;

    let url = std::env::var("LARAVEL_TEST_POSTGRES_URL")?;
    let separator = if url.contains('?') { '&' } else { '?' };

    for (cached, url) in [
        (true, url.clone()),
        (false, format!("{url}{separator}statement_cache_capacity=0")),
    ] {
        let mut config = ConnectionConfig::new(url);
        config.max_connections = 1;
        let connection = DatabaseManager::new(&Database::default(), "/tmp").connect(config)?;
        connection
            .query(
                "DROP TABLE IF EXISTS laravel_typed_params;
                 DROP DOMAIN IF EXISTS laravel_positive_amount;
                 DROP TYPE IF EXISTS laravel_typed_status;
                 CREATE TYPE laravel_typed_status AS ENUM ('open', 'closed');
                 CREATE DOMAIN laravel_positive_amount AS NUMERIC(10, 2) CHECK (VALUE >= 0);
                 CREATE TABLE laravel_typed_params (
                     id BIGINT PRIMARY KEY,
                     status laravel_typed_status NOT NULL,
                     amount laravel_positive_amount NOT NULL
                 );
                 INSERT INTO laravel_typed_params VALUES (1, 'open', 10.50), (2, 'closed', 25.00)",
            )
            .unprepared()
            .await?;

        // Typed NULL primitives keep their OID, work in untyped contexts, and share one prepared statement.
        let filter_sql = "SELECT count(*) FROM laravel_typed_params WHERE ($1 IS NULL OR id = $1)";
        for (id, expected) in [(None::<i64>, 2), (Some(1_i64), 1)] {
            assert_eq!(
                connection.query(filter_sql).bind(id).scalar::<i64>().await?,
                Some(expected)
            );
        }
        if cached {
            let prepared = connection
                .query("SELECT count(*) FROM pg_prepared_statements WHERE statement = $1")
                .bind(filter_sql)
                .scalar::<i64>()
                .await?;
            assert_eq!(
                prepared,
                Some(1),
                "Some(i64) and None::<i64> should share one statement"
            );
        }

        // Typed NULLs work inside transactions too.
        let tx_count = connection
            .transaction(async |tx| {
                let count = tx
                    .query("SELECT count(*) FROM laravel_typed_params WHERE ($1 IS NULL OR id = $2)")
                    .bind(None::<i64>)
                    .bind(None::<i64>)
                    .scalar::<i64>()
                    .await?;
                let bool_null = tx
                    .query("SELECT json_build_object('flag', $1, 'id', $2, 'at', $3, 'amount', $4)::text")
                    .bind(None::<bool>)
                    .bind(None::<Uuid>)
                    .bind(None::<Timestamp>)
                    .bind(None::<Decimal>)
                    .scalar::<String>()
                    .await?;
                assert_eq!(
                    bool_null.as_deref(),
                    Some(r#"{"flag" : null, "id" : null, "at" : null, "amount" : null}"#)
                );
                Ok(count)
            })
            .await?;
        assert_eq!(tx_count, Some(2));

        // Decimal sends Type::NUMERIC with text format: arithmetic, variadic functions, and numeric domains work.
        let left: Decimal = "1.25".parse()?;
        let right: Decimal = "2.50".parse()?;
        assert_eq!(
            connection
                .query("SELECT $1 + $2")
                .bind(&left)
                .bind(&right)
                .scalar::<Decimal>()
                .await?,
            Some("3.75".parse()?)
        );
        assert_eq!(
            connection
                .query("SELECT concat('%', $1, '%')")
                .bind(&left)
                .scalar::<String>()
                .await?
                .as_deref(),
            Some("%1.25%")
        );
        let domain_amount: Decimal = "10.50".parse()?;
        assert_eq!(
            connection
                .query("SELECT count(*) FROM laravel_typed_params WHERE amount = $1")
                .bind(&domain_amount)
                .scalar::<i64>()
                .await?,
            Some(1)
        );
        let inserted_amount: Decimal = "99.95".parse()?;
        connection
            .query("INSERT INTO laravel_typed_params VALUES (3, $1, $2)")
            .bind("open")
            .bind(&inserted_amount)
            .insert()
            .await?;

        // Text parameters stay untyped for enums, and explicit casts work inside transactions too.
        connection
            .transaction(async |tx| {
                for (status, expected) in [(None::<&str>, 3), (Some("open"), 2)] {
                    let count = tx
                        .query("SELECT count(*) FROM laravel_typed_params WHERE ($1::text IS NULL OR status = $2)")
                        .bind(status)
                        .bind(status)
                        .scalar::<i64>()
                        .await?;
                    assert_eq!(count, Some(expected));
                }
                assert_eq!(
                    tx.query("SELECT concat('%', $1::text, '%')")
                        .bind("search")
                        .scalar::<String>()
                        .await?
                        .as_deref(),
                    Some("%search%")
                );
                Ok(())
            })
            .await?;

        // Uncast text in an untyped SQL position fails consistently with PostgreSQL's 42P18.
        let error = connection
            .query("SELECT concat('%', $1, '%')")
            .bind("search")
            .scalar::<String>()
            .await
            .expect_err("uncast text in concat should return 42P18");
        let code = error
            .downcast_ref::<DatabaseError>()
            .and_then(DatabaseError::as_server_error)
            .and_then(|server| server.code.as_deref());
        assert_eq!(code, Some("42P18"));

        connection
            .query(
                "DROP TABLE laravel_typed_params;
                 DROP DOMAIN laravel_positive_amount;
                 DROP TYPE laravel_typed_status",
            )
            .unprepared()
            .await?;
        connection.close().await;
    }
    Ok(())
}

#[cfg(feature = "database-postgres")]
#[tokio::test]
#[ignore = "requires LARAVEL_TEST_POSTGRES_URL pointing to a disposable database"]
async fn postgres_refuses_to_read_binary_types_as_strings() -> laravel::Result<()> {
    let mut config = ConnectionConfig::new(std::env::var("LARAVEL_TEST_POSTGRES_URL")?);
    config.max_connections = 1;
    let connection = DatabaseManager::new(&Database::default(), "/tmp").connect(config)?;
    connection
        .query("CREATE EXTENSION IF NOT EXISTS hstore")
        .statement()
        .await?;
    connection
        .query("CREATE EXTENSION IF NOT EXISTS citext")
        .statement()
        .await?;

    // Each value's binary format is valid UTF-8, so its raw bytes would read as a String.
    for (sql, type_name) in [
        ("SELECT '127.0.0.1'::inet", "inet"),
        ("SELECT ARRAY[1, 2]", "_int4"),
        ("SELECT 'a=>b'::hstore", "hstore"),
    ] {
        let error = connection.query(sql).scalar::<String>().await.unwrap_err();
        assert!(
            error.to_string().contains(&format!(
                "Rust type `String` is not compatible with PostgreSQL type `{type_name}`"
            )),
            "{sql}: {error}"
        );
    }
    let citext = connection.query("SELECT 'Taylor'::citext").scalar::<String>().await?;
    assert_eq!(citext.as_deref(), Some("Taylor"));

    connection.close().await;
    Ok(())
}

#[cfg(feature = "database-postgres")]
#[tokio::test]
#[ignore = "requires LARAVEL_TEST_POSTGRES_URL pointing to a disposable database"]
async fn postgres_reads_times_with_a_time_zone_in_utc() -> laravel::Result<()> {
    let mut config = ConnectionConfig::new(std::env::var("LARAVEL_TEST_POSTGRES_URL")?);
    config.max_connections = 1;
    let connection = DatabaseManager::new(&Database::default(), "/tmp").connect(config)?;
    connection
        .query("CREATE TEMPORARY TABLE shifts (ends_at timetz)")
        .statement()
        .await?;
    connection
        .query("INSERT INTO shifts VALUES ('01:00:00+02'), ('18:45:00.5+05:30'), ('23:00:00-05')")
        .insert()
        .await?;

    // PostgreSQL doesn't wrap at midnight when it orders these, so `01:00:00+02` comes first...
    let pages: Vec<Vec<Time>> = connection
        .table("shifts")
        .chunk_by_id(1, "ends_at")
        .take(4)
        .try_collect()
        .await?;
    assert_eq!(
        pages,
        [
            ["23:00:00".parse::<Time>()?],
            ["13:15:00.5".parse()?],
            ["04:00:00".parse()?]
        ]
    );

    connection.close().await;
    Ok(())
}

#[cfg(feature = "database-postgres")]
#[tokio::test]
#[ignore = "requires LARAVEL_TEST_POSTGRES_URL pointing to a disposable database"]
async fn postgres_inet_columns_hold_ip_addresses() -> laravel::Result<()> {
    #[derive(Debug, PartialEq, db::FromRow)]
    struct Login {
        id: i64,
    }

    let mut config = ConnectionConfig::new(std::env::var("LARAVEL_TEST_POSTGRES_URL")?);
    config.max_connections = 1;
    let connection = DatabaseManager::new(&Database::default(), "/tmp").connect(config)?;
    connection
        .schema()
        .create("inet_logins", |table| {
            table.temporary();
            table.id();
            table.ip_address("ip").nullable();
        })
        .await?;
    let logins = || connection.table("inet_logins");
    let v4: IpAddr = "203.0.113.7".parse()?;
    let v6: IpAddr = "2001:db8::7".parse()?;
    for ip in [Some(v6), None, Some(v4)] {
        logins().insert(db::values! { ip: ip }).await?;
    }

    assert_eq!(
        logins().order_by("id").pluck::<Option<IpAddr>>("ip").await?,
        [Some(v6), None, Some(v4)]
    );
    assert_eq!(logins().filter(col("ip").eq(v6)).value::<i64>("id").await?, Some(1));
    assert_eq!(
        logins().filter(col("id").eq(3)).value::<Ipv4Addr>("ip").await?,
        Some("203.0.113.7".parse()?)
    );
    let error = logins()
        .filter(col("id").eq(1))
        .value::<Ipv4Addr>("ip")
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("`2001:db8::7` isn't an IPv4 address"),
        "{error}"
    );

    // PostgreSQL orders `203.0.113.7/24` before `203.0.113.7`, so paging has to keep the netmask...
    logins().filter(col("ip").is_null()).delete().await?;
    connection
        .query("INSERT INTO inet_logins (ip) VALUES ('203.0.113.7/24')")
        .insert()
        .await?;
    let pages: Vec<Vec<Login>> = logins().chunk_by_id(1, "ip").take(4).try_collect().await?;
    assert_eq!(pages, [[Login { id: 4 }], [Login { id: 3 }], [Login { id: 1 }]]);
    let error = logins()
        .filter(col("id").eq(4))
        .value::<IpAddr>("ip")
        .await
        .unwrap_err();
    assert!(error.to_string().contains("`203.0.113.7/24` has a netmask"), "{error}");

    connection.close().await;
    Ok(())
}

/// An `ltree`, which PostgreSQL sends as a version byte and then the path's text.
#[derive(Clone, Debug, PartialEq)]
struct CategoryPath(String);

impl Decode for CategoryPath {
    fn decode(row: &Row, index: usize) -> laravel::Result<Self> {
        let column = row.raw(index)?;
        match (column.type_name, column.bytes) {
            ("ltree", [1, path @ ..]) => Ok(Self(std::str::from_utf8(path)?.to_owned())),
            (type_name, _) => Err(laravel::Error::msg(format!(
                "can't read `{type_name}` as a category path"
            ))),
        }
    }
}

impl From<CategoryPath> for Value<'_> {
    fn from(path: CategoryPath) -> Self {
        path.0.into()
    }
}

impl Nullable for CategoryPath {
    fn null() -> Value<'static> {
        Value::Text(None)
    }
}

#[cfg(feature = "database-postgres")]
#[tokio::test]
#[ignore = "requires LARAVEL_TEST_POSTGRES_URL pointing to a disposable database"]
async fn postgres_types_without_a_rust_type_round_trip_through_their_raw_bytes() -> laravel::Result<()> {
    let mut config = ConnectionConfig::new(std::env::var("LARAVEL_TEST_POSTGRES_URL")?);
    config.max_connections = 1;
    let connection = DatabaseManager::new(&Database::default(), "/tmp").connect(config)?;
    connection
        .query("CREATE EXTENSION IF NOT EXISTS ltree")
        .statement()
        .await?;
    connection
        .schema()
        .create("raw_categories", |table| {
            table.temporary();
            table.id();
            table.raw_column("path", "ltree").nullable();
        })
        .await?;
    let categories = || connection.table("raw_categories");
    let path = CategoryPath("books.science".into());
    categories().insert(db::values! { path: path.clone() }).await?;
    categories().insert(db::values! { path: None::<CategoryPath> }).await?;

    assert_eq!(
        categories()
            .order_by("id")
            .pluck::<Option<CategoryPath>>("path")
            .await?,
        [Some(path.clone()), None]
    );
    assert_eq!(categories().filter(col("path").eq(path)).count().await?, 1);
    let error = connection
        .query("SELECT '127.0.0.1'::inet")
        .scalar::<CategoryPath>()
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("can't read `inet` as a category path"),
        "{error}"
    );

    connection.close().await;
    Ok(())
}

#[cfg(feature = "database-mysql")]
#[tokio::test]
#[ignore = "requires LARAVEL_TEST_MYSQL_URL pointing to a disposable database"]
async fn mysql_raw_columns_name_their_type() -> laravel::Result<()> {
    let mut config = ConnectionConfig::new(crate::support::mysql_or_mariadb_url().await?);
    config.max_connections = 1;
    let connection = DatabaseManager::new(&Database::default(), "/tmp").connect(config)?;
    connection
        .query(
            "CREATE TEMPORARY TABLE raw_types (`geometry` geometry, `varchar` varchar(9), `varbinary` varbinary(9), \
             `char` char(9), `binary` binary(1), `text` text, `blob` blob, `enum` enum('a'), `set` set('a'), \
             `decimal` decimal(4, 2), `bit` bit(1), number int)",
        )
        .statement()
        .await?;
    connection
        .query("INSERT INTO raw_types VALUES (POINT(1, 2), 'a', 'a', 'a', 'a', 'a', 'a', 'a', 'a', 1.5, 1, 1)")
        .insert()
        .await?;
    let row = connection.query("SELECT * FROM raw_types").select_one().await?.unwrap();

    for name in row.column_names().into_iter().filter(|name| *name != "number") {
        assert_eq!(row.raw(name)?.type_name, name);
    }
    // The SRID, then the point's well-known binary...
    let point = [
        &[0; 4][..],
        &[1, 1, 0, 0, 0],
        &1_f64.to_le_bytes(),
        &2_f64.to_le_bytes(),
    ]
    .concat();
    assert_eq!(row.raw("geometry")?.bytes, point);
    assert_eq!(row.raw("decimal")?.bytes, b"1.50");
    assert!(row.raw("number").is_err());

    connection.close().await;
    Ok(())
}

#[cfg(feature = "database-postgres")]
#[tokio::test]
#[ignore = "requires LARAVEL_TEST_POSTGRES_URL pointing to a disposable database"]
async fn postgres_binds_null_to_a_type_without_a_binary_format() -> laravel::Result<()> {
    let connection = DatabaseManager::new(&Database::default(), "/tmp")
        .connect(ConnectionConfig::new(std::env::var("LARAVEL_TEST_POSTGRES_URL")?))?;

    for null in [Value::Text(None), Value::Json(None)] {
        let is_null = db::query!(connection, "SELECT {null}::aclitem IS NULL")
            .scalar::<bool>()
            .await?;
        assert_eq!(is_null, Some(true), "{null:?}");
    }

    connection.close().await;
    Ok(())
}

macro_rules! select_value {
    ($connection:expr, $sql:literal) => {
        db::query!($connection, $sql)
    };
}

#[tokio::test]
async fn queries_bind_captures_in_sql_that_another_macro_passes() -> laravel::Result<()> {
    let votes = 5;
    let found = select_value!(connection()?, "SELECT {votes} + 1")
        .scalar::<i64>()
        .await?;
    assert_eq!(found, Some(6));

    Ok(())
}

#[tokio::test]
async fn sqlite_raw_columns_are_text_or_a_blob() -> laravel::Result<()> {
    let row = connection()?
        .query("SELECT 'a' AS name, X'00ff' AS payload, 1 AS id, NULL AS missing")
        .select_one()
        .await?
        .unwrap();

    let (name, payload) = (row.raw("name")?, row.raw("payload")?);
    assert_eq!((name.type_name, name.bytes), ("text", &b"a"[..]));
    assert_eq!((payload.type_name, payload.bytes), ("blob", &[0, 255][..]));
    assert!(row.raw("id").is_err());
    assert!(row.raw("missing").is_err());

    Ok(())
}

#[cfg(feature = "database-mysql")]
#[tokio::test]
#[ignore = "requires LARAVEL_TEST_MYSQL_URL pointing to a disposable database"]
async fn mysql_year_columns_and_mixed_param_statement_cache() -> laravel::Result<()> {
    let mut config = ConnectionConfig::new(std::env::var("LARAVEL_TEST_MYSQL_URL")?);
    config.max_connections = 1;
    let connection = DatabaseManager::new(&Database::default(), "/tmp").connect(config)?;

    assert_eq!(
        connection.query("SELECT ?").bind(42_i64).scalar::<i64>().await?,
        Some(42)
    );
    assert_eq!(
        connection
            .query("SELECT ?")
            .bind("hello")
            .scalar::<String>()
            .await?
            .as_deref(),
        Some("hello")
    );

    connection
        .query("DROP TABLE IF EXISTS laravel_mysql_year; CREATE TABLE laravel_mysql_year (id INT PRIMARY KEY, released YEAR)")
        .unprepared()
        .await?;
    connection
        .query("INSERT INTO laravel_mysql_year (id, released) VALUES (1, 2026)")
        .insert()
        .await?;
    assert_eq!(
        connection
            .query("SELECT released FROM laravel_mysql_year WHERE id = 1")
            .scalar::<i32>()
            .await?,
        Some(2026)
    );
    assert_eq!(
        connection
            .query("SELECT released FROM laravel_mysql_year WHERE id = 1")
            .scalar::<i64>()
            .await?,
        Some(2026)
    );

    connection.query("DROP TABLE laravel_mysql_year").statement().await?;
    connection.close().await;
    Ok(())
}
