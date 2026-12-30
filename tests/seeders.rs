//! Every seeder in this crate lives here, because an application that discovers the crate's
//! seeders discovers them all, and only one may be the default.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use laravel::Application;
use laravel::config::Env;
use laravel::config::database::ConnectionConfig;
use laravel::db::{self, DatabaseManager, seeder};
use laravel::event::Event;
use laravel::foundation::{ApplicationBuilder, StartupError};
use laravel::model::{Created, create, model};
use laravel::testing::{InteractsWithDatabase, MakesConsoleRequests};

use crate::migrations::users;
use crate::support::TempDir;

#[model]
pub struct User {
    pub id: i64,
    pub email: String,
}

async fn insert(email: &str) -> laravel::Result<()> {
    db::query!("INSERT INTO users (email) VALUES ({email})")
        .insert()
        .await?;
    Ok(())
}

#[seeder]
pub async fn admins() -> laravel::Result<()> {
    insert("admin@laravel.com").await
}

#[seeder]
pub async fn authors() -> laravel::Result<()> {
    admins().await?;
    insert("author@laravel.com").await
}

/// Calls both seeders, and `authors` calls `admins` again.
#[seeder(default, without_events)]
pub async fn database() -> laravel::Result<()> {
    admins().await?;
    authors().await?;
    create!(User {
        email: "taylor@laravel.com"
    })
    .await?;
    Ok(())
}

#[seeder]
pub async fn broken() -> laravel::Result<()> {
    admins().await?;
    Err(laravel::abort_with(500, "the import file is missing"))
}

/// A seeder whose future is large, as one that awaits many queries is in a debug build.
#[seeder]
pub async fn large() -> laravel::Result<()> {
    let rows = std::hint::black_box([0_u8; 512 * 1024]);
    insert("large@laravel.com").await?;
    assert_eq!(rows.len(), 512 * 1024);
    Ok(())
}

#[seeder]
pub async fn null_email() -> laravel::Result<()> {
    db::query!("INSERT INTO users (email) VALUES (NULL)").insert().await?;
    Ok(())
}

/// A name long enough to pass PostgreSQL's identifier limit in a copy's name.
#[seeder]
pub async fn catalog_with_posts_comments_and_their_authors() -> laravel::Result<()> {
    admins().await
}

#[seeder]
pub async fn noisy() -> laravel::Result<()> {
    create!(User {
        email: "noisy@laravel.com"
    })
    .await?;
    Ok(())
}

static BASE_RUNS: AtomicUsize = AtomicUsize::new(0);

#[seeder]
pub async fn base() -> laravel::Result<()> {
    BASE_RUNS.fetch_add(1, Ordering::SeqCst);
    insert("base@laravel.com").await
}

#[seeder]
pub async fn extra() -> laravel::Result<()> {
    base().await?;
    insert("extra@laravel.com").await
}

fn configure(env: Env) -> ApplicationBuilder {
    Application::configure()
        .replace_env(env)
        .with_migrations(users())
        .with_services(|app| {
            app.discover(env!("CARGO_CRATE_NAME"));
        })
        .with_seeders(|seeders, _| {
            seeders.discover(env!("CARGO_CRATE_NAME"));
        })
}

/// A console application on an in-memory database that every command shares.
fn console(created: Arc<Mutex<Vec<String>>>) -> Application {
    configure(Env::from_iter([("APP_ENV", "local")]))
        .with_config(|config, _| {
            let mut memory = ConnectionConfig::new("sqlite::memory:");
            memory.max_connections = 1;
            config.database.default = "primary".into();
            config.database.connections.insert("primary".into(), memory);
        })
        .with_events(move |events, _| {
            events.listen(move |event: Event<Created<User>>| {
                let created = Arc::clone(&created);
                async move { created.lock().unwrap().push(event.model.email.clone()) }
            });
        })
        .create()
}

async fn emails(app: &Application) -> laravel::Result<Vec<String>> {
    let connection = app.resolve::<DatabaseManager>().await.default_connection()?;
    let rows = connection.query("SELECT email FROM users ORDER BY id").select().await?;
    rows.iter().map(|row| row.try_get("email")).collect()
}

#[tokio::test]
async fn db_seed_runs_the_default_seeder_and_each_seeder_it_calls_once() -> laravel::Result<()> {
    let created = Arc::default();
    let app = console(Arc::clone(&created));
    app.command("migrate").await.assert_successful();

    let output = app.command("db:seed").await;

    output
        .assert_successful()
        .assert_error_output_contains("Database seeded.");
    assert_eq!(
        emails(&app).await?,
        ["admin@laravel.com", "author@laravel.com", "taylor@laravel.com"]
    );
    let messages = output.error_output();
    let lines = ["admins  ", "authors  ", "database  "].map(|line| messages.find(line));
    assert!(
        lines[0].is_some() && lines.is_sorted(),
        "each seeder's line as it finishes: {messages}"
    );
    assert!(
        created.lock().unwrap().is_empty(),
        "`without_events` mutes model events"
    );
    Ok(())
}

#[tokio::test]
async fn db_seed_runs_a_seeder_by_name_with_its_model_events() -> laravel::Result<()> {
    let created = Arc::default();
    let app = console(Arc::clone(&created));
    app.command("migrate").await.assert_successful();

    app.command("db:seed noisy").await.assert_successful();

    assert_eq!(emails(&app).await?, ["noisy@laravel.com"]);
    assert_eq!(*created.lock().unwrap(), ["noisy@laravel.com"]);
    Ok(())
}

#[tokio::test]
async fn a_failed_seeder_rolls_back_the_whole_run() -> laravel::Result<()> {
    let app = console(Arc::default());
    app.command("migrate").await.assert_successful();

    let failed = app.command("db:seed broken").await;
    failed
        .assert_failed()
        .assert_error_output_contains("broken failed")
        .assert_error_output_contains("the import file is missing");
    assert!(!failed.error_output().contains("seeder `broken` failed"));

    assert!(emails(&app).await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn an_unknown_seeder_fails_before_seeding_and_lists_the_seeders() {
    let app = console(Arc::default());

    app.command("db:seed admin")
        .await
        .assert_failed()
        .assert_error_output_contains("seeder `admin` isn't defined; the seeders are `admins`, `authors`, `base`");
    app.command("migrate:fresh --seeder=admin").await.assert_failed();
}

#[tokio::test]
async fn a_crate_discovered_by_a_provider_adds_no_seeders() {
    let app = Application::configure()
        .replace_env(Env::from_iter([("APP_ENV", "local")]))
        .with_services(|app| {
            app.discover(env!("CARGO_CRATE_NAME"));
        })
        .create();

    app.command("db:seed admins")
        .await
        .assert_failed()
        .assert_error_output_contains("there are no seeders");
}

#[tokio::test]
async fn migrate_fresh_seeds_after_migrating() -> laravel::Result<()> {
    let app = console(Arc::default());
    app.command("migrate").await.assert_successful();
    app.command("db:seed authors").await.assert_successful();

    app.command("migrate:fresh --seeder=admins").await.assert_successful();
    assert_eq!(emails(&app).await?, ["admin@laravel.com"]);

    app.command("migrate --seed").await.assert_successful();
    assert_eq!(
        emails(&app).await?.len(),
        4,
        "`migrate --seed` seeds with nothing to migrate"
    );
    Ok(())
}

#[tokio::test]
async fn seeding_in_production_asks_first() -> laravel::Result<()> {
    let app = configure(Env::from_iter([
        ("APP_ENV", "production"),
        ("DATABASE_URL", "sqlite::memory:"),
    ]))
    .create();

    app.command("db:seed admins")
        .expects_confirmation("Are you sure you want to run this command?", false)
        .await
        .assert_exit_code(1)
        .assert_error_output_contains("Command cancelled.");
    Ok(())
}

/// Run one test's worth of work on a runtime of its own, as `#[laravel::test]` does, so the test's
/// connections close and give its database back when it ends.
fn test<T>(work: impl AsyncFnOnce() -> laravel::Result<T>) -> laravel::Result<T> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async { tokio::time::timeout(Duration::from_secs(30), work()).await })
        .expect("the test shouldn't wait for another")
}

fn testing(root: &TempDir) -> ApplicationBuilder {
    let url = format!("sqlite://{}", root.join("database.sqlite").display());
    configure(Env::from_iter([("APP_ENV", "testing"), ("DATABASE_URL", &url)])).refresh_database()
}

fn sqlite_files(root: &TempDir) -> Vec<String> {
    let mut files: Vec<_> = std::fs::read_dir(&**root)
        .expect("the directory should be readable")
        .map(|entry| {
            entry
                .expect("the entry should be readable")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .filter(|name| name.ends_with(".sqlite"))
        .collect();
    files.sort();
    files
}

#[test]
fn seed_once_seeds_each_test_database_once_and_tests_roll_back_only_their_own_rows() -> laravel::Result<()> {
    let root = TempDir::new("seed-once");

    test(async || {
        let app = testing(&root).seed_once(base).create();
        app.scope(async || insert("first@laravel.com").await).await?;
        assert_eq!(emails(&app).await?, ["base@laravel.com", "first@laravel.com"]);
        Ok(())
    })?;
    test(async || {
        let app = testing(&root).seed_once(base).create();
        app.seed(extra).await;
        assert_eq!(emails(&app).await?, ["base@laravel.com", "extra@laravel.com"]);
        Ok(())
    })?;
    test(async || {
        let app = testing(&root).create();
        assert!(
            emails(&app).await?.is_empty(),
            "an unseeded test gets databases of its own"
        );
        Ok(())
    })?;

    assert_eq!(BASE_RUNS.load(Ordering::SeqCst), 1);
    // This crate's tests compile with `cfg(test)`, as an application's unit tests do...
    assert_eq!(
        sqlite_files(&root),
        ["database_unit_1.sqlite", "database_unit_base_1.sqlite"]
    );
    Ok(())
}

#[test]
fn seed_runs_in_each_tests_transaction() -> laravel::Result<()> {
    let root = TempDir::new("seed-each");

    for _ in 0..2 {
        test(async || {
            let app = testing(&root).seed(authors).create();
            assert_eq!(emails(&app).await?, ["admin@laravel.com", "author@laravel.com"]);
            Ok(())
        })?;
    }
    Ok(())
}

#[test]
fn seeding_a_test_keeps_a_large_seeder_off_the_stack() -> laravel::Result<()> {
    let root = TempDir::new("seed-large");

    // A test thread's stack is 2 MiB, unless `RUST_MIN_STACK` raises it...
    std::thread::Builder::new()
        .stack_size(2 * 1024 * 1024)
        .spawn(move || {
            test(async || {
                let app = testing(&root).seed(large).create();
                assert_eq!(emails(&app).await?, ["large@laravel.com"]);
                Ok(())
            })?;
            test(async || {
                let app = testing(&root).create();
                app.seed(large).await;
                assert_eq!(emails(&app).await?, ["large@laravel.com"]);
                Ok(())
            })
        })?
        .join()
        .expect("seeding shouldn't overflow the stack")
}

#[test]
fn seeders_that_ran_earlier_in_a_test_dont_run_again() -> laravel::Result<()> {
    let root = TempDir::new("seed-again");

    test(async || {
        let app = testing(&root).seed(admins).create();
        app.seed(authors).await;
        app.seed(admins).await;
        assert_eq!(emails(&app).await?, ["admin@laravel.com", "author@laravel.com"]);
        Ok(())
    })
}

#[test]
#[should_panic(expected = "NOT NULL constraint failed: users.email")]
fn a_failed_seed_in_a_test_shows_the_databases_reason() {
    let root = TempDir::new("seed-failed");

    let _ = test(async || {
        let app = testing(&root).create();
        app.seed(null_email).await;
        Ok(())
    });
}

#[test]
fn seed_once_needs_refresh_database() {
    let error = configure(Env::from_iter([("APP_ENV", "testing")]))
        .seed_once(base)
        .try_create()
        .expect_err("`seed_once` without `refresh_database` should be a startup error");

    assert_eq!(error, StartupError::SeedOnce);
}

#[test]
#[should_panic(expected = "`seed_once` takes a function marked `#[seeder]`")]
fn seed_once_takes_a_seeder() {
    let _ = configure(Env::from_iter([("APP_ENV", "testing")])).seed_once(|| async { Ok(()) });
}

#[cfg(feature = "database-postgres")]
#[test]
#[ignore = "requires LARAVEL_TEST_POSTGRES_URL pointing to a disposable database"]
fn postgres_seed_once_seeds_databases_named_after_the_seeder() -> laravel::Result<()> {
    let (name, copy) = postgres_seed_once(|app| app.seed_once(admins))?;
    assert_eq!(copy, format!("{name}_unit_admins_1"));
    Ok(())
}

#[cfg(feature = "database-postgres")]
#[test]
#[ignore = "requires LARAVEL_TEST_POSTGRES_URL pointing to a disposable database"]
fn postgres_seed_once_shortens_long_seeder_names() -> laravel::Result<()> {
    let (name, copy) = postgres_seed_once(|app| app.seed_once(catalog_with_posts_comments_and_their_authors))?;
    assert!(copy.len() <= 63, "PostgreSQL would truncate `{copy}`");
    assert!(
        copy.starts_with(&format!("{name}_unit_catalog_")) && copy.ends_with("_1"),
        "{copy}"
    );
    Ok(())
}

/// Run two tests on a fresh PostgreSQL database seeded by `seed`, check that the second doesn't see
/// the first's rows, and drop the copy. Returns the configured database's name and the copy's.
#[cfg(feature = "database-postgres")]
fn postgres_seed_once(seed: impl Fn(ApplicationBuilder) -> ApplicationBuilder) -> laravel::Result<(String, String)> {
    let url = std::env::var("LARAVEL_TEST_POSTGRES_URL")?;
    let (server, _) = url.rsplit_once('/').expect("the URL should name a database");
    let name = format!("laravel_seed_once_{}", std::process::id());
    let configured = format!("{server}/{name}");
    let application = || {
        seed(
            configure(Env::from_iter([
                ("APP_ENV", "testing"),
                ("DATABASE_URL", configured.as_str()),
            ]))
            .refresh_database(),
        )
        .create()
    };

    let copy = Mutex::new(String::new());
    let ran = test(async || {
        let app = application();
        let connection = app.resolve::<DatabaseManager>().await.default_connection()?;
        let database = connection.query("SELECT current_database()").scalar::<String>().await?;
        *copy.lock().unwrap() = database.expect("PostgreSQL names the current database");
        app.scope(async || insert("first@laravel.com").await).await?;
        assert_eq!(emails(&app).await?, ["admin@laravel.com", "first@laravel.com"]);
        Ok(())
    })
    .and_then(|()| {
        test(async || {
            let app = application();
            assert_eq!(emails(&app).await?, ["admin@laravel.com"]);
            Ok(())
        })
    });
    let copy = copy.into_inner().unwrap();

    test(async || {
        let admin = configure(Env::from_iter([
            ("APP_ENV", "local"),
            ("DATABASE_URL", &format!("{server}/postgres")),
        ]))
        .create();
        let sql = format!("DROP DATABASE IF EXISTS \"{copy}\" WITH (FORCE)");
        admin
            .resolve::<DatabaseManager>()
            .await
            .default_connection()?
            .query(laravel::db::AssertSqlSafe(sql))
            .statement()
            .await?;
        Ok(())
    })?;
    ran.map(|()| (name, copy))
}
