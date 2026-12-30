use laravel::Application;
use laravel::config::Env;
use laravel::config::database::ConnectionConfig;
use laravel::db::{self, DatabaseManager, Migrations};
use laravel::foundation::StartupError;
use laravel::testing::MakesConsoleRequests;
use laravel::time::Timestamp;

use crate::support::TempDir;

const USERS: &str = "2026_01_01_000000_create_users_table";
const INDEX: &str = "2026_01_02_000000_index_users_email";
const AUDITS: &str = "2026_01_01_120000_create_audits_table";
const POSTS: &str = "2026_03_01_000000_create_posts_table";

db::migrations!(pub fn users = "tests/fixtures/migrations/users");
db::migrations!(pub fn audits = "tests/fixtures/migrations/audits");
db::migrations!(fn framework = "tests/fixtures/migrations/framework");
db::migrations!(fn failing = "tests/fixtures/migrations/failing");
db::migrations!(fn failing_connection = "tests/fixtures/migrations/failing-connection");

fn memory() -> ConnectionConfig {
    let mut config = ConnectionConfig::new("sqlite::memory:").initialize("PRAGMA foreign_keys = ON");
    config.max_connections = 1;
    config
}

fn application(environment: &str, sets: impl IntoIterator<Item = Migrations>) -> Application {
    sets.into_iter()
        .fold(
            Application::configure()
                .replace_env(Env::from_iter([("APP_ENV", environment)]))
                .with_config(|config, _| {
                    config.database.default = "primary".into();
                    config.database.connections.insert("primary".into(), memory());
                    config.database.connections.insert("reporting".into(), memory());
                }),
            laravel::foundation::ApplicationBuilder::with_migrations,
        )
        .create()
}

/// The `migrations` table's rows, in the order they were written.
async fn recorded(app: &Application, connection: &str) -> laravel::Result<Vec<(String, i64)>> {
    let connection = app.resolve::<DatabaseManager>().await.connection(connection)?;
    let rows = connection
        .query("SELECT migration, batch FROM migrations ORDER BY id")
        .select()
        .await?;
    rows.iter()
        .map(|row| Ok((row.try_get("migration")?, row.try_get("batch")?)))
        .collect()
}

/// The tables and indexes in a SQLite database.
async fn schema(app: &Application, connection: &str) -> laravel::Result<Vec<String>> {
    let connection = app.resolve::<DatabaseManager>().await.connection(connection)?;
    let rows = connection
        .query("SELECT name FROM sqlite_master WHERE name NOT LIKE 'sqlite_%' ORDER BY name")
        .select()
        .await?;
    rows.iter().map(|row| row.try_get("name")).collect()
}

fn ran(rows: &[(&str, i64)]) -> Vec<(String, i64)> {
    rows.iter().map(|(name, batch)| ((*name).to_owned(), *batch)).collect()
}

fn status_line(output: &str, name: &str) -> String {
    output
        .lines()
        .find(|line| line.contains(name))
        .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
        .unwrap_or_default()
}

#[tokio::test]
async fn make_migration_creates_a_timestamped_migration_without_replacing_one() -> laravel::Result<()> {
    let root = TempDir::new("make-migration");
    let app = Application::configure()
        .replace_env(Env::from_iter([("APP_BASE_PATH", root.to_str().unwrap())]))
        .create();
    app.travel_to("2026-10-27T14:30:05Z".parse::<Timestamp>()?);
    let path = "database/migrations/2026_10_27_143005_create_posts_table.rs";
    let migration = r#"use laravel::db::Transaction;

pub async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.schema()
        .create("posts", |table| {
            table.id();
            table.timestamps();
        })
        .await
}
"#;

    app.command("make:migration create_posts_table")
        .await
        .assert_successful()
        .assert_error_output_contains(&format!("Migration created at `{path}`."));
    assert_eq!(std::fs::read_to_string(root.join(path))?, migration);

    root.write(path, "// edited");
    app.command("make:migration CreatePostsTable")
        .await
        .assert_failed()
        .assert_error_output_contains(&format!("failed to write `{path}`"));
    assert_eq!(std::fs::read_to_string(root.join(path))?, "// edited");

    app.command("make:migration ../posts")
        .await
        .assert_failed()
        .assert_error_output_contains("migration name `../posts` can only have letters, digits, and underscores");
    Ok(())
}

#[tokio::test]
async fn make_migration_guesses_the_table_from_the_name_unless_an_option_names_it() -> laravel::Result<()> {
    const CREATE_POSTS: &str = r#"use laravel::db::Transaction;

pub async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.schema()
        .create("posts", |table| {
            table.id();
            table.timestamps();
        })
        .await
}
"#;
    const ALTER_POSTS: &str = r#"use laravel::db::Transaction;

pub async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.schema().alter("posts", |_table| {}).await
}
"#;
    const BLANK: &str = "use laravel::db::Transaction;

pub async fn migrate(_tx: &mut Transaction<'_>) -> laravel::Result<()> {
    Ok(())
}
";
    let root = TempDir::new("make-migration-stubs");
    let app = Application::configure()
        .replace_env(Env::from_iter([("APP_BASE_PATH", root.to_str().unwrap())]))
        .create();
    app.travel_to("2026-10-27T14:30:05Z".parse::<Timestamp>()?);

    for (command, name, migration) in [
        ("make:migration create_posts", "create_posts", CREATE_POSTS),
        (
            "make:migration add_slug_to_posts_table",
            "add_slug_to_posts_table",
            ALTER_POSTS,
        ),
        ("make:migration MoveTagsFromPosts", "move_tags_from_posts", ALTER_POSTS),
        (
            "make:migration index_slugs_in_posts",
            "index_slugs_in_posts",
            ALTER_POSTS,
        ),
        ("make:migration backfill_slugs", "backfill_slugs", BLANK),
        ("make:migration seed_posts --create=posts", "seed_posts", CREATE_POSTS),
        (
            "make:migration backfill_titles --table=posts",
            "backfill_titles",
            ALTER_POSTS,
        ),
        (
            "make:migration create_articles_table --table=posts",
            "create_articles_table",
            ALTER_POSTS,
        ),
    ] {
        app.command(command).await.assert_successful();

        let path = root.join(format!("database/migrations/2026_10_27_143005_{name}.rs"));
        assert_eq!(std::fs::read_to_string(path)?, migration, "{command}");
    }
    app.command("make:migration import_posts --table=posts --create=articles")
        .await
        .assert_exit_code(2)
        .assert_error_output_contains("argument `--table` can't be used with `--create`");
    Ok(())
}

#[tokio::test]
async fn programmatic_migrations_only_change_the_selected_connection() -> laravel::Result<()> {
    let app = application("production", [users()]);

    let count = app
        .scope(async || db::using_connection("reporting", db::migrate()).await)
        .await?;

    assert_eq!(count, 2);
    assert_eq!(recorded(&app, "reporting").await?, ran(&[(USERS, 1), (INDEX, 1)]));
    assert!(schema(&app, "primary").await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn migrate_runs_pending_migrations_in_name_order_as_one_batch() -> laravel::Result<()> {
    let app = application("testing", [users()]);

    let migrate = app.command("migrate").await;
    migrate.assert_successful();
    migrate.assert_error_output_contains(&format!("Migrating `{USERS}`..."));
    migrate.assert_error_output_contains("2 migrations ran.");
    assert_eq!(recorded(&app, "primary").await?, ran(&[(USERS, 1), (INDEX, 1)]));
    assert_eq!(
        schema(&app, "primary").await?,
        ["migrations", "users", "users_email_index"]
    );

    app.command("migrate")
        .await
        .assert_successful()
        .assert_error_output_contains("No pending migrations found.");
    assert_eq!(recorded(&app, "primary").await?, ran(&[(USERS, 1), (INDEX, 1)]));

    let status = app.command("migrate:status").await;
    status.assert_successful();
    assert_eq!(status_line(status.output(), USERS), format!("{USERS} 1 ran"));
    assert_eq!(status_line(status.output(), INDEX), format!("{INDEX} 1 ran"));
    Ok(())
}

#[tokio::test]
async fn framework_table_macros_create_each_drivers_tables_in_a_transaction() -> laravel::Result<()> {
    let app = application("testing", [framework()]);

    app.command("migrate")
        .await
        .assert_successful()
        .assert_error_output_contains("4 migrations ran.");
    assert_eq!(
        recorded(&app, "primary").await?,
        ran(&[
            ("2026_01_01_000000_create_sessions_table", 1),
            ("2026_01_01_000001_create_cache_table", 1),
            ("2026_01_01_000002_create_jobs_table", 1),
            ("2026_01_01_000003_create_workflow_tables", 1),
        ])
    );

    let connection = app.resolve::<DatabaseManager>().await.connection("primary")?;
    let tables: Vec<String> = connection
        .query("SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name")
        .select()
        .await?
        .iter()
        .map(|row| row.try_get("name"))
        .collect::<laravel::Result<_>>()?;
    assert_eq!(
        tables,
        [
            "cache",
            "cache_locks",
            "failed_jobs",
            "job_batch_jobs",
            "job_batches",
            "jobs",
            "migrations",
            "sessions",
            "workflow_attributes",
            "workflow_resumes",
            "workflow_runs",
            "workflow_steps",
            "workflow_waits",
        ]
    );
    Ok(())
}

#[tokio::test]
async fn a_failed_migration_keeps_neither_its_changes_nor_its_record() -> laravel::Result<()> {
    let app = application("testing", [users(), failing()]);
    let expected = format!(
        "migration `{POSTS}` failed: no such table: missing (Connection: primary, Driver: SQLite, \
         SQL: INSERT INTO missing (id) VALUES (1))"
    );

    let migrate = app.command("migrate").await;
    migrate.assert_failed();
    assert_eq!(migrate.error_output().lines().last(), Some(expected.as_str()));
    assert_eq!(recorded(&app, "primary").await?, ran(&[(USERS, 1), (INDEX, 1)]));
    assert!(!schema(&app, "primary").await?.contains(&"posts".to_owned()));

    let error = app.scope(db::migrate).await.unwrap_err();
    assert_eq!(error.to_string(), expected);

    let status = app.command("migrate:status").await;
    assert_eq!(status_line(status.output(), POSTS), format!("{POSTS} pending"));
    Ok(())
}

#[tokio::test]
async fn a_failed_migration_without_a_transaction_keeps_its_changes_but_not_its_record() -> laravel::Result<()> {
    let app = application("testing", [failing_connection()]);

    app.command("migrate")
        .await
        .assert_failed()
        .assert_error_output_contains("migration `2026_03_02_000000_create_comments_table` failed: ");
    assert_eq!(recorded(&app, "primary").await?, ran(&[]));
    assert_eq!(schema(&app, "primary").await?, ["comments", "migrations"]);
    Ok(())
}

#[tokio::test]
async fn fresh_drops_every_table_despite_foreign_keys_then_runs_every_migration() -> laravel::Result<()> {
    let app = application("testing", [users(), audits()]);
    app.command("migrate").await.assert_successful();
    let connection = app.resolve::<DatabaseManager>().await.connection("primary")?;
    connection
        .query(
            "CREATE TABLE a_teams (id INTEGER PRIMARY KEY); \
             CREATE TABLE z_members (team_id INTEGER NOT NULL REFERENCES a_teams (id)); \
             INSERT INTO a_teams (id) VALUES (1); \
             INSERT INTO z_members (team_id) VALUES (1); \
             CREATE VIEW member_teams AS SELECT team_id FROM z_members;",
        )
        .unprepared()
        .await?;

    let fresh = app.command("migrate:fresh").await;
    fresh.assert_successful();
    fresh.assert_error_output_contains("Dropping all tables...");
    fresh.assert_error_output_contains("3 migrations ran.");
    assert_eq!(
        recorded(&app, "primary").await?,
        ran(&[(USERS, 1), (AUDITS, 1), (INDEX, 1)])
    );
    assert_eq!(
        schema(&app, "primary").await?,
        ["audits", "migrations", "users", "users_email_index"]
    );
    let enforced = connection.query("PRAGMA foreign_keys").scalar::<i64>().await?;
    assert_eq!(enforced, Some(1), "fresh should restore foreign key enforcement");
    Ok(())
}

#[tokio::test]
async fn fresh_drops_a_sqlite_virtual_table_along_with_its_shadow_tables() -> laravel::Result<()> {
    let app = application("testing", [users()]);
    app.command("migrate").await.assert_successful();
    let connection = app.resolve::<DatabaseManager>().await.connection("primary")?;
    connection
        .query("CREATE VIRTUAL TABLE users_search USING fts5(email)")
        .statement()
        .await?;

    app.command("migrate:fresh").await.assert_successful();
    assert_eq!(
        schema(&app, "primary").await?,
        ["migrations", "users", "users_email_index"]
    );
    Ok(())
}

#[tokio::test]
async fn status_flags_unregistered_and_out_of_order_migrations_and_migrate_runs_them_in_a_new_batch()
-> laravel::Result<()> {
    let app = application("testing", [users()]);
    app.command("migrate").await.assert_successful();
    let connection = app.resolve::<DatabaseManager>().await.connection("primary")?;
    let removed = "2099_01_01_000000_removed";
    db::query!(connection, "DELETE FROM migrations WHERE migration = {INDEX}")
        .delete()
        .await?;
    connection.query("DROP INDEX users_email_index").statement().await?;
    db::query!(
        connection,
        "INSERT INTO migrations (migration, batch) VALUES ({removed}, 1)"
    )
    .insert()
    .await?;

    let status = app.command("migrate:status").await;
    status.assert_successful();
    assert_eq!(status_line(status.output(), USERS), format!("{USERS} 1 ran"));
    assert_eq!(
        status_line(status.output(), INDEX),
        format!("{INDEX} pending, out of order")
    );
    assert_eq!(
        status_line(status.output(), removed),
        format!("{removed} 1 ran, not registered")
    );

    app.command("migrate").await.assert_successful();
    assert_eq!(
        recorded(&app, "primary").await?,
        ran(&[(USERS, 1), (removed, 1), (INDEX, 2)])
    );
    Ok(())
}

#[tokio::test]
async fn status_without_a_migrations_table_lists_every_migration_as_pending() -> laravel::Result<()> {
    let app = application("testing", [users()]);

    let status = app.command("migrate:status").await;
    status.assert_successful();
    assert_eq!(status_line(status.output(), USERS), format!("{USERS} pending"));
    assert_eq!(schema(&app, "primary").await?, Vec::<String>::new());
    Ok(())
}

#[tokio::test]
async fn the_database_option_migrates_another_connection() -> laravel::Result<()> {
    let app = application("testing", [users()]);

    app.command("migrate --database reporting").await.assert_successful();
    assert_eq!(recorded(&app, "reporting").await?, ran(&[(USERS, 1), (INDEX, 1)]));
    assert_eq!(schema(&app, "primary").await?, Vec::<String>::new());
    Ok(())
}

#[tokio::test]
async fn production_asks_for_confirmation_unless_forced() -> laravel::Result<()> {
    let app = application("production", [users()]);

    app.command("migrate")
        .expects_confirmation("Are you sure you want to run this command?", false)
        .await
        .assert_exit_code(1);
    assert_eq!(schema(&app, "primary").await?, Vec::<String>::new());

    app.command("migrate --force").await.assert_successful();
    assert_eq!(recorded(&app, "primary").await?, ran(&[(USERS, 1), (INDEX, 1)]));
    Ok(())
}

#[test]
fn two_migrations_with_the_same_name_stop_the_application() {
    let error = Application::configure()
        .replace_env(Env::default())
        .with_migrations(users())
        .with_migrations(users())
        .try_create()
        .expect_err("duplicate migrations should be a startup error");

    assert_eq!(
        error,
        StartupError::Migrations(format!(
            "migrations are registered more than once: `{USERS}`, `{INDEX}`"
        ))
    );
}

#[cfg(feature = "database-postgres")]
#[tokio::test]
#[ignore = "requires LARAVEL_TEST_POSTGRES_URL pointing to a disposable database"]
async fn postgres_runs_transaction_steps_atomically_and_connection_steps_outside_transactions() -> laravel::Result<()> {
    let url = std::env::var("LARAVEL_TEST_POSTGRES_URL")?;
    let app = Application::configure()
        .replace_env(Env::from_iter([
            ("APP_ENV", "testing"),
            ("DB_CONNECTION", "postgres"),
            ("DATABASE_URL", url.as_str()),
        ]))
        .with_migrations(users())
        .with_migrations(failing())
        .create();
    let connection = app.resolve::<DatabaseManager>().await.connection("postgres")?;

    let migrate = app.command("migrate").await;
    migrate.assert_failed();
    assert_eq!(
        migrate.error_output().lines().last(),
        Some(
            format!(
                "migration `{POSTS}` failed: relation \"missing\" does not exist (Connection: postgres, \
                 Driver: PostgreSQL, SQL: INSERT INTO missing (id) VALUES (1))"
            )
            .as_str()
        )
    );
    assert_eq!(recorded(&app, "postgres").await?, ran(&[(USERS, 1), (INDEX, 1)]));
    let tables = connection
        .query(
            "SELECT COUNT(*) FROM information_schema.tables \
             WHERE table_schema = current_schema() AND table_name IN ('users', 'posts')",
        )
        .scalar::<i64>()
        .await?;
    let indexes = connection
        .query("SELECT COUNT(*) FROM pg_indexes WHERE indexname = 'users_email_index'")
        .scalar::<i64>()
        .await?;

    connection.query("DROP TABLE users, migrations").statement().await?;
    assert_eq!((tables, indexes), (Some(1), Some(1)));
    Ok(())
}

/// A URL for a database that doesn't exist yet, on the same server as `url`.
#[cfg(any(feature = "database-postgres", feature = "database-mysql"))]
fn missing_database(url: &str, prefix: &str) -> (String, String) {
    let name = format!("{prefix}_{}", std::process::id());
    let (server, _) = url.rsplit_once('/').expect("the URL should name a database");
    (format!("{server}/{name}"), name)
}

#[cfg(any(feature = "database-postgres", feature = "database-mysql"))]
fn on_server(connection: &'static str, url: &str) -> Application {
    Application::configure()
        .replace_env(Env::from_iter([
            ("APP_ENV", "testing"),
            ("DB_CONNECTION", connection),
            ("DATABASE_URL", url),
        ]))
        // One physical connection, so a session setting left behind by a command is visible...
        .with_config(move |config, _| {
            if let Some(connection) = config.database.connections.get_mut(connection) {
                connection.max_connections = 1;
            }
        })
        .with_migrations(users())
        .create()
}

#[cfg(feature = "database-postgres")]
#[tokio::test]
#[ignore = "requires LARAVEL_TEST_POSTGRES_URL pointing to a disposable database"]
async fn postgres_migrate_offers_to_create_a_missing_database_and_fresh_drops_its_tables() -> laravel::Result<()> {
    let url = std::env::var("LARAVEL_TEST_POSTGRES_URL")?;
    let (missing, name) = missing_database(&url, "laravel_missing");
    let app = on_server("postgres", &missing);
    let observer = app
        .resolve::<DatabaseManager>()
        .await
        .connect(ConnectionConfig::new(url))?;
    let exists = async || {
        observer
            .query("SELECT COUNT(*) FROM pg_database WHERE datname = $1")
            .bind(name.as_str())
            .scalar::<i64>()
            .await
    };
    observer
        .query(laravel::db::AssertSqlSafe(format!(
            "DROP DATABASE IF EXISTS {name} WITH (FORCE)"
        )))
        .statement()
        .await?;

    app.command("migrate -n")
        .await
        .assert_failed()
        .assert_error_output_contains(&format!(
            "database `{name}` doesn't exist on connection `postgres`; use `--force` to create it"
        ));
    app.command("migrate")
        .expects_confirmation("Would you like to create it?", false)
        .await
        .assert_exit_code(1)
        .assert_error_output_contains("Command cancelled.");
    assert_eq!(exists().await?, Some(0));

    app.command("migrate")
        .expects_confirmation("Would you like to create it?", true)
        .await
        .assert_successful()
        .assert_error_output_contains(&format!("Database `{name}` doesn't exist on connection `postgres`."))
        .assert_error_output_contains(&format!("Database `{name}` created."));
    assert_eq!(exists().await?, Some(1));
    assert_eq!(recorded(&app, "postgres").await?, ran(&[(USERS, 1), (INDEX, 1)]));

    let connection = app.resolve::<DatabaseManager>().await.connection("postgres")?;
    connection
        .query(
            "CREATE TABLE teams (id BIGINT PRIMARY KEY); \
             CREATE TABLE members (team_id BIGINT NOT NULL REFERENCES teams (id)); \
             CREATE VIEW team_ids AS SELECT id FROM teams; \
             CREATE VIEW constants AS SELECT 1 AS one; \
             INSERT INTO teams (id) VALUES (1); \
             INSERT INTO members (team_id) VALUES (1);",
        )
        .unprepared()
        .await?;
    app.command("migrate:fresh").await.assert_successful();
    let tables = connection
        .query("SELECT string_agg(tablename, ',' ORDER BY tablename) FROM pg_tables WHERE schemaname = 'public'")
        .scalar::<String>()
        .await?;
    let views = connection
        .query("SELECT string_agg(viewname, ',') FROM pg_views WHERE schemaname = 'public'")
        .scalar::<Option<String>>()
        .await?
        .flatten();

    connection.close().await;
    observer
        .query(laravel::db::AssertSqlSafe(format!("DROP DATABASE {name} WITH (FORCE)")))
        .statement()
        .await?;
    assert_eq!(tables, Some("migrations,users".to_owned()));
    assert_eq!(views, None);
    Ok(())
}

#[cfg(feature = "database-postgres")]
#[tokio::test]
#[ignore = "requires LARAVEL_TEST_POSTGRES_URL pointing to a disposable database"]
async fn postgres_fresh_keeps_extension_objects_and_drops_user_objects() -> laravel::Result<()> {
    let url = std::env::var("LARAVEL_TEST_POSTGRES_URL")?;
    let (database, name) = missing_database(&url, "laravel_extension_views");
    let app = on_server("postgres", &database);
    let observer = app
        .resolve::<DatabaseManager>()
        .await
        .connect(ConnectionConfig::new(url))?;
    observer
        .query(laravel::db::AssertSqlSafe(format!(
            "DROP DATABASE IF EXISTS {name} WITH (FORCE)"
        )))
        .statement()
        .await?;
    app.command("migrate --force").await.assert_successful();
    let connection = app.resolve::<DatabaseManager>().await.connection("postgres")?;
    // pg_buffercache ships with PostgreSQL and, like PostGIS, owns views...
    connection
        .query(
            "CREATE EXTENSION pg_buffercache; \
             CREATE TABLE spatial_ref_sys (id INT); \
             CREATE TABLE events (id INT) PARTITION BY RANGE (id); \
             CREATE TABLE events_2026 PARTITION OF events FOR VALUES FROM (1) TO (100); \
             CREATE VIEW user_ids AS SELECT id FROM users; \
             CREATE MATERIALIZED VIEW user_id_mv AS SELECT id FROM user_ids; \
             CREATE MATERIALIZED VIEW standalone_mv AS SELECT 1 AS one; \
             CREATE MATERIALIZED VIEW buffercache_count AS SELECT count(*) AS total FROM pg_buffercache; \
             CREATE FUNCTION add_ints(INT, INT) RETURNS INT LANGUAGE sql IMMUTABLE AS 'SELECT $1 + $2'; \
             CREATE AGGREGATE sum_ints(INT) (SFUNC = add_ints, STYPE = INT, INITCOND = '0');",
        )
        .unprepared()
        .await?;

    let first = app.command("migrate:fresh").await;
    let second = app.command("migrate:fresh").await;
    let views = connection
        .query(
            "SELECT string_agg(viewname, ',' ORDER BY viewname) FROM pg_views \
             WHERE schemaname = 'public' AND viewname IN ('pg_buffercache', 'user_ids')",
        )
        .scalar::<Option<String>>()
        .await?
        .flatten();
    let remaining = connection
        .query(
            "SELECT (SELECT count(*) FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
                WHERE n.nspname = 'public' \
                AND c.relname IN ('spatial_ref_sys', 'events', 'events_2026', 'user_id_mv', 'standalone_mv', 'buffercache_count')) \
             + (SELECT count(*) FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace \
                WHERE n.nspname = 'public' AND p.proname IN ('add_ints', 'sum_ints'))",
        )
        .scalar::<i64>()
        .await?;

    connection.close().await;
    observer
        .query(laravel::db::AssertSqlSafe(format!("DROP DATABASE {name} WITH (FORCE)")))
        .statement()
        .await?;
    first.assert_successful();
    second.assert_successful();
    assert_eq!(views, Some("pg_buffercache".to_owned()));
    assert_eq!(remaining, Some(0));
    Ok(())
}

#[cfg(feature = "database-mysql")]
#[tokio::test]
#[ignore = "requires LARAVEL_TEST_MYSQL_URL pointing to a disposable database"]
async fn mysql_migrate_force_creates_a_missing_database_and_fresh_drops_its_tables() -> laravel::Result<()> {
    let url = std::env::var("LARAVEL_TEST_MYSQL_URL")?;
    let (missing, name) = missing_database(&url, "laravel_missing");
    let app = on_server("mysql", &missing);
    let observer = app
        .resolve::<DatabaseManager>()
        .await
        .connect(ConnectionConfig::new(url))?;
    observer
        .query(laravel::db::AssertSqlSafe(format!("DROP DATABASE IF EXISTS `{name}`")))
        .statement()
        .await?;

    app.command("migrate --force")
        .await
        .assert_successful()
        .assert_error_output_contains(&format!("Database `{name}` created."));
    assert_eq!(recorded(&app, "mysql").await?, ran(&[(USERS, 1), (INDEX, 1)]));

    let connection = app.resolve::<DatabaseManager>().await.connection("mysql")?;
    connection
        .query("CREATE TABLE a_teams (id BIGINT PRIMARY KEY) ENGINE = InnoDB")
        .statement()
        .await?;
    connection
        .query("CREATE TABLE z_members (team_id BIGINT NOT NULL, FOREIGN KEY (team_id) REFERENCES a_teams (id)) ENGINE = InnoDB")
        .statement()
        .await?;
    connection.query("INSERT INTO a_teams (id) VALUES (1)").insert().await?;
    connection
        .query("INSERT INTO z_members (team_id) VALUES (1)")
        .insert()
        .await?;
    connection
        .query("CREATE VIEW member_teams AS SELECT team_id FROM z_members")
        .statement()
        .await?;
    app.command("migrate:fresh").await.assert_successful();
    let tables = connection
        .query(
            "SELECT GROUP_CONCAT(table_name ORDER BY table_name) FROM information_schema.tables \
             WHERE table_schema = DATABASE()",
        )
        .scalar::<String>()
        .await?;
    let checks = connection.query("SELECT @@FOREIGN_KEY_CHECKS").scalar::<i64>().await?;

    connection.close().await;
    observer
        .query(laravel::db::AssertSqlSafe(format!("DROP DATABASE `{name}`")))
        .statement()
        .await?;
    assert_eq!(tables, Some("migrations,users".to_owned()));
    assert_eq!(checks, Some(1), "fresh should turn foreign key checks back on");
    Ok(())
}

#[cfg(feature = "database-mysql")]
#[tokio::test]
#[ignore = "requires LARAVEL_TEST_MYSQL_URL pointing to a disposable MySQL or MariaDB database"]
async fn mysql_sessions_user_id_can_reference_an_id_column() -> laravel::Result<()> {
    mod sessions {
        laravel::session::table!();
    }

    let url = crate::support::mysql_or_mariadb_url().await?;
    let config = crate::support::fresh_database(&url, "laravel_sessions_user_id").await?;
    let connection = DatabaseManager::new(&Default::default(), "/tmp").connect(config)?;
    connection
        .schema()
        .create("users", |table| {
            table.id();
        })
        .await?;
    connection.transaction(sessions::migrate).await?;

    // MySQL only adds a foreign key between columns of the same type, signedness included...
    let constrained = connection
        .schema()
        .alter("sessions", |table| {
            table.foreign("user_id").references("users", "id");
        })
        .await;

    connection.close().await;
    constrained
}

#[cfg(all(feature = "ai", feature = "database-mysql"))]
#[tokio::test]
#[ignore = "requires LARAVEL_TEST_MYSQL_URL pointing to a disposable MySQL or MariaDB database"]
async fn mysql_creates_the_agent_conversation_tables() -> laravel::Result<()> {
    mod conversations {
        laravel::ai::tables!();
    }

    let url = crate::support::mysql_or_mariadb_url().await?;
    let config = crate::support::fresh_database(&url, "laravel_agent_conversations").await?;
    let connection = DatabaseManager::new(&Default::default(), "/tmp").connect(config)?;

    let migrated = connection.transaction(conversations::migrate).await;

    connection.close().await;
    migrated
}

#[cfg(feature = "database-postgres")]
#[tokio::test]
async fn migrate_fails_fast_when_the_database_server_is_not_running() -> laravel::Result<()> {
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    drop(listener);

    let url = format!("postgres://postgres@127.0.0.1:{port}/laravel");
    let app = on_server("postgres", &url);

    let migrate = tokio::time::timeout(std::time::Duration::from_secs(10), app.command("migrate"))
        .await
        .expect("migrate should fail fast on connection refused instead of waiting for acquire_timeout");
    migrate.assert_failed();
    migrate.assert_error_output_contains(&format!(
        "couldn't connect to database `postgres` at `127.0.0.1:{port}`; make sure the database server is running"
    ));
    assert!(
        !migrate.error_output().contains("pool timed out"),
        "expected connection refused, not pool timeout: {}",
        migrate.error_output()
    );
    Ok(())
}
