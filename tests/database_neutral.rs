use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use futures_util::TryStreamExt;
use laravel::Application;
use laravel::config::Env;
use laravel::config::database::{ConnectionConfig, Database};
use laravel::db::{self, AssertSqlSafe, Connection, DatabaseError, DatabaseManager, Driver};
use laravel::http::{Json, StatusCode};
use laravel::numeric::Decimal;
use laravel::routing::Router;
use laravel::testing::MakesHttpRequests;
use laravel::time::Timestamp;
use laravel::time::civil::{Date, DateTime, Time};
use laravel::validation::{Valid, Validate, ValidatesRequest};
use serde::{Deserialize, Serialize};
use serde_json::json;

fn definition(url: impl Into<String>) -> ConnectionConfig {
    let mut config = ConnectionConfig::new(url);
    config.max_connections = 1;
    config
}

/// Whether a MySQL connection's server is MariaDB, which supports `INSERT` and `DELETE` with `RETURNING`.
async fn mariadb(connection: &Connection) -> laravel::Result<bool> {
    let mariadb = connection
        .query("SELECT VERSION() LIKE '%MariaDB%'")
        .scalar::<i64>()
        .await?;
    Ok(mariadb == Some(1))
}

async fn primitive_and_transaction_contract(connection: Connection) -> laravel::Result<()> {
    row_mapping_contract(&connection).await?;
    temporal_and_decimal_contract(&connection).await?;
    decimal_zero_scale_contract(&connection).await?;
    json_and_identifier_contract(&connection).await?;
    unsigned_contract(&connection).await?;
    insert_returning_contract(&connection).await?;
    if connection.driver() != Driver::MySql || mariadb(&connection).await? {
        typed_returning_contract(&connection).await?;
    }
    bulk_insert_contract(&connection).await?;
    validated_payment_contract(connection.configuration().clone()).await?;
    validated_contact_contract(connection.configuration().clone()).await?;
    let binary_type = match connection.driver() {
        Driver::Postgres => "BYTEA",
        _ => "BLOB",
    };
    connection.query(AssertSqlSafe(format!(
        "CREATE TEMPORARY TABLE neutral_records (id BIGINT PRIMARY KEY, email TEXT, active BOOLEAN, payload {binary_type}, rating DOUBLE PRECISION, optional_text TEXT)"
    ))).statement().await?;
    let id = 41_i64;
    let mut email = String::from("é' OR 1=1 -- {untrusted}");
    let active = true;
    let payload = vec![0_u8, 255, 39];
    let rating = 1.25_f64;
    let optional_text: Option<String> = None;
    let query = db::query!(
        connection,
        "INSERT INTO neutral_records VALUES ({id}, {email}, {active}, {payload}, {rating}, {optional_text})"
    );
    email.clear();
    let inserted = query.insert().await?;
    assert_eq!(inserted.rows_affected(), 1);
    match connection.driver() {
        Driver::Sqlite => assert_eq!(inserted.last_insert_id()?, Some(1)),
        _ => assert_eq!(inserted.last_insert_id()?, None),
    }
    let ids = [13_i64, id];
    let row = db::query!(connection, "SELECT * FROM neutral_records WHERE id IN ({...ids})")
        .select_one()
        .await?
        .unwrap();
    assert_eq!(
        row.column_names(),
        ["id", "email", "active", "payload", "rating", "optional_text"]
    );
    assert_eq!(row.try_get::<i64>("id")?, 41);
    assert_eq!(row.try_get::<String>("email")?, "é' OR 1=1 -- {untrusted}");
    assert!(row.try_get::<bool>("active")?);
    assert_eq!(row.try_get::<Vec<u8>>("payload")?, payload);
    assert_eq!(row.try_get::<f64>("rating")?, 1.25);
    assert_eq!(row.try_get::<Option<String>>("optional_text")?, None);
    assert!(row.try_get::<String>("optional_text").is_err());
    assert!(row.try_get::<i64>("missing").is_err());
    assert!(row.try_get::<i64>(6_usize).is_err());
    assert!(row.try_get::<String>("id").is_err());
    assert!(email.is_empty());
    assert_eq!(ids, [13, 41]);

    let null = None::<i64>;
    assert_eq!(
        db::query!(connection, "SELECT {null}").scalar::<Option<i64>>().await?,
        Some(None)
    );
    let null_bool = None::<bool>;
    let null_small = None::<i16>;
    let null_integer = None::<i32>;
    let null_real = None::<f32>;
    let null_double = None::<f64>;
    let null_bytes = None::<Vec<u8>>;
    let nullable = db::query!(
        connection,
        "SELECT {null_bool}, {null_small}, {null_integer}, {null_real}, {null_double}, {null_bytes}"
    )
    .select_one()
    .await?
    .unwrap();
    assert_eq!(nullable.try_get::<Option<bool>>(0_usize)?, None);
    assert_eq!(nullable.try_get::<Option<i16>>(1_usize)?, None);
    assert_eq!(nullable.try_get::<Option<i32>>(2_usize)?, None);
    assert_eq!(nullable.try_get::<Option<f32>>(3_usize)?, None);
    assert_eq!(nullable.try_get::<Option<f64>>(4_usize)?, None);
    assert_eq!(nullable.try_get::<Option<Vec<u8>>>(5_usize)?, None);
    assert!(nullable.try_get::<i16>(1_usize).is_err());
    assert!(nullable.try_get::<Vec<u8>>(5_usize).is_err());
    assert_eq!(
        connection
            .query("SELECT id FROM neutral_records WHERE id = 0")
            .scalar::<i64>()
            .await?,
        None
    );
    assert!(
        connection
            .query("SELECT id, email FROM neutral_records")
            .scalar::<i64>()
            .await
            .is_err()
    );
    let number = -129_i16;
    assert!(
        db::query!(connection, "SELECT {number} AS narrow_integer")
            .scalar::<i8>()
            .await
            .is_err()
    );
    let number = 127_i16;
    assert_eq!(
        db::query!(connection, "SELECT {number} AS narrow_integer")
            .scalar::<i8>()
            .await?,
        Some(127)
    );
    let byte = -42_i8;
    let borrowed_byte = &byte;
    let optional_byte = Some(borrowed_byte);
    let null_byte = None::<&i8>;
    let row = db::query!(connection, "SELECT {borrowed_byte}, {optional_byte}, {null_byte}")
        .select_one()
        .await?
        .unwrap();
    assert_eq!(row.try_get::<i8>(0_usize)?, byte);
    assert_eq!(row.try_get::<Option<i8>>(1_usize)?, Some(byte));
    assert_eq!(row.try_get::<Option<i8>>(2_usize)?, None);
    let small_float = 2.5_f32;
    assert_eq!(
        db::query!(connection, "SELECT {small_float} AS small_float")
            .scalar::<f64>()
            .await?,
        Some(2.5)
    );
    let empty: Vec<i64> = vec![];
    assert!(
        db::query!(connection, "DELETE FROM neutral_records WHERE id NOT IN ({...empty})")
            .delete()
            .await
            .is_err()
    );
    assert_eq!(
        connection
            .query("SELECT COUNT(*) FROM neutral_records")
            .scalar::<i64>()
            .await?,
        Some(1)
    );

    let callbacks = Arc::new(AtomicUsize::new(0));
    let background = connection.clone();
    assert_eq!(
        tokio::spawn(async move {
            background
                .transaction_with_attempts(1, async |tx| {
                    tx.query("SELECT COUNT(*) FROM neutral_records").scalar::<i64>().await
                })
                .await
        })
        .await??,
        Some(1)
    );
    let committed = Arc::clone(&callbacks);
    connection
        .transaction(async move |tx| {
            let committed = Arc::clone(&committed);
            let active = false;
            db::query!(tx, "UPDATE neutral_records SET active = {active}")
                .update()
                .await?;
            db::after_commit(move || async move {
                committed.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
            .await?;
            Ok(())
        })
        .await?;
    assert_eq!(callbacks.load(Ordering::SeqCst), 1);
    assert_eq!(
        connection
            .query("SELECT active FROM neutral_records")
            .scalar::<bool>()
            .await?,
        Some(false)
    );
    let mut root = connection.begin().await?;
    let mut child = root.begin().await?;
    assert_eq!(child.level(), 2);
    child.query("DELETE FROM neutral_records").delete().await?;
    let discarded = Arc::clone(&callbacks);
    child
        .after_commit(move || async move {
            discarded.fetch_add(100, Ordering::SeqCst);
            Ok(())
        })
        .await?;
    child.commit().await?;
    root.rollback().await?;
    assert_eq!(callbacks.load(Ordering::SeqCst), 1);
    assert_eq!(
        connection
            .query("SELECT COUNT(*) FROM neutral_records")
            .scalar::<i64>()
            .await?,
        Some(1)
    );

    let error = connection
        .transaction(async move |tx| {
            tx.query("DELETE FROM neutral_records").delete().await?;
            Err::<(), _>(laravel::abort_with(422, "cancel operation"))
        })
        .await
        .unwrap_err();
    assert_eq!(error.status().as_u16(), 422);
    assert_eq!(callbacks.load(Ordering::SeqCst), 1);
    assert_eq!(
        connection
            .query("SELECT COUNT(*) FROM neutral_records")
            .scalar::<i64>()
            .await?,
        Some(1)
    );

    let mut cursor = connection.query("SELECT id FROM neutral_records").cursor();
    assert_eq!(cursor.try_next().await?.unwrap().try_get::<i64>(0_usize)?, 41);
    drop(cursor);
    assert_eq!(
        tokio::time::timeout(
            Duration::from_secs(1),
            connection.query("SELECT COUNT(*) FROM neutral_records").scalar::<i64>()
        )
        .await??,
        Some(1)
    );
    let mut observed = vec![];
    connection
        .query("SELECT id FROM neutral_records")
        .each(|row| {
            let value = row.try_get::<i64>(0_usize);
            observed.push(value.as_ref().copied().unwrap());
            async move {
                value?;
                Ok(())
            }
        })
        .await?;
    assert_eq!(observed, [41]);
    let sets = connection
        .query("SELECT id FROM neutral_records")
        .select_result_sets()
        .await?;
    assert_eq!(sets.len(), 1);
    assert_eq!(sets[0].rows[0].try_get::<i64>(0_usize)?, 41);
    let native_error = connection
        .query("SELECT missing FROM neutral_records")
        .select()
        .await
        .unwrap_err();
    assert!(native_error.is::<DatabaseError>());
    connection.close().await;

    Ok(())
}

async fn row_mapping_contract(connection: &Connection) -> laravel::Result<()> {
    #[derive(Debug, PartialEq, db::FromRow)]
    struct Record<T> {
        id: T,
        #[db(rename = "label")]
        name: String,
        note: Option<String>,
        r#type: i64,
    }
    let expected = Record {
        id: 17_i64,
        name: "mapped".into(),
        note: None,
        r#type: 3,
    };
    let sql = "SELECT NULL AS note, 'mapped' AS label, 17 AS id, 3 AS type, 99 AS extra";
    assert_eq!(connection.query(sql).select_as::<Record<i64>>().await?, [expected]);
    let column = "SELECT 23 AS id UNION ALL SELECT NULL UNION ALL SELECT 17";
    let mut ids = connection.query(column).select_as::<Option<i64>>().await?;
    ids.sort();
    assert_eq!(ids, [None, Some(17), Some(23)]);
    assert!(connection.query(column).select_as::<i64>().await.is_err());
    assert!(connection.query("SELECT 1, 2").select_as::<i64>().await.is_err());
    let mut tx = connection.begin().await?;
    let mapped = tx.query(sql).select_one_as::<Record<i64>>().await?.unwrap();
    assert_eq!(mapped.id, 17);
    assert_eq!(mapped.name, "mapped");
    tx.rollback().await?;
    assert!(
        connection
            .query("SELECT 1 AS id WHERE 1 = 0")
            .select_as::<Record<i64>>()
            .await?
            .is_empty()
    );
    assert!(
        connection
            .query("SELECT 1 AS id WHERE 1 = 0")
            .select_one_as::<Record<i64>>()
            .await?
            .is_none()
    );
    for (sql, message) in [
        (
            "SELECT 17 AS id, 'mapped' AS label, 3 AS type",
            "no column found for name: note",
        ),
        (
            "SELECT NULL AS id, 'mapped' AS label, NULL AS note, 3 AS type",
            "error occurred while decoding column id: unexpected null",
        ),
        (
            "SELECT 256 AS id, 'mapped' AS label, NULL AS note, 3 AS type",
            "error occurred while decoding column id: number too large to fit in target type",
        ),
    ] {
        let error = connection
            .query(AssertSqlSafe(sql))
            .select_one_as::<Record<u8>>()
            .await
            .unwrap_err();
        assert!(error.is::<DatabaseError>());
        assert!(format!("{error:#}").contains(message), "{error:#}");
    }
    let mut cursor = connection.query(sql).cursor_as::<Record<i64>>();
    assert_eq!(cursor.try_next().await?.unwrap().id, 17);
    assert!(cursor.try_next().await?.is_none());
    drop(cursor);

    #[derive(Debug, db::FromRow)]
    struct Byte {
        id: u8,
    }
    let mut cursor = connection
        .query("SELECT 256 AS id UNION ALL SELECT 1 AS id")
        .cursor_as::<Byte>();
    assert!(cursor.try_next().await.is_err());
    assert!(cursor.try_next().await?.is_none());
    drop(cursor);
    assert_eq!(
        connection
            .query("SELECT 7 AS id")
            .select_one_as::<Byte>()
            .await?
            .unwrap()
            .id,
        7
    );

    #[derive(Debug, PartialEq, serde::Deserialize)]
    struct Preference {
        theme: String,
    }
    #[derive(Debug, db::FromRow)]
    struct JsonRecord<T> {
        #[db(rename = "permissions", json)]
        roles: Vec<String>,
        #[db(json)]
        #[db(rename = "settings")]
        preferences: T,
    }
    let roles = serde_json::json!(["admin", "editor"]);
    let preferences = serde_json::json!([{"theme": "dark"}, {"theme": "light"}]);
    let record = db::query!(connection, "SELECT {roles} AS permissions, {preferences} AS settings")
        .select_one_as::<JsonRecord<Vec<Preference>>>()
        .await?
        .unwrap();
    assert_eq!(record.roles, ["admin", "editor"]);
    assert_eq!(
        record.preferences,
        [
            Preference { theme: "dark".into() },
            Preference { theme: "light".into() }
        ]
    );

    let null = serde_json::Value::Null;
    let record = db::query!(connection, "SELECT {roles} AS permissions, {null} AS settings")
        .select_one_as::<JsonRecord<Option<Preference>>>()
        .await?
        .unwrap();
    assert_eq!(record.preferences, None);
    assert!(
        db::query!(connection, "SELECT {roles} AS permissions, NULL AS settings")
            .select_one_as::<JsonRecord<Option<Preference>>>()
            .await
            .is_err()
    );
    assert!(
        db::query!(connection, "SELECT {roles} AS permissions, {preferences} AS settings")
            .select_one_as::<JsonRecord<Preference>>()
            .await
            .is_err()
    );

    #[derive(Debug, db::FromRow)]
    struct OptionalJson<T> {
        #[db(rename = "settings", json)]
        preferences: std::option::Option<T>,
    }
    let value = serde_json::json!({"theme": "dark"});
    let mapped = db::query!(connection, "SELECT {value} AS settings")
        .select_one_as::<OptionalJson<Preference>>()
        .await?
        .unwrap();
    assert_eq!(mapped.preferences, Some(Preference { theme: "dark".into() }));
    let mapped = connection
        .query("SELECT NULL AS settings")
        .select_one_as::<OptionalJson<Preference>>()
        .await?
        .unwrap();
    assert_eq!(mapped.preferences, None);
    let mapped = db::query!(connection, "SELECT {null} AS settings")
        .select_one_as::<OptionalJson<Preference>>()
        .await?
        .unwrap();
    assert_eq!(mapped.preferences, None);
    let value = serde_json::json!({"theme": 17});
    assert!(
        db::query!(connection, "SELECT {value} AS settings")
            .select_one_as::<OptionalJson<Preference>>()
            .await
            .is_err()
    );
    assert!(
        connection
            .query("SELECT 1 AS other")
            .select_one_as::<OptionalJson<Preference>>()
            .await
            .is_err()
    );

    struct Manual(i64);
    impl db::FromRow for Manual {
        fn from_row(row: &db::Row) -> laravel::Result<Self> {
            Ok(Self(row.try_get("id")?))
        }
    }
    assert_eq!(
        connection
            .query("SELECT 42 AS id")
            .select_one_as::<Manual>()
            .await?
            .unwrap()
            .0,
        42
    );
    Ok(())
}

async fn typed_returning_contract(connection: &Connection) -> laravel::Result<()> {
    #[derive(Debug, db::FromRow)]
    struct Record {
        id: i64,
        #[db(rename = "label")]
        name: String,
        #[db(json)]
        roles: Vec<String>,
    }
    let json_type = match connection.driver() {
        Driver::Postgres => "JSONB",
        Driver::MySql | Driver::MariaDb => "JSON",
        Driver::Sqlite => "TEXT",
    };
    connection
        .query(AssertSqlSafe(format!(
            "CREATE TEMPORARY TABLE neutral_returned (id INTEGER PRIMARY KEY, label VARCHAR(255), roles {json_type})"
        )))
        .statement()
        .await?;
    let roles = vec!["reader", "editor"];
    let records = [(73_i64, "second"), (41, "first"), (99, "third")];
    let returned = db::query!(
        connection,
        "INSERT INTO neutral_returned (id, label) VALUES {...records(0, 1)} RETURNING id, label"
    )
    .insert_returning_all()
    .await?;
    let mut ids = returned
        .iter()
        .map(|row| row.try_get::<i64>("id"))
        .collect::<laravel::Result<Vec<_>>>()?;
    ids.sort();
    assert_eq!(ids, [41, 73, 99]);
    let record = db::query!(
        connection,
        "INSERT INTO neutral_returned VALUES (123, 'fourth', {roles}) RETURNING id, label, roles"
    )
    .insert_returning_as::<Record>()
    .await?
    .unwrap();
    assert_eq!((record.id, record.name.as_str()), (123, "fourth"));
    assert_eq!(record.roles, ["reader", "editor"]);

    connection.query("DELETE FROM neutral_returned").delete().await?;
    let mut tx = connection.begin().await?;
    let mut records = db::query!(
        tx,
        "INSERT INTO neutral_returned VALUES (41, 'first', {roles}), (73, 'second', {roles}) RETURNING id, label, roles"
    )
    .insert_returning_all_as::<Record>()
    .await?;
    records.sort_by_key(|row| row.id);
    assert_eq!(
        records
            .iter()
            .map(|row| (row.id, row.name.as_str()))
            .collect::<Vec<_>>(),
        [(41, "first"), (73, "second")]
    );
    assert_eq!(records[1].roles, ["reader", "editor"]);
    tx.commit().await?;

    if !matches!(connection.driver(), Driver::MySql | Driver::MariaDb) {
        let mut records = connection
            .query("UPDATE neutral_returned SET label = 'updated' RETURNING id, label, roles")
            .update_returning_all_as::<Record>()
            .await?;
        records.sort_by_key(|row| row.id);
        assert_eq!(
            records
                .iter()
                .map(|row| (row.id, row.name.as_str()))
                .collect::<Vec<_>>(),
            [(41, "updated"), (73, "updated")]
        );
        let record = connection
            .query("UPDATE neutral_returned SET label = 'one' WHERE id = 41 RETURNING id, label, roles")
            .update_returning_as::<Record>()
            .await?
            .unwrap();
        assert_eq!((record.id, record.name.as_str()), (41, "one"));
        let mut ids = connection
            .query("UPDATE neutral_returned SET label = label RETURNING id")
            .update_returning_all_as::<i64>()
            .await?;
        ids.sort();
        assert_eq!(ids, [41, 73]);
        assert!(
            connection
                .query("UPDATE neutral_returned SET label = 'missing' WHERE id = 0 RETURNING id, label, roles")
                .update_returning_as::<Record>()
                .await?
                .is_none()
        );

        let result = connection
            .transaction(async |tx| {
                tx.query("UPDATE neutral_returned SET label = 'rollback' RETURNING label AS id, label, roles")
                    .update_returning_all_as::<Record>()
                    .await
            })
            .await;
        assert!(result.is_err());
        assert_eq!(
            connection
                .query("SELECT label FROM neutral_returned WHERE id = 41")
                .scalar::<String>()
                .await?
                .as_deref(),
            Some("one")
        );
    } else {
        assert!(
            connection
                .query("UPDATE neutral_returned SET label = 'unsupported' RETURNING id, label, roles")
                .update_returning_as::<Record>()
                .await
                .is_err()
        );
    }

    let mut tx = connection.begin().await?;
    let mut removed = tx
        .query("DELETE FROM neutral_returned RETURNING id, label, roles")
        .delete_returning_all_as::<Record>()
        .await?;
    removed.sort_by_key(|row| row.id);
    assert_eq!(removed.iter().map(|row| row.id).collect::<Vec<_>>(), [41, 73]);
    tx.rollback().await?;
    assert_eq!(
        connection
            .query("SELECT COUNT(*) FROM neutral_returned")
            .scalar::<i64>()
            .await?,
        Some(2)
    );
    assert!(
        connection
            .query("DELETE FROM neutral_returned WHERE id = 0 RETURNING id, label, roles")
            .delete_returning_as::<Record>()
            .await?
            .is_none()
    );
    let removed = connection
        .query("DELETE FROM neutral_returned RETURNING id, label, roles")
        .delete_returning_as::<Record>()
        .await?
        .unwrap();
    assert!([41, 73].contains(&removed.id));
    assert_eq!(
        connection
            .query("SELECT COUNT(*) FROM neutral_returned")
            .scalar::<i64>()
            .await?,
        Some(0)
    );
    assert!(
        connection
            .query("DELETE FROM neutral_returned RETURNING id, label, roles")
            .delete_returning_all_as::<Record>()
            .await?
            .is_empty()
    );
    Ok(())
}

async fn insert_returning_contract(connection: &Connection) -> laravel::Result<()> {
    let identity = match connection.driver() {
        Driver::Postgres => "SERIAL PRIMARY KEY",
        Driver::MySql | Driver::MariaDb => "BIGINT UNSIGNED AUTO_INCREMENT PRIMARY KEY",
        Driver::Sqlite => "INTEGER PRIMARY KEY",
    };
    connection
        .query(AssertSqlSafe(format!(
            "CREATE TEMPORARY TABLE neutral_insert_ids (id {identity}, label VARCHAR(255) UNIQUE)"
        )))
        .statement()
        .await?;
    let insert = match connection.driver() {
        Driver::MySql | Driver::MariaDb => "INSERT INTO neutral_insert_ids (label) VALUES (?)",
        Driver::Postgres => "INSERT INTO neutral_insert_ids (label) VALUES ($1) RETURNING id",
        Driver::Sqlite => "INSERT INTO neutral_insert_ids (label) VALUES (?) RETURNING id",
    };
    let id = connection.query(insert).bind("first").insert_returning_id().await?;
    assert_eq!(id, Some(1));
    let mut tx = connection.begin().await?;
    let rolled_back = tx.query(insert).bind("rolled back").insert_returning_id().await?;
    assert!(rolled_back.is_some_and(|id| id > 1));
    tx.rollback().await?;
    assert_eq!(
        connection
            .query("SELECT COUNT(*) FROM neutral_insert_ids")
            .scalar::<i64>()
            .await?,
        Some(1)
    );

    if matches!(connection.driver(), Driver::MySql | Driver::MariaDb) {
        assert_eq!(
            connection
                .query("INSERT IGNORE INTO neutral_insert_ids (label) VALUES (?)")
                .bind("first")
                .insert_returning_id()
                .await?,
            None
        );
    } else {
        assert_eq!(connection.query("INSERT INTO neutral_insert_ids (id, label) VALUES (1, 'duplicate') ON CONFLICT DO NOTHING RETURNING id")
            .insert_returning_id().await?, None);
        assert_eq!(connection.query("INSERT INTO neutral_insert_ids (id, label) VALUES (1, 'duplicate') ON CONFLICT DO NOTHING RETURNING id, label")
            .insert_returning().await?.map(|row| row.len()), None);
        let mut tx = connection.begin().await?;
        let row = tx
            .query("INSERT INTO neutral_insert_ids (id, label) VALUES (17, 'returned row') RETURNING id, label")
            .insert_returning()
            .await?
            .unwrap();
        assert_eq!(row.try_get::<i64>("id")?, 17);
        assert_eq!(row.try_get::<String>("label")?, "returned row");
        tx.commit().await?;
        assert!(
            connection
                .query("INSERT INTO neutral_insert_ids (id, label) VALUES (19, 'too many columns') RETURNING id, label")
                .insert_returning_id()
                .await
                .is_err()
        );
        assert!(
            connection
                .query("INSERT INTO neutral_insert_ids (id, label) VALUES (23, 'wrong type') RETURNING label")
                .insert_returning_id()
                .await
                .is_err()
        );
        assert!(
            connection
                .query("INSERT INTO neutral_insert_ids (id, label) VALUES (29, 'null') RETURNING NULL")
                .insert_returning_id()
                .await
                .is_err()
        );
    }
    Ok(())
}

async fn unsigned_contract(connection: &Connection) -> laravel::Result<()> {
    let byte = u8::MAX;
    let short = u16::MAX;
    let integer = u32::MAX;
    let big = i64::MAX as u64;
    let size = 123_usize;
    let optional = Some(integer);
    let null = None::<u64>;
    let row = db::query!(
        connection,
        "SELECT {byte}, {short}, {integer}, {big}, {size}, {optional}, {null}"
    )
    .select_one()
    .await?
    .unwrap();
    assert_eq!(row.try_get::<u8>(0_usize)?, 255);
    assert_eq!(row.try_get::<u16>(1_usize)?, 65535);
    assert_eq!(row.try_get::<u32>(2_usize)?, 4294967295);
    assert_eq!(row.try_get::<u64>(3_usize)?, 9223372036854775807);
    assert_eq!(row.try_get::<usize>(4_usize)?, 123);
    assert_eq!(row.try_get::<Option<u32>>(5_usize)?, Some(4294967295));
    assert_eq!(row.try_get::<Option<u64>>(6_usize)?, None);
    assert!(row.try_get::<u8>(1_usize).is_err());
    assert!(row.try_get::<u16>(2_usize).is_err());
    assert!(row.try_get::<u32>(3_usize).is_err());
    let negative = -1_i64;
    assert!(
        db::query!(connection, "SELECT {negative}")
            .scalar::<u64>()
            .await
            .is_err()
    );
    let ids = [0_u32, u32::MAX];
    assert_eq!(
        db::query!(connection, "SELECT {integer} IN ({...ids})")
            .scalar::<bool>()
            .await?,
        Some(true)
    );
    let maximum = u64::MAX;
    let beyond_signed = big + 1;
    if matches!(connection.driver(), Driver::MySql | Driver::MariaDb) {
        for value in [beyond_signed, maximum] {
            assert_eq!(
                db::query!(connection, "SELECT {value}").scalar::<u64>().await?,
                Some(value)
            );
            assert!(db::query!(connection, "SELECT {value}").scalar::<i64>().await.is_err());
        }
    } else {
        let tx = connection.begin().await?;
        for value in [beyond_signed, maximum] {
            let error = tokio::time::timeout(
                Duration::from_secs(1),
                db::query!(connection, "SELECT {value}").scalar::<u64>(),
            )
            .await?
            .unwrap_err();
            assert!(matches!(
                error.downcast_ref::<DatabaseError>(),
                Some(DatabaseError::Encode(_))
            ));
        }
        tx.rollback().await?;
    }
    Ok(())
}

#[derive(Deserialize, Serialize, Validate)]
struct NewPayment {
    #[validate(required)]
    id: u32,
    #[validate(required, decimal(2), min_value(0))]
    amount: Decimal,
    #[validate(decimal(2))]
    optional_amount: Option<Decimal>,
    #[validate(required, min_value(1))]
    quantity: u32,
    optional_quantity: Option<u64>,
}

impl ValidatesRequest for NewPayment {
    async fn authorize(_: &laravel::http::Request) -> laravel::Result<bool> {
        Ok(true)
    }
}

#[derive(Debug, PartialEq, Deserialize, Serialize, laravel::Enum)]
#[serde(rename_all = "snake_case")]
enum ContactStatus {
    PendingReview,
    #[serde(rename = "enabled", alias = "old-active")]
    Active,
}

async fn bulk_insert_contract(connection: &Connection) -> laravel::Result<()> {
    struct Profile {
        email: String,
    }
    struct User {
        id: u32,
        profile: Profile,
        status: ContactStatus,
        ip: std::net::IpAddr,
        amount: Decimal,
        note: Option<String>,
    }
    struct Batch {
        users: Vec<User>,
    }
    let decimal = if connection.driver() == Driver::Sqlite {
        "TEXT"
    } else {
        "DECIMAL(20,2)"
    };
    connection.query(AssertSqlSafe(format!(
        "CREATE TEMPORARY TABLE neutral_bulk (id BIGINT PRIMARY KEY, email TEXT, status TEXT, ip TEXT, amount {decimal}, note TEXT)"
    ))).statement().await?;
    let mut batch = Batch {
        users: (0..10)
            .map(|id| User {
                id,
                profile: Profile {
                    email: format!("user-{id}' -- {{untrusted}}"),
                },
                status: if id % 2 == 0 {
                    ContactStatus::PendingReview
                } else {
                    ContactStatus::Active
                },
                ip: std::net::IpAddr::V4(std::net::Ipv4Addr::new(192, 0, 2, id as u8 + 1)),
                amount: format!("{id}.25").parse().unwrap(),
                note: if id % 3 == 0 { None } else { Some(format!("note-{id}")) },
            })
            .collect(),
    };
    let query = db::query!(
        connection,
        "INSERT INTO neutral_bulk (id, email, status, ip, amount, note) VALUES {...batch.users(id, profile.email, status, ip, amount, note)}"
    );
    batch.users[0].profile.email.clear();
    assert_eq!(query.insert().await?.rows_affected(), 10);
    assert_eq!(batch.users.len(), 10);
    let rows = connection
        .query("SELECT * FROM neutral_bulk ORDER BY id")
        .select()
        .await?;
    assert_eq!(rows.len(), 10);
    for (id, row) in rows.iter().enumerate() {
        assert_eq!(row.try_get::<u32>("id")?, id as u32);
        assert_eq!(row.try_get::<String>("email")?, format!("user-{id}' -- {{untrusted}}"));
        assert_eq!(
            row.try_get::<String>("status")?,
            if id % 2 == 0 { "pending_review" } else { "enabled" }
        );
        assert_eq!(
            row.try_get::<std::net::IpAddr>("ip")?,
            format!("192.0.2.{}", id + 1).parse::<std::net::IpAddr>()?
        );
        assert_eq!(
            row.try_get::<Decimal>("amount")?,
            format!("{id}.25").parse::<Decimal>()?
        );
        assert_eq!(
            row.try_get::<Option<String>>("note")?,
            if id % 3 == 0 { None } else { Some(format!("note-{id}")) }
        );
    }

    let mut tx = connection.begin().await?;
    tx.query("DELETE FROM neutral_bulk").delete().await?;
    let pairs = [(51_i64, String::from("left")), (29, String::from("right"))];
    let other = [(73_i64, String::from("tail"))];
    let before = 11_i64;
    let after = 97_i64;
    assert_eq!(db::query!(tx,
        "INSERT INTO neutral_bulk (id, email) VALUES ({before}, 'before'), {...pairs(0, 1)}, {...other(0, 1)}, ({after}, 'after')"
    ).insert().await?.rows_affected(), 5);
    let result = tx
        .query("SELECT id, email FROM neutral_bulk ORDER BY id")
        .select()
        .await?;
    let expected = [(11, "before"), (29, "right"), (51, "left"), (73, "tail"), (97, "after")];
    assert_eq!(result.len(), expected.len());
    for (row, (id, email)) in result.iter().zip(expected) {
        assert_eq!(row.try_get::<i64>("id")?, id);
        assert_eq!(row.try_get::<String>("email")?, email);
    }
    let empty = batch.users[..0].as_ref();
    let error = tokio::time::timeout(
        Duration::from_secs(1),
        db::query!(
            connection,
            "INSERT INTO neutral_bulk (id, email) VALUES {...empty(id, profile.email)}"
        )
        .insert(),
    )
    .await?
    .unwrap_err();
    assert!(matches!(
        error.downcast_ref::<DatabaseError>(),
        Some(DatabaseError::Encode(_))
    ));
    tx.rollback().await?;
    assert_eq!(
        connection
            .query("SELECT COUNT(*) FROM neutral_bulk")
            .scalar::<i64>()
            .await?,
        Some(10)
    );
    Ok(())
}

#[derive(Deserialize, Serialize, Validate)]
struct NewContact {
    #[validate(required)]
    id: u32,
    #[validate(required)]
    status: ContactStatus,
    optional_status: Option<ContactStatus>,
    #[validate(required)]
    ip: std::net::IpAddr,
    #[validate(required)]
    ipv4: std::net::Ipv4Addr,
    #[validate(required)]
    ipv6: std::net::Ipv6Addr,
    optional_ip: Option<std::net::IpAddr>,
}

impl ValidatesRequest for NewContact {
    async fn authorize(_: &laravel::http::Request) -> laravel::Result<bool> {
        Ok(true)
    }
}

async fn validated_contact_contract(definition: ConnectionConfig) -> laravel::Result<()> {
    let app = Application::configure().replace_env(Env::default())
        .with_config(move |config, _| {
            config.database.default = "primary".into();
            config.database.connections.insert("primary".into(), definition);
        })
        .with_routing(|routing, _| {
            routing.api(|router: &mut Router| {
                router.post("/contacts", |Valid(input): Valid<NewContact>| async {
                    db::query!("INSERT INTO neutral_contacts VALUES ({input.id}, {input.status}, {input.optional_status}, {input.ip}, {input.ipv4}, {input.ipv6}, {input.optional_ip})")
                        .insert().await?;
                    Ok::<_, laravel::Error>((StatusCode::CREATED, Json(input)))
                });
            });
        }).create();
    let connection = app.resolve::<DatabaseManager>().await.default_connection()?;
    connection.query("CREATE TEMPORARY TABLE neutral_contacts (id BIGINT PRIMARY KEY, status TEXT, optional_status TEXT, ip TEXT, ipv4 TEXT, ipv6 TEXT, optional_ip TEXT)")
        .statement().await?;
    let input = json!({
        "id": 1, "status": "pending_review", "optional_status": "enabled",
        "ip": "2001:db8::42", "ipv4": "192.0.2.7", "ipv6": "2001:db8::99", "optional_ip": null,
    });
    app.post("/api/contacts")
        .json(&input)
        .await
        .assert_created()
        .assert_json(input.clone());
    app.post("/api/contacts")
        .form([
            ("id", "2"),
            ("status", "old-active"),
            ("ip", "192.0.2.8"),
            ("ipv4", "192.0.2.7"),
            ("ipv6", "2001:db8::99"),
        ])
        .await
        .assert_created()
        .assert_json_path("status", "enabled");

    let rows = connection
        .query("SELECT * FROM neutral_contacts ORDER BY id")
        .select()
        .await?;
    let statuses = [ContactStatus::PendingReview, ContactStatus::Active];
    for (index, row) in rows.iter().enumerate() {
        assert_eq!(row.try_get::<ContactStatus>("status")?, statuses[index]);
        assert_eq!(row.try_get::<String>("status")?, ["pending_review", "enabled"][index]);
        assert_eq!(
            row.try_get::<Option<ContactStatus>>("optional_status")?,
            if index == 0 { Some(ContactStatus::Active) } else { None }
        );
        assert_eq!(
            row.try_get::<std::net::IpAddr>("ip")?,
            ["2001:db8::42", "192.0.2.8"][index].parse::<std::net::IpAddr>()?
        );
        assert_eq!(
            row.try_get::<std::net::Ipv4Addr>("ipv4")?,
            "192.0.2.7".parse::<std::net::Ipv4Addr>()?
        );
        assert_eq!(
            row.try_get::<std::net::Ipv6Addr>("ipv6")?,
            "2001:db8::99".parse::<std::net::Ipv6Addr>()?
        );
        assert_eq!(row.try_get::<Option<std::net::IpAddr>>("optional_ip")?, None);
    }
    assert!(rows[1].try_get::<ContactStatus>("optional_status").is_err());
    assert!(rows[0].try_get::<std::net::Ipv4Addr>("ip").is_err());
    assert!(rows[1].try_get::<std::net::Ipv6Addr>("ip").is_err());
    for (field, value) in [
        ("status", "unknown"),
        ("ip", "invalid"),
        ("ipv4", "2001:db8::1"),
        ("ipv6", "192.0.2.1"),
    ] {
        let mut invalid = input.clone();
        invalid["id"] = json!(3);
        invalid[field] = json!(value);
        app.post("/api/contacts").json(invalid).await.assert_status(422);
    }
    assert_eq!(
        db::query!(
            connection,
            "SELECT COUNT(*) FROM neutral_contacts WHERE status IN ({...statuses})"
        )
        .scalar::<i64>()
        .await?,
        Some(2)
    );
    assert_eq!(
        db::query!(connection, "SELECT {statuses}")
            .scalar::<serde_json::Value>()
            .await?,
        Some(json!(["pending_review", "enabled"]))
    );
    let ips = ["2001:db8::42".parse::<std::net::IpAddr>()?, "192.0.2.8".parse()?];
    assert_eq!(
        db::query!(
            connection,
            "SELECT COUNT(*) FROM neutral_contacts WHERE ip IN ({...ips})"
        )
        .scalar::<i64>()
        .await?,
        Some(2)
    );
    assert_eq!(
        db::query!(connection, "SELECT {ips}")
            .scalar::<serde_json::Value>()
            .await?,
        Some(json!(["2001:db8::42", "192.0.2.8"]))
    );
    let alias = connection
        .query("SELECT 'old-active'")
        .scalar::<ContactStatus>()
        .await?;
    assert_eq!(alias, Some(ContactStatus::Active));
    assert!(
        connection
            .query("SELECT 'unknown'")
            .scalar::<ContactStatus>()
            .await
            .is_err()
    );
    assert!(
        connection
            .query("SELECT 'invalid'")
            .scalar::<std::net::IpAddr>()
            .await
            .is_err()
    );

    let mut tx = connection.begin().await?;
    let status = ContactStatus::Active;
    let ip: std::net::IpAddr = "192.0.2.42".parse()?;
    let updated = db::query!(tx, "UPDATE neutral_contacts SET status = {status}, optional_ip = {ip}")
        .update()
        .await?;
    assert_eq!(updated, 2);
    let row = tx
        .query("SELECT status, optional_ip FROM neutral_contacts WHERE id = 1")
        .select_one()
        .await?
        .unwrap();
    assert_eq!(row.try_get::<ContactStatus>("status")?, ContactStatus::Active);
    assert_eq!(row.try_get::<Option<std::net::IpAddr>>("optional_ip")?, Some(ip));
    tx.rollback().await?;
    assert_eq!(
        connection
            .query("SELECT COUNT(*) FROM neutral_contacts WHERE optional_ip IS NOT NULL")
            .scalar::<i64>()
            .await?,
        Some(0)
    );

    #[derive(Serialize, Deserialize, laravel::Enum)]
    #[serde(tag = "type")]
    enum StructuredStatus {
        Active,
    }
    #[derive(Serialize, Deserialize, laravel::Enum)]
    enum UnserializableStatus {
        #[serde(skip_serializing)]
        Hidden,
    }
    let structured = StructuredStatus::Active;
    let unserializable = UnserializableStatus::Hidden;
    let tx = connection.begin().await?;
    for query in [
        db::query!(connection, "SELECT {structured}"),
        db::query!(connection, "SELECT {unserializable}"),
    ] {
        let error = tokio::time::timeout(Duration::from_secs(1), query.select())
            .await?
            .unwrap_err();
        assert!(matches!(
            error.downcast_ref::<DatabaseError>(),
            Some(DatabaseError::Encode(_))
        ));
    }
    tx.rollback().await?;
    connection.close().await;
    Ok(())
}

async fn validated_payment_contract(definition: ConnectionConfig) -> laravel::Result<()> {
    let app = Application::configure().replace_env(Env::default())
        .with_config(move |config, _| {
            config.database.default = "primary".into();
            config.database.connections.insert("primary".into(), definition);
        })
        .with_routing(|routing, _| {
            routing.api(|router: &mut Router| {
                router.post("/payments", |Valid(input): Valid<NewPayment>| async {
                    db::query!("INSERT INTO neutral_payments VALUES ({input.id}, {input.amount}, {input.optional_amount}, {input.quantity}, {input.optional_quantity})")
                        .insert().await?;
                    Ok::<_, laravel::Error>((StatusCode::CREATED, Json(input)))
                });
            });
        }).create();
    let connection = app.resolve::<DatabaseManager>().await.default_connection()?;
    let decimal = match connection.driver() {
        Driver::Postgres => "NUMERIC",
        Driver::MySql | Driver::MariaDb => "DECIMAL(60,30)",
        Driver::Sqlite => "TEXT",
    };
    connection.query(AssertSqlSafe(format!(
        "CREATE TEMPORARY TABLE neutral_payments (id BIGINT PRIMARY KEY, amount {decimal}, optional_amount {decimal}, quantity BIGINT, optional_quantity BIGINT)"
    ))).statement().await?;
    for (id, body) in [
        (
            1_u32,
            r#"{"id":1,"amount":12345678901234567890.99,"optional_amount":7.10,"quantity":4294967295,"optional_quantity":null}"#,
        ),
        (
            2,
            r#"{"id":2,"amount":"12345678901234567890.99","optional_amount":null,"quantity":4294967295,"optional_quantity":4294967295}"#,
        ),
    ] {
        app.post("/api/payments")
            .header("content-type", "application/json")
            .body(body)
            .await
            .assert_created()
            .assert_json(json!({
                "id":id, "amount":"12345678901234567890.99", "quantity":4294967295_u32,
                "optional_amount": if id == 1 { json!("7.10") } else { json!(null) },
                "optional_quantity": if id == 1 { json!(null) } else { json!(4294967295_u32) },
            }));
        let row = db::query!(connection, "SELECT * FROM neutral_payments WHERE id = {id}")
            .select_one()
            .await?
            .unwrap();
        assert_eq!(
            row.try_get::<Decimal>("amount")?,
            "12345678901234567890.99".parse::<Decimal>()?
        );
        assert_eq!(row.try_get::<u32>("quantity")?, u32::MAX);
        assert_eq!(
            row.try_get::<Option<Decimal>>("optional_amount")?,
            if id == 1 { Some("7.10".parse()?) } else { None }
        );
        assert_eq!(
            row.try_get::<Option<u64>>("optional_quantity")?,
            if id == 1 { None } else { Some(4294967295) }
        );
    }
    app.post("/api/payments")
        .form([("id", "3"), ("amount", "0.10"), ("quantity", "65536")])
        .await
        .assert_created()
        .assert_json_path("amount", "0.10");
    for body in [
        r#"{"id":4,"amount":0.10000000000000001,"quantity":1}"#,
        r#"{"id":4,"amount":"invalid","quantity":1}"#,
        r#"{"id":4,"amount":"12.34","quantity":-1}"#,
        r#"{"id":4,"amount":"12.34","quantity":4294967296}"#,
    ] {
        app.post("/api/payments")
            .header("content-type", "application/json")
            .body(body)
            .await
            .assert_status(422);
    }
    assert_eq!(
        connection
            .query("SELECT COUNT(*) FROM neutral_payments")
            .scalar::<u32>()
            .await?,
        Some(3)
    );
    connection.close().await;
    Ok(())
}

async fn json_and_identifier_contract(connection: &Connection) -> laravel::Result<()> {
    #[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize, db::Json)]
    struct Preferences {
        theme: String,
        notifications: bool,
    }
    struct User {
        id: uuid::Uuid,
        ulid: laravel::str::Ulid,
        preferences: Preferences,
        roles: Vec<String>,
    }
    #[derive(serde::Serialize, db::Json)]
    struct Envelope<'a, T> {
        label: &'a str,
        value: T,
    }
    let (uuid_type, json_type) = match connection.driver() {
        Driver::Postgres => ("UUID", "JSONB"),
        Driver::MySql | Driver::MariaDb => ("VARCHAR(36)", "JSON"),
        Driver::Sqlite => ("TEXT", "TEXT"),
    };
    connection.query(AssertSqlSafe(format!(
        "CREATE TEMPORARY TABLE neutral_json (id {uuid_type}, ulid VARCHAR(26), preferences {json_type}, roles {json_type})"
    ))).statement().await?;
    let mut user = User {
        id: "550e8400-e29b-41d4-a716-446655440000".parse()?,
        ulid: "01ARZ3NDEKTSV4RRFFQ69G5FAV".parse()?,
        preferences: Preferences {
            theme: "é' OR 1=1 --".into(),
            notifications: false,
        },
        roles: vec!["admin".into(), "editor".into()],
    };
    let query = db::query!(
        connection,
        "INSERT INTO neutral_json VALUES ({user.id}, {user.ulid}, {user.preferences}, {user.roles})"
    );
    user.roles.push("author".into());
    query.insert().await?;
    let row = db::query!(connection, "SELECT * FROM neutral_json WHERE id = {user.id}")
        .select_one()
        .await?
        .unwrap();
    assert_eq!(row.try_get::<uuid::Uuid>("id")?, user.id);
    assert_eq!(row.try_get::<laravel::str::Ulid>("ulid")?, user.ulid);
    assert_eq!(row.try_get::<String>("ulid")?, "01arz3ndektsv4rrffq69g5fav");
    let uppercase = "01ARZ3NDEKTSV4RRFFQ69G5FAV";
    assert_eq!(
        db::query!(connection, "SELECT {uppercase}")
            .scalar::<laravel::str::Ulid>()
            .await?,
        Some(user.ulid)
    );
    assert_eq!(row.try_get::<db::Json<Preferences>>("preferences")?.0, user.preferences);
    assert_eq!(row.try_get::<Preferences>("preferences")?, user.preferences);
    assert_eq!(
        row.try_get::<Option<Preferences>>("preferences")?,
        Some(user.preferences.clone())
    );
    assert_eq!(
        row.try_get::<serde_json::Value>("roles")?,
        serde_json::json!(["admin", "editor"])
    );
    assert_eq!(
        db::query!(connection, "SELECT {user.preferences.theme} IN ({...user.roles})")
            .scalar::<bool>()
            .await?,
        Some(false)
    );

    let envelope = Envelope {
        label: "borrowed",
        value: &user.preferences,
    };
    let empty = Vec::<String>::new();
    let nested = vec![vec![1_i32, 7], vec![]];
    let optional = vec![Some("one"), None];
    let slice = &["left", "right"][..];
    for (value, expected) in [
        (
            Into::<db::Value<'_>>::into(&envelope),
            serde_json::json!({"label":"borrowed", "value": {"theme":"é' OR 1=1 --", "notifications":false}}),
        ),
        ((&empty).into(), serde_json::json!([])),
        ((&nested).into(), serde_json::json!([[1, 7], []])),
        ((&optional).into(), serde_json::json!(["one", null])),
        ((&slice).into(), serde_json::json!(["left", "right"])),
    ] {
        assert_eq!(
            db::query!(connection, "SELECT {value}")
                .scalar::<serde_json::Value>()
                .await?,
            Some(expected)
        );
    }
    let json_null = serde_json::Value::Null;
    let sql_null = None::<Vec<String>>;
    let null_struct = None::<Preferences>;
    let null_uuid = None::<uuid::Uuid>;
    let null_ulid = None::<laravel::str::Ulid>;
    let row = db::query!(
        connection,
        "SELECT {json_null}, {sql_null}, {null_struct}, {null_uuid}, {null_ulid}"
    )
    .select_one()
    .await?
    .unwrap();
    assert_eq!(
        row.try_get::<Option<serde_json::Value>>(0_usize)?,
        Some(serde_json::Value::Null)
    );
    assert_eq!(row.try_get::<Option<serde_json::Value>>(1_usize)?, None);
    assert_eq!(row.try_get::<Option<db::Json<Preferences>>>(2_usize)?, None);
    assert_eq!(row.try_get::<Option<uuid::Uuid>>(3_usize)?, None);
    assert_eq!(row.try_get::<Option<laravel::str::Ulid>>(4_usize)?, None);
    let explicit = db::Json(vec![0_u8, 255]);
    assert_eq!(
        db::query!(connection, "SELECT {explicit}")
            .scalar::<serde_json::Value>()
            .await?,
        Some(serde_json::json!([0, 255]))
    );
    let invalid = "not an identifier";
    assert!(
        db::query!(connection, "SELECT {invalid}")
            .scalar::<uuid::Uuid>()
            .await
            .is_err()
    );
    assert!(
        db::query!(connection, "SELECT {invalid}")
            .scalar::<laravel::str::Ulid>()
            .await
            .is_err()
    );
    assert!(
        db::query!(connection, "SELECT {invalid}")
            .scalar::<serde_json::Value>()
            .await
            .is_err()
    );

    #[derive(db::Json)]
    struct InvalidJson;
    impl serde::Serialize for InvalidJson {
        fn serialize<S: serde::Serializer>(&self, _: S) -> Result<S::Ok, S::Error> {
            Err(serde::ser::Error::custom("deliberate JSON failure"))
        }
    }
    let invalid = InvalidJson;
    let mut tx = connection.begin().await?;
    let error = tokio::time::timeout(
        Duration::from_secs(1),
        db::query!(connection, "INSERT INTO neutral_json (preferences) VALUES ({invalid})").insert(),
    )
    .await?
    .unwrap_err();
    assert!(matches!(
        error.downcast_ref::<DatabaseError>(),
        Some(DatabaseError::Encode(_))
    ));
    assert_eq!(
        tx.query("SELECT COUNT(*) FROM neutral_json").scalar::<i64>().await?,
        Some(1)
    );
    db::query!(
        tx,
        "UPDATE neutral_json SET preferences = {envelope} WHERE id = {user.id}"
    )
    .update()
    .await?;
    tx.rollback().await?;

    Ok(())
}

async fn decimal_zero_scale_contract(connection: &Connection) -> laravel::Result<()> {
    let decimal_type = match connection.driver() {
        Driver::Postgres => "NUMERIC(10,2)",
        Driver::MySql | Driver::MariaDb => "DECIMAL(10,2)",
        Driver::Sqlite => "TEXT",
    };
    connection
        .query(AssertSqlSafe(format!(
            "CREATE TEMPORARY TABLE neutral_balances (id INTEGER PRIMARY KEY, amount {decimal_type} NOT NULL)"
        )))
        .statement()
        .await?;
    for (id, raw) in [(1, "0.00"), (2, "3.00"), (3, "10.50"), (4, "-0.05")] {
        let amount: Decimal = raw.parse()?;
        db::query!(connection, "INSERT INTO neutral_balances VALUES ({id}, {amount})")
            .insert()
            .await?;
    }

    #[derive(db::FromRow, Serialize)]
    struct Balance {
        id: i32,
        amount: Decimal,
    }
    let balances = connection
        .query("SELECT id, amount FROM neutral_balances ORDER BY id")
        .select_as::<Balance>()
        .await?;
    let amounts: Vec<String> = balances.iter().map(|balance| balance.amount.to_string()).collect();
    assert_eq!(amounts, ["0.00", "3.00", "10.50", "-0.05"]);
    assert_eq!(
        serde_json::to_value(&balances)?,
        json!([
            {"id": 1, "amount": "0.00"},
            {"id": 2, "amount": "3.00"},
            {"id": 3, "amount": "10.50"},
            {"id": 4, "amount": "-0.05"},
        ])
    );

    if connection.driver() != Driver::Sqlite {
        let difference = connection
            .query("SELECT amount - amount FROM neutral_balances WHERE id = 2")
            .scalar::<Decimal>()
            .await?;
        assert_eq!(difference.map(|value| value.to_string()).as_deref(), Some("0.00"));
    }

    Ok(())
}

async fn temporal_and_decimal_contract(connection: &Connection) -> laravel::Result<()> {
    let (time_type, datetime_type, timestamp_type, decimal_type) = match connection.driver() {
        Driver::Postgres => ("TIME(6)", "TIMESTAMP(6)", "TIMESTAMPTZ(6)", "NUMERIC(60,30)"),
        Driver::MySql | Driver::MariaDb => ("TIME(6)", "DATETIME(6)", "TIMESTAMP(6)", "DECIMAL(60,30)"),
        Driver::Sqlite => ("TEXT", "TEXT", "TEXT", "TEXT"),
    };
    connection.query(AssertSqlSafe(format!(
        "CREATE TEMPORARY TABLE neutral_temporal (id INTEGER PRIMARY KEY, day DATE, clock {time_type}, local {datetime_type}, instant {timestamp_type}, amount {decimal_type})"
    ))).statement().await?;
    let day: Date = "2024-02-29".parse()?;
    let clock: Time = "23:17:41.123456".parse()?;
    let local: DateTime = "1999-12-31T23:17:41.123456".parse()?;
    let instant: Timestamp = "2024-02-29T23:17:41.654321+05:30".parse()?;
    let amount: Decimal = "-123456789012345678901234567890.123456789012345678901234567890".parse()?;
    let borrowed_day = Some(&day);
    let query = db::query!(
        connection,
        "INSERT INTO neutral_temporal VALUES (1, {borrowed_day}, {clock}, {local}, {instant}, {amount})"
    );
    assert_eq!(
        amount.to_string(),
        "-123456789012345678901234567890.123456789012345678901234567890"
    );
    query.insert().await?;
    let row = connection
        .query("SELECT * FROM neutral_temporal WHERE id = 1")
        .select_one()
        .await?
        .unwrap();
    assert_eq!(row.try_get::<Date>("day")?, day);
    assert_eq!(row.try_get::<Time>("clock")?, clock);
    assert_eq!(row.try_get::<DateTime>("local")?, local);
    assert_eq!(
        row.try_get::<Timestamp>("instant")?,
        "2024-02-29T17:47:41.654321Z".parse::<Timestamp>()?
    );
    let decoded_amount = row.try_get::<Decimal>("amount")?;
    assert_eq!(decoded_amount, amount);
    assert_eq!(decoded_amount.to_string(), amount.to_string());
    assert_eq!(row.try_get::<Option<Decimal>>("amount")?, Some(amount.clone()));
    assert!(row.try_get::<f64>("amount").is_err());
    assert!(row.try_get::<Date>("amount").is_err());
    #[derive(db::FromRow)]
    struct Temporal {
        day: Date,
        clock: Time,
        local: DateTime,
        instant: Timestamp,
        amount: Decimal,
    }
    let mapped = connection
        .query("SELECT * FROM neutral_temporal WHERE id = 1")
        .select_one_as::<Temporal>()
        .await?
        .unwrap();
    assert_eq!(mapped.day, day);
    assert_eq!(mapped.clock, clock);
    assert_eq!(mapped.local, local);
    assert_eq!(mapped.instant, instant);
    assert_eq!(mapped.amount, amount);
    let borrowed = Some(&amount);
    db::query!(
        connection,
        "UPDATE neutral_temporal SET amount = {borrowed} WHERE id = 1"
    )
    .update()
    .await?;
    assert_eq!(
        connection
            .query("SELECT amount FROM neutral_temporal WHERE id = 1")
            .scalar::<Decimal>()
            .await?,
        Some(amount)
    );

    let day = None::<Date>;
    let clock = None::<Time>;
    let local = None::<DateTime>;
    let instant = None::<Timestamp>;
    let amount = None::<Decimal>;
    let mut tx = connection.begin().await?;
    db::query!(
        tx,
        "INSERT INTO neutral_temporal VALUES (2, {day}, {clock}, {local}, {instant}, {amount})"
    )
    .insert()
    .await?;
    tx.commit().await?;
    let row = connection
        .query("SELECT * FROM neutral_temporal WHERE id = 2")
        .select_one()
        .await?
        .unwrap();
    assert_eq!(row.try_get::<Option<Date>>("day")?, None);
    assert_eq!(row.try_get::<Option<Time>>("clock")?, None);
    assert_eq!(row.try_get::<Option<DateTime>>("local")?, None);
    assert_eq!(row.try_get::<Option<Timestamp>>("instant")?, None);
    assert_eq!(row.try_get::<Option<Decimal>>("amount")?, None);
    assert!(row.try_get::<Timestamp>("instant").is_err());
    assert!(row.try_get::<Decimal>("amount").is_err());

    let past: Timestamp = "1969-12-31T23:59:59.123456Z".parse()?;
    let result = db::query!(connection, "SELECT {past} AS before_epoch")
        .scalar::<Timestamp>()
        .await;
    if matches!(connection.driver(), Driver::MySql | Driver::MariaDb) && mariadb(connection).await? {
        assert!(result.is_err(), "MariaDB reads a TIMESTAMP before the epoch as NULL");
    } else {
        assert_eq!(result?, Some(past));
    }
    let precise: DateTime = "1999-12-31T23:59:59.123456789".parse()?;
    // Every database stores the bind truncated to the connection's microseconds, where PostgreSQL...
    // would round it and SQLite would keep nanoseconds...
    let expected: DateTime = "1999-12-31T23:59:59.123456".parse()?;
    assert_eq!(
        db::query!(connection, "SELECT {precise} AS fractional_datetime")
            .scalar::<DateTime>()
            .await?,
        Some(expected)
    );
    if connection.driver() == Driver::Sqlite {
        // SQLite compares and sorts the text Laravel writes, so rows written earlier depend on it staying the same...
        let row = connection
            .query("SELECT day, clock, local, instant FROM neutral_temporal WHERE id = 1")
            .select_one()
            .await?
            .unwrap();
        assert_eq!(row.try_get::<String>("day")?, "2024-02-29");
        assert_eq!(row.try_get::<String>("clock")?, "23:17:41.123456");
        assert_eq!(row.try_get::<String>("local")?, "1999-12-31 23:17:41.123456");
        assert_eq!(row.try_get::<String>("instant")?, "2024-02-29T17:47:41.654321+00:00");
        let on_the_second: DateTime = "2024-02-29T10:00:00".parse()?;
        let half_second: Timestamp = "-000001-03-04T01:02:03.5Z".parse()?;
        let row = db::query!(connection, "SELECT {on_the_second}, {half_second}")
            .select_one()
            .await?
            .unwrap();
        assert_eq!(row.try_get::<String>(0_usize)?, "2024-02-29 10:00:00");
        assert_eq!(row.try_get::<String>(1_usize)?, "-0001-03-04T01:02:03.500+00:00");
        assert_eq!(row.try_get::<Timestamp>(1_usize)?, half_second);
        // A timestamp applies an offset, and a datetime keeps the time as written...
        for (text, timestamp, datetime) in [
            ("2024-02-29 10:00", "2024-02-29T10:00:00Z", "2024-02-29T10:00:00"),
            (
                "2024-02-29T10:00:00.5+05:30",
                "2024-02-29T04:30:00.5Z",
                "2024-02-29T10:00:00.5",
            ),
            (
                "2024-02-29 10:00:00-0800",
                "2024-02-29T18:00:00Z",
                "2024-02-29T10:00:00",
            ),
        ] {
            let row = db::query!(connection, "SELECT {text}").select_one().await?.unwrap();
            assert_eq!(row.try_get::<Timestamp>(0_usize)?, timestamp.parse()?);
            assert_eq!(row.try_get::<DateTime>(0_usize)?, datetime.parse()?);
        }
        for (julian, expected) in [
            (2440587.5 - 1.0 / 65536.0, "1969-12-31T23:59:58.681640625Z"),
            (2440587.5 + 1.0 / 65536.0, "1970-01-01T00:00:01.318359375Z"),
            (-0.25, "-004713-11-24T06:00:00Z"),
            (0.25, "-004713-11-24T18:00:00Z"),
        ] {
            let expected: Timestamp = expected.parse()?;
            let row = db::query!(connection, "SELECT {julian}").select_one().await?.unwrap();
            assert_eq!(row.try_get::<Timestamp>(0_usize)?, expected);
            assert_eq!(
                row.try_get::<DateTime>(0_usize)?,
                expected.to_zoned_datetime(jiff::tz::TimeZone::UTC).datetime()
            );
        }
        for sql in ["SELECT 1e999", "SELECT -1e999", "SELECT 1e100", "SELECT -1e100"] {
            let row = connection.query(AssertSqlSafe(sql)).select_one().await?.unwrap();
            assert!(row.try_get::<Timestamp>(0_usize).is_err());
            assert!(row.try_get::<DateTime>(0_usize).is_err());
        }
        let row = connection.query("SELECT -1").select_one().await?.unwrap();
        assert_eq!(row.try_get::<Timestamp>(0_usize)?, "1969-12-31T23:59:59Z".parse()?);
        assert_eq!(row.try_get::<DateTime>(0_usize)?, "1969-12-31T23:59:59".parse()?);
        assert!(
            connection
                .query("SELECT '2016-12-31T23:59:60Z'")
                .scalar::<Timestamp>()
                .await
                .is_err()
        );
        assert_eq!(
            connection.query("SELECT 0.1").scalar::<Decimal>().await?,
            Some("0.1".parse::<Decimal>()?)
        );
        for (sql, expected) in [
            ("SELECT 19.99 + 0.20", "20.19"),
            ("SELECT 0.1 + 0.2", "0.3"),
            ("SELECT 19.99 + 0.01", "20"),
            ("SELECT 0.00001", "0.00001"),
            ("SELECT -0.0", "0"),
            ("SELECT 1e20", "100000000000000000000"),
        ] {
            let decoded = connection.query(AssertSqlSafe(sql)).scalar::<Decimal>().await?.unwrap();
            assert_eq!(decoded, expected.parse::<Decimal>()?, "{sql}");
            assert_eq!(decoded.to_string(), expected, "{sql}");
        }
        for sql in ["SELECT 1e999", "SELECT -1e999"] {
            assert!(
                connection.query(AssertSqlSafe(sql)).scalar::<Decimal>().await.is_err(),
                "{sql}"
            );
        }
        assert!(
            connection
                .query("SELECT 'not a decimal'")
                .scalar::<Decimal>()
                .await
                .is_err()
        );
        assert!(connection.query("SELECT '2024-02-30'").scalar::<Date>().await.is_err());
    }

    Ok(())
}

#[tokio::test]
async fn neutral_sqlite_queries_and_transactions() -> laravel::Result<()> {
    primitive_and_transaction_contract(
        DatabaseManager::new(&Database::default(), "/tmp").connect(definition("sqlite::memory:"))?,
    )
    .await
}

#[cfg(feature = "database-postgres")]
#[tokio::test]
#[ignore = "requires LARAVEL_TEST_POSTGRES_URL pointing to a disposable database"]
async fn neutral_postgres_queries_and_transactions() -> laravel::Result<()> {
    let manager = DatabaseManager::new(&Database::default(), "/tmp");
    let config = definition(std::env::var("LARAVEL_TEST_POSTGRES_URL")?);
    let connection = manager.connect(config.clone())?;
    assert_eq!(connection.driver(), Driver::Postgres);
    let row = connection
        .query("SELECT 17::int4 AS id, now() AS unsupported")
        .select_one()
        .await?
        .unwrap();
    assert_eq!(row.try_get::<i64>("id")?, 17);
    assert!(row.try_get::<String>("unsupported").is_err());
    for sql in [
        "SELECT 'infinity'::date",
        "SELECT '-infinity'::date",
        "SELECT '50000-01-01'::date",
    ] {
        assert!(connection.query(AssertSqlSafe(sql)).scalar::<Date>().await.is_err());
    }
    for sql in [
        "SELECT 'infinity'::timestamp",
        "SELECT '-infinity'::timestamp",
        "SELECT '294000-01-01'::timestamp",
    ] {
        assert!(connection.query(AssertSqlSafe(sql)).scalar::<DateTime>().await.is_err());
    }
    assert!(
        connection
            .query("SELECT 'infinity'::timestamptz")
            .scalar::<Timestamp>()
            .await
            .is_err()
    );
    assert!(
        connection
            .query("SELECT '24:00:00'::time")
            .scalar::<Time>()
            .await
            .is_err()
    );
    assert!(
        connection
            .query("SELECT 'NaN'::numeric")
            .scalar::<Decimal>()
            .await
            .is_err()
    );
    connection
        .query("CREATE TEMPORARY TABLE neutral_prices (id INTEGER PRIMARY KEY, price NUMERIC(8, 2) NOT NULL)")
        .statement()
        .await?;
    for (id, raw) in [(1, "152.94"), (2, "99.50"), (3, "2.00"), (4, "0.00"), (5, "-0.05")] {
        let price: Decimal = raw.parse()?;
        db::query!(connection, "INSERT INTO neutral_prices VALUES ({id}, {price})")
            .insert()
            .await?;
    }
    let rows: Vec<(i32, Decimal)> = connection
        .query("SELECT id, price FROM neutral_prices ORDER BY id")
        .select_as()
        .await?;
    let formatted: Vec<(i32, String, i64)> = rows
        .into_iter()
        .map(|(id, p)| (id, p.to_string(), p.fractional_digit_count()))
        .collect();
    assert_eq!(
        formatted,
        vec![
            (1, "152.94".to_string(), 2),
            (2, "99.50".to_string(), 2),
            (3, "2.00".to_string(), 2),
            (4, "0.00".to_string(), 2),
            (5, "-0.05".to_string(), 2),
        ]
    );
    assert_eq!(
        connection
            .query("SELECT SUM(price) FROM neutral_prices")
            .scalar::<Decimal>()
            .await?
            .unwrap()
            .to_string(),
        "254.39"
    );
    assert_eq!(
        connection
            .query("SELECT 0.1")
            .scalar::<Decimal>()
            .await?
            .unwrap()
            .to_string(),
        "0.1"
    );
    assert_eq!(
        connection
            .query("SELECT 10000::numeric")
            .scalar::<Decimal>()
            .await?
            .unwrap()
            .to_string(),
        "10000"
    );
    connection.close().await;
    primitive_and_transaction_contract(manager.connect(config)?).await
}

#[cfg(feature = "database-mysql")]
#[tokio::test]
#[ignore = "requires LARAVEL_TEST_MYSQL_URL pointing to a disposable database"]
async fn neutral_mysql_queries_and_transactions() -> laravel::Result<()> {
    let manager = DatabaseManager::new(&Database::default(), "/tmp");
    let config = definition(std::env::var("LARAVEL_TEST_MYSQL_URL")?);
    let connection = manager.connect(config.clone())?;
    let row = connection
        .query("SELECT CAST(18446744073709551615 AS UNSIGNED) AS id, CURRENT_TIMESTAMP AS unsupported")
        .select_one()
        .await?
        .unwrap();
    assert!(row.try_get::<i64>("id").is_err());
    assert!(row.try_get::<String>("unsupported").is_err());
    for sql in [
        "SELECT CAST('-01:02:03.123456' AS TIME(6))",
        "SELECT CAST('24:00:00' AS TIME(6))",
        "SELECT CAST('25:02:03' AS TIME(6))",
    ] {
        assert!(connection.query(AssertSqlSafe(sql)).scalar::<Time>().await.is_err());
    }
    assert_eq!(
        connection
            .query("SELECT CAST('01:02:03.123456' AS TIME(6))")
            .scalar::<Time>()
            .await?,
        Some("01:02:03.123456".parse()?)
    );
    connection.close().await;
    primitive_and_transaction_contract(manager.connect(config)?).await
}

#[tokio::test]
async fn default_macros_share_typed_pools_capture_identity_and_isolate_scoped_defaults() -> laravel::Result<()> {
    let app = Application::configure()
        .replace_env(Env::default())
        .with_config(|config, _| {
            config.database.default = "primary".into();
            for name in ["primary", "reporting"] {
                config
                    .database
                    .connections
                    .insert(name.into(), definition("sqlite::memory:"));
            }
        })
        .create();
    let manager = app.resolve::<DatabaseManager>().await;
    let primary = manager.default_connection()?;
    for (name, value) in [("primary", 17), ("reporting", 29)] {
        let connection = manager.connection(name)?;
        connection
            .query("CREATE TABLE records (value INTEGER)")
            .statement()
            .await?;
        db::query!(connection, "INSERT INTO records VALUES ({value})")
            .insert()
            .await?;
    }
    assert_eq!(
        primary.query("SELECT value FROM records").scalar::<i64>().await?,
        Some(17)
    );
    app.scope(async || {
        let captured = db::query!("SELECT value FROM records");
        db::using_connection("reporting", async {
            assert_eq!(captured.scalar::<i64>().await?, Some(17));
            assert_eq!(db::query!("SELECT value FROM records").scalar::<i64>().await?, Some(29));
            Ok::<_, laravel::Error>(())
        })
        .await?;
        let branch = |name, expected| async move {
            db::using_connection(name, async move {
                tokio::task::yield_now().await;
                assert_eq!(db::default_connection()?.name(), name);
                assert_eq!(
                    db::query!("SELECT value FROM records").scalar::<i64>().await?,
                    Some(expected)
                );
                Ok::<_, laravel::Error>(())
            })
            .await
        };
        let (primary, reporting) = tokio::join!(branch("primary", 17), branch("reporting", 29));
        primary?;
        reporting?;
        let connection = db::default_connection()?;
        let mut tx = connection.begin().await?;
        assert_eq!(tx.query("SELECT value FROM records").scalar::<i64>().await?, Some(17));
        assert!(
            tokio::time::timeout(
                Duration::from_millis(20),
                db::query!("SELECT value FROM records").scalar::<i64>(),
            )
            .await
            .is_err(),
            "a default query must not borrow the transaction's only lease"
        );
        tx.rollback().await?;
        connection.set_record_modification_state(true);
        assert!(connection.has_modified_records());
        Ok::<_, laravel::Error>(())
    })
    .await?;
    app.scope(async || {
        assert!(!db::default_connection().unwrap().has_modified_records());
    })
    .await;
    manager.add_connection("primary", definition("sqlite::memory:"));
    assert_eq!(
        primary.query("SELECT value FROM records").scalar::<i64>().await?,
        Some(17)
    );
    assert!(
        manager
            .default_connection()?
            .query("SELECT value FROM records")
            .select()
            .await
            .is_err()
    );
    assert!(manager.connection("missing").is_err());
    manager.add_connection("unsupported", definition("unknown://credentials-must-not-leak"));
    assert!(
        !manager
            .connection("unsupported")
            .unwrap_err()
            .to_string()
            .contains("credentials")
    );

    Ok(())
}
