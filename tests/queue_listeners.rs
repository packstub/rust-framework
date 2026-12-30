use std::time::Duration;

use laravel::Application;
use laravel::config::Env;
use laravel::container::Inject;
use laravel::event::{Event, Queued, listener};
use laravel::queue::Queueable;
use laravel::queue::{self, Attempt, IntoMiddleware, Job, Next, middleware};
use laravel::testing::RunsJobs;

use crate::queue::Records;

#[derive(Debug, Event, Queueable)]
struct OrderPlaced {
    order_id: i64,
    total: i64,
}

#[listener(queued, queue = "emails", delay = 10.minutes(), tries = 3)]
async fn send_receipt(event: Event<OrderPlaced>, records: Inject<Records>, attempt: &Attempt) -> laravel::Result<()> {
    if event.order_id == 0 {
        return Err(laravel::abort_with(500, "the order has no ID"));
    }
    records.push(format!(
        "receipt for {} on {}/{} as attempt {}",
        event.order_id,
        attempt.connection(),
        attempt.queue(),
        attempt.number(),
    ));

    Ok(())
}

struct RewardGiftCard;

#[listener(queued, connection = "database", name = "orders.gift-card")]
impl RewardGiftCard {
    fn should_queue(event: &OrderPlaced) -> bool {
        event.total >= 5000
    }

    fn middleware(event: &OrderPlaced) -> impl IntoMiddleware {
        note(event.order_id)
    }

    async fn handle(event: Event<OrderPlaced>, records: Inject<Records>) -> laravel::Result<()> {
        records.push(format!("gift card for {}", event.order_id));
        Err(laravel::abort_with(500, "the gift card service is down"))
    }

    async fn failed(event: Event<OrderPlaced>, error: &laravel::Error, records: Inject<Records>) {
        records.push(format!("gift card for {} failed: {error}", event.order_id));
    }
}

#[middleware]
async fn note(records: Inject<Records>, next: Next, order_id: i64) -> laravel::Result<()> {
    records.push(format!("middleware for {order_id}"));
    next.run().await
}

fn configure() -> laravel::foundation::ApplicationBuilder {
    Application::configure()
        .replace_env(Env::default())
        .with_config(|config, _| {
            config.queue.default = "sync".into();
        })
        .with_services(|services| {
            services.instance(Records::default());
        })
        .with_events(|events, _| {
            events.discover(env!("CARGO_CRATE_NAME"));
        })
}

#[tokio::test]
async fn queued_listeners_push_their_event_with_their_options() {
    assert_eq!(Queued::<send_receipt>::NAME, "queue::queue_listeners::send_receipt");
    assert_eq!(Queued::<RewardGiftCard>::NAME, "orders.gift-card");
    assert_eq!(Queued::<send_receipt>::options().tries, Some(3));

    let app = configure().create();
    app.scope(async || {
        let queue = queue::fake();
        OrderPlaced {
            order_id: 1,
            total: 100,
        }
        .dispatch()
        .await?;
        OrderPlaced {
            order_id: 2,
            total: 6000,
        }
        .dispatch()
        .await?;

        queue.assert_pushed_times::<Queued<send_receipt>>(2);
        queue.assert_pushed_where::<Queued<send_receipt>>(|job| {
            job.order_id == 2
                && job.connection() == "sync"
                && job.queue() == "emails"
                && job.delay() == Duration::from_secs(600)
        });
        queue.assert_pushed_times::<Queued<RewardGiftCard>>(1);
        queue.assert_pushed_where::<Queued<RewardGiftCard>>(|job| {
            job.order_id == 2 && job.connection() == "database" && job.queue() == "default"
        });
        Ok::<_, laravel::Error>(())
    })
    .await
    .unwrap();
    assert!(app.resolve::<Records>().await.all().is_empty());
}

#[tokio::test]
async fn queued_listeners_on_the_sync_connection_run_and_fail_the_dispatch() {
    let app = configure().create();
    app.scope(async || {
        OrderPlaced {
            order_id: 42,
            total: 100,
        }
        .dispatch()
        .await
    })
    .await
    .unwrap();
    assert_eq!(
        app.resolve::<Records>().await.all(),
        ["receipt for 42 on sync/emails as attempt 1"]
    );

    let error = app
        .scope(async || {
            OrderPlaced {
                order_id: 0,
                total: 100,
            }
            .dispatch()
            .await
        })
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "the order has no ID");

    app.job(Queued::<send_receipt>::new(OrderPlaced {
        order_id: 0,
        total: 100,
    }))
    .await
    .assert_failed();
}

#[derive(Debug, Event, Queueable)]
struct ShipmentSent {
    shipment_id: i64,
}

mod listeners {
    pub(super) struct NotifyCarrier {
        _private: (),
    }
}

#[listener(queued)]
impl listeners::NotifyCarrier {
    async fn handle(event: Event<ShipmentSent>, records: Inject<Records>) {
        records.push(format!("carrier notified of {}", event.shipment_id));
    }
}

#[tokio::test]
async fn queued_listener_structs_with_fields_are_discovered() {
    assert_eq!(
        Queued::<listeners::NotifyCarrier>::NAME,
        "queue::queue_listeners::NotifyCarrier"
    );

    let app = configure().create();
    app.scope(async || ShipmentSent { shipment_id: 3 }.dispatch().await)
        .await
        .unwrap();

    assert_eq!(app.resolve::<Records>().await.all(), ["carrier notified of 3"]);
}

#[tokio::test]
async fn testing_runs_one_queued_listener_on_the_sync_connection() {
    let app = configure().create();

    app.listener(
        send_receipt,
        OrderPlaced {
            order_id: 42,
            total: 5000,
        },
    )
    .await
    .unwrap();

    assert_eq!(
        app.resolve::<Records>().await.all(),
        ["receipt for 42 on sync/emails as attempt 1"]
    );

    let error = app
        .listener(
            send_receipt,
            OrderPlaced {
                order_id: 0,
                total: 100,
            },
        )
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "the order has no ID");
}

#[tokio::test]
async fn faked_events_queue_no_listeners() {
    let app = configure().create();
    app.scope(async || {
        let queue = queue::fake();
        let events = laravel::event::fake();
        OrderPlaced {
            order_id: 7,
            total: 6000,
        }
        .dispatch()
        .await?;

        events.assert_dispatched::<OrderPlaced>();
        queue.assert_nothing_pushed();
        Ok::<_, laravel::Error>(())
    })
    .await
    .unwrap();
}

#[cfg(feature = "database-sqlite")]
async fn database_application(directory: &crate::support::TempDir) -> Application {
    use laravel::config::database::ConnectionConfig;
    use laravel::db;

    use crate::queue::database::{create_failed_table, create_table};

    let url = format!("sqlite://{}?mode=rwc", directory.join("queue.sqlite").display());
    let app = configure()
        .with_config(move |config, _| {
            config.queue.default = "database".into();
            config.database.default = "primary".into();
            config
                .database
                .connections
                .insert("primary".into(), ConnectionConfig::new(url));
        })
        .create();
    app.scope(async || {
        let connection = db::default_connection()?;
        connection.query(create_table(connection.driver())).statement().await?;
        connection
            .query(create_failed_table(connection.driver()))
            .statement()
            .await
    })
    .await
    .unwrap();

    app
}

#[cfg(feature = "database-sqlite")]
#[tokio::test]
async fn workers_run_queued_listeners_with_their_hooks() {
    use laravel::testing::MakesConsoleRequests;
    use laravel::time::ToSpan;

    let directory = crate::support::TempDir::new("queued-listeners");
    let app = database_application(&directory).await;
    app.scope(async || {
        OrderPlaced {
            order_id: 9,
            total: 6000,
        }
        .dispatch()
        .await
    })
    .await
    .unwrap();
    let records = app.resolve::<Records>().await;
    assert!(records.all().is_empty());

    app.command("queue:work --stop-when-empty")
        .await
        .assert_successful()
        .assert_error_output_contains("orders.gift-card failed  ");
    assert_eq!(
        records.all(),
        [
            "middleware for 9",
            "gift card for 9",
            "gift card for 9 failed: the gift card service is down"
        ]
    );

    records.clear();
    app.travel(10.minutes());
    app.command("queue:work --queue=emails --stop-when-empty")
        .await
        .assert_successful()
        .assert_error_output_contains("queue::queue_listeners::send_receipt  ");
    assert_eq!(records.all(), ["receipt for 9 on database/emails as attempt 1"]);
}

#[derive(Debug, Event, Queueable)]
struct ProductUpdated {
    product_id: i64,
    version: i64,
}

struct ReindexProduct;

#[listener(queued, debounce_for = 30.seconds())]
impl ReindexProduct {
    fn debounce_id(event: &ProductUpdated) -> i64 {
        event.product_id
    }

    async fn handle(event: Event<ProductUpdated>, records: Inject<Records>) {
        records.push(format!("reindexed {} at version {}", event.product_id, event.version));
    }
}

#[cfg(feature = "database-sqlite")]
#[tokio::test]
async fn debounced_listeners_run_only_the_latest_event_per_id() {
    use laravel::testing::MakesConsoleRequests;
    use laravel::time::ToSpan;

    let directory = crate::support::TempDir::new("debounced-listeners");
    let app = database_application(&directory).await;
    app.scope(async || {
        for (product_id, version) in [(1, 1), (1, 2), (2, 1), (1, 3)] {
            ProductUpdated { product_id, version }.dispatch().await?;
        }
        Ok::<_, laravel::Error>(())
    })
    .await
    .unwrap();

    app.command("queue:work --stop-when-empty").await.assert_successful();
    assert!(
        !app.resolve::<Records>()
            .await
            .all()
            .iter()
            .any(|r| r.starts_with("reindexed"))
    );

    app.travel(31.seconds());
    let result = app.command("queue:work --stop-when-empty").await;
    result.assert_successful().assert_error_output_contains(" debounced  ");
    let mut reindexed: Vec<_> = app
        .resolve::<Records>()
        .await
        .all()
        .into_iter()
        .filter(|r| r.starts_with("reindexed"))
        .collect();
    reindexed.sort();
    assert_eq!(reindexed, ["reindexed 1 at version 3", "reindexed 2 at version 1"]);
}

#[cfg(feature = "database-sqlite")]
#[tokio::test]
async fn background_dispatch_queues_listeners_once_the_transaction_commits() {
    use laravel::config::database::ConnectionConfig;
    use laravel::config::queue::DatabaseQueue;
    use laravel::db::{self, Connection};

    use crate::queue::database::create_table;

    async fn queued_orders(jobs: &Connection) -> laravel::Result<Vec<i64>> {
        let rows = jobs.query("SELECT payload FROM jobs ORDER BY id").select().await?;
        rows.iter()
            .map(|row| {
                let payload: serde_json::Value = serde_json::from_str(&row.try_get::<String>(0_usize)?)?;
                Ok(payload["data"]["order_id"].as_i64().unwrap_or_default())
            })
            .collect()
    }

    // The jobs live on their own connection, so the test can read them while the order's...
    // transaction is open...
    let directory = crate::support::TempDir::new("background-queued-listeners");
    let orders_url = format!("sqlite://{}?mode=rwc", directory.join("orders.sqlite").display());
    let jobs_url = format!("sqlite://{}?mode=rwc", directory.join("jobs.sqlite").display());
    let app = configure()
        .with_config(move |config, _| {
            config.database.default = "primary".into();
            config
                .database
                .connections
                .insert("primary".into(), ConnectionConfig::new(orders_url));
            config
                .database
                .connections
                .insert("jobs".into(), ConnectionConfig::new(jobs_url));
            config.queue.default = "database".into();
            config
                .queue
                .add_connection("database", DatabaseQueue::new().connection("jobs"));
        })
        .create();

    let (during, queued) = app
        .scope(async || {
            let jobs = db::connection("jobs")?;
            jobs.query(create_table(jobs.driver())).statement().await?;

            let rolled_back = db::transaction(async |_| {
                OrderPlaced {
                    order_id: 1,
                    total: 100,
                }
                .dispatch_background()?;
                Err::<(), _>(laravel::abort_with(409, "payment declined"))
            })
            .await;
            assert!(rolled_back.is_err(), "{rolled_back:?}");

            let during = db::transaction(async |_| {
                OrderPlaced {
                    order_id: 2,
                    total: 100,
                }
                .dispatch_background()?;
                tokio::time::sleep(Duration::from_millis(100)).await;
                queued_orders(&jobs).await
            })
            .await?;

            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            let mut queued = queued_orders(&jobs).await?;
            while queued.is_empty() && tokio::time::Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(10)).await;
                queued = queued_orders(&jobs).await?;
            }
            Ok::<_, laravel::Error>((during, queued))
        })
        .await
        .unwrap();

    assert_eq!(during, Vec::<i64>::new(), "the job waits for the commit");
    assert_eq!(queued, [2], "the rolled-back order queues nothing");
}

#[tokio::test]
async fn tests_run_queued_listeners_inline_even_on_their_own_connection() {
    let app = Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_services(|services| {
            services.instance(Records::default());
        })
        .create();

    let error = app
        .listener(
            RewardGiftCard,
            OrderPlaced {
                order_id: 7,
                total: 5000,
            },
        )
        .await
        .unwrap_err();

    assert_eq!(error.to_string(), "the gift card service is down");
    assert_eq!(
        app.resolve::<Records>().await.all(),
        [
            "middleware for 7",
            "gift card for 7",
            "gift card for 7 failed: the gift card service is down",
        ]
    );
}
