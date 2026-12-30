use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use laravel::Application;
use laravel::config::Env;
use laravel::config::database::ConnectionConfig;
use laravel::container::Inject;
use laravel::db::{self, Driver, col};
use laravel::event::{self, Event};
use tokio::sync::Notify;

use crate::support::TempDir;

#[derive(Event)]
struct OrderPlaced {
    id: i64,
}

#[derive(Event)]
#[cfg(any())]
struct Excluded(DoesNotExist);

struct OrderAudited {
    id: i64,
}

#[derive(Event)]
struct ReportFiled {
    id: i64,
}

#[derive(Default)]
struct Records {
    values: Mutex<Vec<String>>,
    notify: Notify,
}

impl Records {
    fn push(&self, value: impl Into<String>) {
        self.values.lock().unwrap().push(value.into());
        self.notify.notify_one();
    }

    fn all(&self) -> Vec<String> {
        self.values.lock().unwrap().clone()
    }
}

fn configure() -> laravel::foundation::ApplicationBuilder {
    Application::configure()
        .replace_env(Env::default())
        .with_config(|config, _| {
            let mut connection = ConnectionConfig::new("sqlite::memory:");
            connection.max_connections = 1;
            config.database.default = "primary".into();
            config.database.connections.insert("primary".into(), connection);
        })
        .with_services(|services| {
            services.instance(Records::default());
        })
}

fn application() -> Application {
    configure()
        .with_events(|events, _| {
            events.listen(record_order);
            events.listen_at_dispatch(|event: Event<OrderAudited>, records: Inject<Records>| async move {
                records.push(format!("audited {}", event.id));
            });
        })
        .create()
}

async fn record_order(event: Event<OrderPlaced>, records: Inject<Records>) -> laravel::Result<()> {
    let orders: Option<i64> = db::default_connection()?
        .query("SELECT COUNT(*) FROM orders WHERE id = ?")
        .bind(event.id)
        .scalar()
        .await?;
    records.push(format!("placed {} ({} stored)", event.id, orders.unwrap_or_default()));
    Ok(())
}

async fn create_orders() -> laravel::Result<()> {
    db::default_connection()?
        .query("CREATE TABLE IF NOT EXISTS orders (id INTEGER PRIMARY KEY)")
        .statement()
        .await?;
    Ok(())
}

async fn insert_and_dispatch(tx: &mut db::Transaction<'_>, id: i64) -> laravel::Result<()> {
    tx.query("INSERT INTO orders (id) VALUES (?)").bind(id).insert().await?;
    OrderPlaced { id }.dispatch().await
}

#[tokio::test]
async fn events_held_by_another_connections_transaction_dispatch_when_it_commits() -> laravel::Result<()> {
    let app = Application::configure()
        .replace_env(Env::default())
        .with_config(|config, _| {
            config.database.default = "primary".into();
            for name in ["primary", "reporting"] {
                let connection = ConnectionConfig::new("sqlite::memory:");
                config.database.connections.insert(name.into(), connection);
            }
        })
        .with_services(|services| {
            services.instance(Records::default());
        })
        .with_events(|events, _| {
            events.listen(|event: Event<ReportFiled>, records: Inject<Records>| async move {
                records.push(format!("filed {}", event.id));
            });
        })
        .create();
    let result: laravel::Result<()> = app
        .scope(async || {
            db::default_connection()?
                .transaction(async |_| {
                    db::connection("reporting")?
                        .transaction(async |_| event::dispatch(ReportFiled { id: 1 }).await)
                        .await?;
                    event::dispatch(ReportFiled { id: 2 }).await?;
                    Err(laravel::abort_with(409, "Roll back the outer transaction"))
                })
                .await
        })
        .await;
    assert!(result.is_err());
    assert_eq!(app.resolve::<Records>().await.all(), ["filed 1"]);
    Ok(())
}

#[tokio::test]
async fn savepoint_events_wait_for_the_root_and_rolled_back_savepoints_discard_theirs() -> laravel::Result<()> {
    let app = application();
    let records = app.resolve::<Records>().await;
    app.scope(async || {
        create_orders().await?;
        db::default_connection()?
            .transaction(async |tx| {
                let mut committed = tx.begin().await?;
                committed
                    .scope(async |savepoint| insert_and_dispatch(savepoint, 4).await)
                    .await?;
                committed.commit().await?;

                let mut rolled_back = tx.begin().await?;
                rolled_back
                    .scope(async |savepoint| insert_and_dispatch(savepoint, 5).await)
                    .await?;
                rolled_back.rollback().await?;
                Ok(())
            })
            .await
    })
    .await?;
    assert_eq!(records.all(), ["placed 4 (1 stored)"]);
    Ok(())
}

#[tokio::test]
async fn background_dispatch_is_scheduled_at_commit_and_discarded_on_rollback() -> laravel::Result<()> {
    let app = application();
    let records = app.resolve::<Records>().await;
    app.scope(async || {
        create_orders().await?;
        let connection = db::default_connection()?;
        let rejected: laravel::Result<()> = connection
            .transaction(async |tx| {
                tx.query("INSERT INTO orders (id) VALUES (7)").insert().await?;
                OrderPlaced { id: 7 }.dispatch_background()?;
                Err(laravel::abort_with(409, "Order rejected"))
            })
            .await;
        assert!(rejected.is_err());

        connection
            .transaction(async |tx| {
                tx.query("INSERT INTO orders (id) VALUES (8)").insert().await?;
                OrderPlaced { id: 8 }.dispatch_background()?;
                event::dispatch_background(OrderAudited { id: 8 })?;
                tokio::task::yield_now().await;
                assert!(
                    records.all().is_empty(),
                    "at_dispatch listeners wait too in the background"
                );
                Ok(())
            })
            .await
    })
    .await?;
    tokio::time::timeout(Duration::from_secs(5), async {
        while records.all().len() < 2 {
            records.notify.notified().await;
        }
    })
    .await
    .expect("background listeners run after commit");
    let mut all = records.all();
    all.sort();
    assert_eq!(all, ["audited 8", "placed 8 (1 stored)"]);
    Ok(())
}

#[tokio::test]
async fn fakes_record_events_when_the_transaction_commits() -> laravel::Result<()> {
    let app = application();
    app.scope(async || {
        create_orders().await?;
        let events = Arc::new(event::fake());
        let connection = db::default_connection()?;
        let rejected: laravel::Result<()> = connection
            .transaction(async |tx| {
                insert_and_dispatch(tx, 9).await?;
                event::dispatch_background(OrderPlaced { id: 10 })?;
                Err(laravel::abort_with(409, "Order rejected"))
            })
            .await;
        assert!(rejected.is_err());
        events.assert_nothing_dispatched();

        connection
            .transaction({
                let events = Arc::clone(&events);
                async move |tx| {
                    insert_and_dispatch(tx, 11).await?;
                    event::dispatch_background(OrderPlaced { id: 12 })?;
                    events.assert_nothing_dispatched();
                    Ok(())
                }
            })
            .await?;
        let ids: Vec<_> = events
            .dispatched::<OrderPlaced>()
            .iter()
            .map(|event| event.id)
            .collect();
        assert_eq!(ids, [11, 12]);
        Ok::<_, laravel::Error>(())
    })
    .await?;
    assert!(app.resolve::<Records>().await.all().is_empty());
    Ok(())
}

struct OrderShipped {
    id: i64,
}

#[laravel::event::listener]
async fn notify_customer(event: Event<OrderShipped>, records: Inject<Records>) {
    records.push(format!("notified {}", event.id));
}

#[laravel::event::listener(at_dispatch)]
async fn record_shipment(event: Event<OrderShipped>, records: Inject<Records>) {
    records.push(format!("shipped {}", event.id));
}

async fn ship(id: i64, outcome: laravel::Result<()>) -> laravel::Result<()> {
    db::default_connection()?
        .transaction(async move |_| {
            event::dispatch(OrderShipped { id }).await?;
            outcome
        })
        .await
}

#[tokio::test]
async fn at_dispatch_listeners_run_during_dispatch_while_the_others_wait() -> laravel::Result<()> {
    let app = configure()
        .with_events(|events, _| {
            events.listen(notify_customer);
            events.listen_at_dispatch(record_shipment);
        })
        .create();
    let records = app.resolve::<Records>().await;
    app.scope(async || {
        assert!(
            ship(1, Err(laravel::abort_with(409, "Shipment rejected")))
                .await
                .is_err()
        );
        assert_eq!(records.all(), ["shipped 1"]);

        db::default_connection()?
            .transaction({
                let records = records.clone();
                async move |_| {
                    event::dispatch(OrderShipped { id: 2 }).await?;
                    assert_eq!(records.all(), ["shipped 1", "shipped 2"]);
                    Ok(())
                }
            })
            .await?;
        assert_eq!(records.all(), ["shipped 1", "shipped 2", "notified 2"]);

        event::dispatch(OrderShipped { id: 3 }).await
    })
    .await?;
    assert_eq!(
        records.all(),
        ["shipped 1", "shipped 2", "notified 2", "notified 3", "shipped 3"]
    );
    Ok(())
}

#[tokio::test]
async fn tagged_listeners_are_discovered_with_their_transaction_timing() -> laravel::Result<()> {
    let app = configure()
        .with_events(|events, _| {
            events.discover(env!("CARGO_CRATE_NAME"));
        })
        .create();
    let records = app.resolve::<Records>().await;
    app.scope(async || {
        db::default_connection()?
            .transaction({
                let records = records.clone();
                async move |_| {
                    event::dispatch(OrderShipped { id: 4 }).await?;
                    assert_eq!(records.all(), ["shipped 4"]);
                    Ok(())
                }
            })
            .await
    })
    .await?;
    assert_eq!(records.all(), ["shipped 4", "notified 4"]);
    Ok(())
}

#[derive(Event)]
#[event(at_dispatch)]
struct StockCounted {
    name: &'static str,
}

#[tokio::test]
async fn at_dispatch_events_run_every_listener_during_dispatch() -> laravel::Result<()> {
    let app = configure()
        .with_events(|events, _| {
            events.listen(|event: Event<StockCounted>, records: Inject<Records>| async move {
                records.push(format!("counted {}", event.name));
            });
        })
        .create();
    let records = app.resolve::<Records>().await;
    let rolled_back: laravel::Result<()> = app
        .scope(async || {
            db::transaction(async |_| {
                StockCounted { name: "bolts" }.dispatch().await?;
                assert_eq!(records.all(), ["counted bolts"]);
                Err(laravel::abort_with(409, "Roll back"))
            })
            .await
        })
        .await;
    assert!(rolled_back.is_err());
    assert_eq!(records.all(), ["counted bolts"]);
    Ok(())
}

struct Order {
    name: &'static str,
}

struct Reservation {
    name: &'static str,
}

struct Rejection;

async fn stored(name: &str) -> laravel::Result<u64> {
    db::table("event_orders").filter(col("name").eq(name)).count().await
}

async fn store(name: &str) -> laravel::Result<()> {
    db::table("event_orders").insert(db::values! { name: name }).await?;
    Ok(())
}

fn contract_application(connection: ConnectionConfig) -> Application {
    Application::configure()
        .replace_env(Env::default())
        .with_config(move |config, _| {
            config.database.default = "primary".into();
            config.database.connections.insert("primary".into(), connection);
        })
        .with_services(|services| {
            services.instance(Records::default());
        })
        .with_events(|events, _| {
            events
                .listen(|order: Event<Order>, records: Inject<Records>| async move {
                    records.push(format!("{} ({} stored)", order.name, stored(order.name).await?));
                    Ok::<_, laravel::Error>(())
                })
                .listen_at_dispatch(|reservation: Event<Reservation>| async move {
                    if reservation.name == "fail" {
                        return Err(laravel::abort_with(409, "Out of stock"));
                    }
                    store(reservation.name).await
                })
                .listen(|_: Event<Rejection>| async { Err(laravel::abort_with(500, "Receipt failed")) });
        })
        .create()
}

/// Fail the current attempt of a retrying transaction with an error that the driver retries.
async fn conflict() -> laravel::Result<()> {
    let connection = db::default_connection()?;
    match connection.driver() {
        Driver::Postgres => {
            connection
                .query("DO $$ BEGIN RAISE EXCEPTION USING ERRCODE = '40001'; END $$")
                .unprepared()
                .await?;
        }
        Driver::MySql | Driver::MariaDb => {
            connection
                .query("SIGNAL SQLSTATE '40001' SET MYSQL_ERRNO = 1213, MESSAGE_TEXT = 'Deadlock'")
                .unprepared()
                .await?;
        }
        // A write committed after the transaction's first read makes its next write fail as busy...
        Driver::Sqlite => {
            connection
                .outside_transaction()
                .table("event_orders")
                .insert(db::values! { name: "conflict" })
                .await?;
        }
    }
    Ok(())
}

async fn transaction_contract(connection: ConnectionConfig) -> laravel::Result<()> {
    let app = contract_application(connection);
    let records = app.resolve::<Records>().await;
    app.scope(async || {
        let schema = db::default_connection()?;
        schema.schema().drop_if_exists("event_orders").await?;
        schema
            .schema()
            .create("event_orders", |table| {
                table.id();
                table.string("name");
            })
            .await?;

        db::transaction(async |_| {
            store("committed").await?;
            event::dispatch(Order { name: "committed" }).await?;
            assert!(records.all().is_empty(), "a listener waits for the commit");
            Ok(())
        })
        .await?;
        assert_eq!(records.all(), ["committed (1 stored)"]);

        let rolled_back: laravel::Result<()> = db::transaction(async |_| {
            store("rolled back").await?;
            event::dispatch(Order { name: "rolled back" }).await?;
            Err(laravel::abort_with(409, "Roll back"))
        })
        .await;
        assert!(rolled_back.is_err());
        assert_eq!(
            records.all(),
            ["committed (1 stored)"],
            "a rollback discards the listener"
        );

        let attempts = AtomicUsize::new(0);
        db::transaction_with_attempts(3, async |_| {
            stored("retried").await?;
            event::dispatch(Order { name: "retried" }).await?;
            if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                conflict().await?;
            }
            store("retried").await
        })
        .await?;
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        assert_eq!(
            records.all(),
            ["committed (1 stored)", "retried (1 stored)"],
            "a failed attempt discards its listener"
        );

        let rolled_back: laravel::Result<()> = db::transaction(async |_| {
            event::dispatch(Reservation { name: "reserved" }).await?;
            assert_eq!(stored("reserved").await?, 1, "the listener runs in the transaction");
            Err(laravel::abort_with(409, "Roll back"))
        })
        .await;
        assert!(rolled_back.is_err());
        assert_eq!(stored("reserved").await?, 0, "the listener's write rolls back");

        let error = db::transaction(async |_| {
            store("unreserved").await?;
            event::dispatch(Reservation { name: "fail" }).await
        })
        .await
        .unwrap_err();
        assert!(!error.is::<db::AfterCommitError>());
        assert_eq!(error.to_string(), "Out of stock");
        assert_eq!(stored("unreserved").await?, 0, "the listener's error rolls back");

        let error = db::transaction(async |_| {
            store("receipt").await?;
            event::dispatch(Rejection).await
        })
        .await
        .unwrap_err();
        assert!(error.is::<db::AfterCommitError>());
        assert_eq!(stored("receipt").await?, 1, "a held listener's error keeps the commit");

        schema.schema().drop_if_exists("event_orders").await
    })
    .await
}

#[tokio::test]
async fn sqlite_transactions_hold_listeners_until_commit() -> laravel::Result<()> {
    let root = TempDir::new("event-transactions");
    let mut connection = ConnectionConfig::new(format!("sqlite://{}?mode=rwc", root.join("database.sqlite").display()));
    connection.max_connections = 2;
    transaction_contract(connection).await
}

#[cfg(feature = "database-postgres")]
#[tokio::test]
#[ignore = "requires LARAVEL_TEST_POSTGRES_URL pointing to a disposable database"]
async fn postgres_transactions_hold_listeners_until_commit() -> laravel::Result<()> {
    transaction_contract(ConnectionConfig::new(std::env::var("LARAVEL_TEST_POSTGRES_URL")?)).await
}

#[cfg(feature = "database-mysql")]
#[tokio::test]
#[ignore = "requires LARAVEL_TEST_MYSQL_URL pointing to a disposable database"]
async fn mysql_transactions_hold_listeners_until_commit() -> laravel::Result<()> {
    transaction_contract(ConnectionConfig::new(std::env::var("LARAVEL_TEST_MYSQL_URL")?)).await
}
