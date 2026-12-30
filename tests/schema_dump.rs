use laravel::Application;
use laravel::config::Env;
use laravel::config::database::ConnectionConfig;
use laravel::db::{self, DatabaseManager, Migrations, SchemaDumps};
use laravel::testing::MakesConsoleRequests;

use crate::migrations::{audits, users};
use crate::support::TempDir;

const USERS: &str = "2026_01_01_000000_create_users_table";
const INDEX: &str = "2026_01_02_000000_index_users_email";
const AUDITS: &str = "2026_01_01_120000_create_audits_table";
const FIXTURE: &str = include_str!("fixtures/schema/primary-schema.sql");

fn embedded() -> SchemaDumps {
    db::schema!("tests/fixtures/schema")
}

/// An application in `root` whose `primary` connection is `url`.
fn application(root: &TempDir, url: &str, migrations: Migrations, dumps: Option<SchemaDumps>) -> Application {
    let url = url.to_owned();
    let builder = Application::configure()
        .replace_env(Env::from_iter([
            ("APP_ENV", "testing"),
            ("APP_BASE_PATH", root.to_str().unwrap()),
        ]))
        .with_config(move |config, _| {
            let mut connection = ConnectionConfig::new(url);
            connection.max_connections = 1;
            config.database.default = "primary".into();
            config.database.connections.insert("primary".into(), connection);
        })
        .with_migrations(migrations);
    match dumps {
        Some(dumps) => builder.with_schema(dumps),
        None => builder,
    }
    .create()
}

fn sqlite(root: &TempDir) -> String {
    format!("sqlite://{}?mode=rwc", root.join("database.sqlite").display())
}

async fn recorded(app: &Application) -> laravel::Result<Vec<(String, i64)>> {
    let connection = app.resolve::<DatabaseManager>().await.default_connection()?;
    let rows = connection
        .query("SELECT migration, batch FROM migrations ORDER BY batch, migration")
        .select()
        .await?;
    rows.iter()
        .map(|row| Ok((row.try_get("migration")?, row.try_get("batch")?)))
        .collect()
}

async fn has_table(app: &Application, table: &str) -> laravel::Result<bool> {
    let connection = app.resolve::<DatabaseManager>().await.default_connection()?;
    connection.schema().has_table(table).await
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
async fn schema_dump_writes_the_sqlite_schema_with_the_migrations_rows() -> laravel::Result<()> {
    let root = TempDir::new("schema-dump-sqlite");
    let app = application(&root, &sqlite(&root), users(), None);
    app.command("migrate").await.assert_successful();
    let connection = app.resolve::<DatabaseManager>().await.default_connection()?;
    for statement in [
        "CREATE VIRTUAL TABLE users_search USING fts5(email)",
        "CREATE INDEX users_id_email_index ON users (id, email) -- for exports",
    ] {
        connection.query(statement).statement().await?;
    }

    app.command("schema:dump")
        .await
        .assert_successful()
        .assert_error_output_contains("Database schema dumped to `database/schema/primary-schema.sql`.");
    let dump = std::fs::read_to_string(root.join("database/schema/primary-schema.sql"))?;
    assert!(dump.contains("CREATE TABLE users"), "{dump}");
    assert!(dump.contains("CREATE INDEX users_email_index"), "{dump}");
    assert!(dump.contains("CREATE VIRTUAL TABLE users_search"), "{dump}");
    assert!(
        !dump.contains("users_search_data"),
        "shadow tables are left out: {dump}"
    );
    assert!(
        !dump.contains("sqlite_sequence"),
        "SQLite's own tables are left out: {dump}"
    );
    assert!(
        dump.contains(&format!("INSERT INTO migrations VALUES(1,'{USERS}',1);")),
        "{dump}"
    );
    assert!(
        dump.contains(&format!("INSERT INTO migrations VALUES(2,'{INDEX}',1);")),
        "{dump}"
    );

    app.command("schema:dump --without-migration-data --path=dumps/schema.sql")
        .await
        .assert_successful()
        .assert_error_output_contains("Database schema dumped to `dumps/schema.sql`.");
    let dump = std::fs::read_to_string(root.join("dumps/schema.sql"))?;
    assert!(dump.contains("CREATE TABLE users"), "{dump}");
    assert!(!dump.contains("INSERT"), "{dump}");

    app.command("migrate:fresh")
        .await
        .assert_successful()
        .assert_error_output_contains("Loading schema dump `database/schema/primary-schema.sql`...");
    assert!(has_table(&app, "users_search").await?);
    assert_eq!(recorded(&app).await?, ran(&[(USERS, 1), (INDEX, 1)]));
    Ok(())
}

#[tokio::test]
async fn prune_deletes_the_migration_files_and_keeps_the_directory() -> laravel::Result<()> {
    let root = TempDir::with_files(
        "schema-dump-prune",
        &[
            (&format!("database/migrations/{USERS}.rs"), "// users"),
            (&format!("database/migrations/{INDEX}.rs"), "// index"),
            (
                "database/migrations/0001_01_01_000001_create_cache_table.rs",
                "laravel::cache::tables!();\n",
            ),
            ("database/migrations/README.md", "notes"),
            ("database/migrations/nested/2026_01_03_000000_kept.rs", "// kept"),
        ],
    );
    let app = application(&root, &sqlite(&root), users(), None);
    app.command("migrate").await.assert_successful();

    app.command("schema:dump --prune")
        .await
        .assert_successful()
        .assert_error_output_contains("Database schema dumped to `database/schema/primary-schema.sql`.")
        .assert_error_output_contains("3 migrations pruned.");
    let mut left: Vec<_> = std::fs::read_dir(root.join("database/migrations"))?
        .map(|entry| entry.map(|entry| entry.file_name().to_string_lossy().into_owned()))
        .collect::<Result<_, _>>()?;
    left.sort();
    assert_eq!(left, [".gitkeep", "README.md", "nested"]);
    assert!(root.join("database/schema/primary-schema.sql").is_file());
    Ok(())
}

#[tokio::test]
async fn programmatic_migrations_count_only_changes_after_the_dump() -> laravel::Result<()> {
    let root = TempDir::new("schema-programmatic");
    let app = application(&root, "sqlite::memory:", audits(), Some(embedded()));

    assert_eq!(app.scope(db::migrate).await?, 1);
    assert_eq!(app.scope(db::migrate).await?, 0);
    assert_eq!(recorded(&app).await?, ran(&[(USERS, 1), (INDEX, 1), (AUDITS, 2)]));
    Ok(())
}

#[tokio::test]
async fn migrate_loads_the_dump_from_disk_into_a_new_database_then_runs_pending_migrations() -> laravel::Result<()> {
    let root = TempDir::with_files("schema-load-sqlite", &[("database/schema/primary-schema.sql", FIXTURE)]);
    let app = application(&root, &sqlite(&root), audits(), None);

    let migrate = app.command("migrate").await;
    migrate.assert_successful();
    migrate.assert_error_output_contains("Loading schema dump `database/schema/primary-schema.sql`...");
    migrate.assert_error_output_contains("1 migration ran.");
    assert_eq!(recorded(&app).await?, ran(&[(USERS, 1), (INDEX, 1), (AUDITS, 2)]));
    assert!(has_table(&app, "users").await?);

    let again = app.command("migrate").await;
    again.assert_successful();
    assert!(!again.error_output().contains("Loading schema dump `"));

    let status = app.command("migrate:status").await;
    status.assert_successful();
    assert_eq!(status_line(status.output(), AUDITS), format!("{AUDITS} 2 ran"));
    assert!(!status.output().contains(USERS));
    // A blank line sets the count apart from the listing above it, and `-q` drops both...
    assert_eq!(
        status.error_output(),
        "\n2 migrations are squashed into the schema dump.\n"
    );
    let quiet = app.command("migrate:status -q").await;
    quiet.assert_successful();
    assert_eq!((quiet.output(), quiet.error_output()), ("", ""));

    let fresh = app.command("migrate:fresh").await;
    fresh.assert_successful();
    fresh.assert_error_output_contains("Loading schema dump `");
    assert_eq!(recorded(&app).await?, ran(&[(USERS, 1), (INDEX, 1), (AUDITS, 2)]));
    Ok(())
}

#[tokio::test]
async fn an_embedded_dump_loads_into_an_in_memory_database_and_schema_only_skips_migrations() -> laravel::Result<()> {
    let root = TempDir::new("schema-load-memory");
    let app = application(&root, "sqlite::memory:", audits(), Some(embedded()));

    let migrate = app.command("migrate --schema-only").await;
    migrate.assert_successful();
    migrate.assert_error_output_contains("Loading schema dump `");
    assert_eq!(recorded(&app).await?, ran(&[(USERS, 1), (INDEX, 1)]));
    assert!(has_table(&app, "users").await?);
    assert!(!has_table(&app, "audits").await?);

    let status = app.command("migrate:status").await;
    assert_eq!(
        status_line(status.output(), AUDITS),
        format!("{AUDITS} pending, out of order")
    );
    assert_eq!(
        status.error_output(),
        "\n2 migrations are squashed into the schema dump.\n"
    );
    Ok(())
}

#[tokio::test]
async fn status_with_only_squashed_migrations_says_how_many() -> laravel::Result<()> {
    let root = TempDir::new("schema-status");
    let app = application(&root, "sqlite::memory:", Migrations::default(), Some(embedded()));
    app.command("migrate").await.assert_successful();
    let connection = app.resolve::<DatabaseManager>().await.default_connection()?;
    db::query!(connection, "DELETE FROM migrations WHERE migration = {INDEX}")
        .delete()
        .await?;

    let status = app.command("migrate:status").await;
    status.assert_successful();
    // Without a listing, the count replaces `No migrations found.` with no blank line before it...
    assert_eq!(status.error_output(), "1 migration is squashed into the schema dump.\n");
    Ok(())
}

#[tokio::test]
async fn schema_path_loads_another_dump_and_a_missing_one_just_migrates() -> laravel::Result<()> {
    let root = TempDir::with_files("schema-path", &[("dumps/users.sql", FIXTURE)]);
    let app = application(&root, "sqlite::memory:", audits(), None);

    app.command("migrate --schema-path=dumps/missing.sql")
        .await
        .assert_successful()
        .assert_error_output_contains("1 migration ran.");
    assert_eq!(recorded(&app).await?, ran(&[(AUDITS, 1)]));

    let fresh = app.command("migrate:fresh --schema-path=dumps/users.sql").await;
    fresh.assert_successful();
    fresh.assert_error_output_contains("Loading schema dump `");
    assert_eq!(recorded(&app).await?, ran(&[(USERS, 1), (INDEX, 1), (AUDITS, 2)]));
    Ok(())
}

#[tokio::test]
async fn a_failing_dump_fails_migrate() -> laravel::Result<()> {
    let root = TempDir::with_files(
        "schema-broken",
        &[("database/schema/primary-schema.sql", "CREATE TABLE (;")],
    );
    let app = application(&root, &sqlite(&root), audits(), None);

    app.command("migrate")
        .await
        .assert_failed()
        .assert_error_output_contains("loading the schema dump `");
    Ok(())
}

#[test]
fn refresh_database_builds_test_databases_from_the_embedded_dump() -> laravel::Result<()> {
    let root = TempDir::new("schema-refresh");
    for url in ["sqlite::memory:".to_owned(), sqlite(&root)] {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async {
                let app = Application::configure()
                    .replace_env(Env::from_iter([
                        ("APP_ENV", "testing"),
                        ("APP_BASE_PATH", root.to_str().unwrap()),
                        ("DB_CONNECTION", "primary"),
                        ("DATABASE_URL", url.as_str()),
                    ]))
                    .with_migrations(audits())
                    .with_schema(embedded())
                    .refresh_database()
                    .create();
                assert_eq!(
                    recorded(&app).await?,
                    ran(&[(USERS, 1), (INDEX, 1), (AUDITS, 2)]),
                    "{url}"
                );
                assert!(has_table(&app, "users").await?);
                Ok::<_, laravel::Error>(())
            })?;
    }
    Ok(())
}

/// Create a user whose password is `p"#\w`, which the clients must neither split nor unescape,
/// and return `url` signed in as it.
#[cfg(any(feature = "database-postgres", feature = "database-mysql"))]
async fn with_user(url: &str, user: &str, connection: &str, create: &str) -> laravel::Result<String> {
    let app = Application::configure()
        .replace_env(Env::from_iter([("APP_ENV", "testing"), ("DB_CONNECTION", connection)]))
        .create();
    let admin = app
        .resolve::<DatabaseManager>()
        .await
        .connect(ConnectionConfig::new(url))?;
    admin.query(db::AssertSqlSafe(create.to_owned())).unprepared().await?;
    admin.close().await;

    let (scheme, rest) = url.split_once("://").expect("the URL should have a scheme");
    let (_, host) = rest.split_once('@').expect("the URL should have credentials");
    Ok(format!("{scheme}://{user}:p%22%23%5Cw@{host}"))
}

/// Dump one database, then build a new one from the dump and again after `migrate:fresh`.
#[cfg(any(feature = "database-postgres", feature = "database-mysql"))]
async fn round_trip(url: &str, connection: &'static str, setup: &str, expected: &[&str]) -> laravel::Result<()> {
    let (server, _) = url.rsplit_once('/').expect("the URL should name a database");
    let source = format!("laravel_dump_{}", std::process::id());
    let target = format!("laravel_load_{}", std::process::id());
    let root = TempDir::new("schema-round-trip");
    let on = |database: &str, migrations: Migrations| {
        let url = format!("{server}/{database}");
        Application::configure()
            .replace_env(Env::from_iter([
                ("APP_ENV", "testing"),
                ("APP_BASE_PATH", root.to_str().unwrap()),
                ("DB_CONNECTION", connection),
                ("DATABASE_URL", url.as_str()),
            ]))
            .with_config(move |config, _| {
                if let Some(connection) = config.database.connections.get_mut(connection) {
                    connection.max_connections = 1;
                }
            })
            .with_migrations(migrations)
            .create()
    };
    let drop = async |database: &str| -> laravel::Result<()> {
        let app = on("", Migrations::default());
        let manager = app.resolve::<DatabaseManager>().await;
        let observer = manager.connect(ConnectionConfig::new(url))?;
        let sql = match connection {
            "postgres" => format!("DROP DATABASE IF EXISTS \"{database}\" WITH (FORCE)"),
            _ => format!("DROP DATABASE IF EXISTS `{database}`"),
        };
        observer.query(db::AssertSqlSafe(sql)).statement().await?;
        observer.close().await;
        Ok(())
    };
    drop(&source).await?;
    drop(&target).await?;

    let dumped = on(&source, users());
    dumped.command("migrate --force").await.assert_successful();
    let database = dumped.resolve::<DatabaseManager>().await.default_connection()?;
    if !setup.is_empty() {
        database.query(db::AssertSqlSafe(setup.to_owned())).unprepared().await?;
    }
    dumped
        .command(&format!("schema:dump --database={connection}"))
        .await
        .assert_successful()
        .assert_error_output_contains(&format!(
            "Database schema dumped to `database/schema/{connection}-schema.sql`."
        ));
    let path = root.join(format!("database/schema/{connection}-schema.sql"));
    let dump = std::fs::read_to_string(&path)?;
    for fragment in expected {
        assert!(dump.contains(fragment), "the dump should contain `{fragment}`:\n{dump}");
    }
    assert!(!dump.contains("AUTO_INCREMENT="), "{dump}");
    database.close().await;

    // The one pooled connection reads the empty `migrations` table before the load replaces it...
    // with one whose `batch` column has another type, as a dump from elsewhere may...
    let replaced = root.join("replaced-migrations.sql");
    std::fs::write(
        &replaced,
        format!(
            "CREATE TABLE migrations (id BIGINT NOT NULL PRIMARY KEY, migration VARCHAR(255) NOT NULL, \
             batch BIGINT NOT NULL);\nINSERT INTO migrations (id, migration, batch) VALUES (1, '{USERS}', 1);\n"
        ),
    )?;
    let empty = on(&target, Migrations::default());
    empty
        .command("migrate --force --schema-path=missing.sql")
        .await
        .assert_successful();
    empty.command("migrate:status").await.assert_successful();
    let migrate = empty
        .command(&format!("migrate --schema-path={}", replaced.display()))
        .await;
    migrate.assert_successful();
    migrate.assert_error_output_contains("Loading schema dump `");
    assert_eq!(recorded(&empty).await?, ran(&[(USERS, 1)]));
    empty.command("migrate:status").await.assert_successful();
    empty
        .resolve::<DatabaseManager>()
        .await
        .default_connection()?
        .close()
        .await;
    drop(&target).await?;

    let loaded = on(&target, audits());
    let migrate = loaded.command("migrate --force").await;
    migrate.assert_successful();
    migrate.assert_error_output_contains("Loading schema dump `");
    assert_eq!(recorded(&loaded).await?, ran(&[(USERS, 1), (INDEX, 1), (AUDITS, 2)]));
    assert!(has_table(&loaded, "users").await?);

    let fresh = loaded.command("migrate:fresh").await;
    fresh.assert_successful();
    fresh.assert_error_output_contains("Loading schema dump `");
    assert_eq!(recorded(&loaded).await?, ran(&[(USERS, 1), (INDEX, 1), (AUDITS, 2)]));

    std::fs::write(&path, "CREATE TABLE broken (;\nCREATE TABLE after_error (id INT);\n")?;
    let line = match connection {
        "postgres" => "`psql` failed: psql:<stdin>:2: ERROR:  syntax error",
        _ => "loading the schema dump `database/schema/mysql-schema.sql` failed: `mysql` failed: ",
    };
    let failed = loaded.command("migrate:fresh").await;
    failed.assert_failed();
    failed.assert_error_output_contains(line);
    if connection != "postgres" {
        failed.assert_error_output_contains(" at line 1");
    }
    let after_error = has_table(&loaded, "after_error").await?;

    // Without a dump, `migrate:fresh` drops what the last one created, and runs again cleanly...
    std::fs::remove_file(&path)?;
    loaded.command("migrate:fresh").await.assert_successful();
    loaded.command("migrate:fresh").await.assert_successful();
    assert_eq!(recorded(&loaded).await?, ran(&[(AUDITS, 1)]));
    loaded
        .resolve::<DatabaseManager>()
        .await
        .default_connection()?
        .close()
        .await;

    drop(&source).await?;
    drop(&target).await?;
    assert!(!after_error, "loading should stop at the first failing statement");
    Ok(())
}

#[cfg(feature = "database-postgres")]
#[tokio::test]
#[ignore = "requires LARAVEL_TEST_POSTGRES_URL and PostgreSQL's client"]
async fn postgres_dumps_and_loads_a_schema() -> laravel::Result<()> {
    let url = std::env::var("LARAVEL_TEST_POSTGRES_URL")?;
    let role = format!("laravel_quote_{}", std::process::id());
    let url = with_user(
        &url,
        &role,
        "postgres",
        &format!("CREATE ROLE {role} LOGIN CREATEDB PASSWORD 'p\"#\\w'"),
    )
    .await?;
    round_trip(
        &url,
        "postgres",
        "CREATE EXTENSION IF NOT EXISTS citext; \
         CREATE TYPE mood AS ENUM ('happy', 'sad'); \
         CREATE DOMAIN positive AS integer CHECK (VALUE > 0); \
         CREATE FUNCTION add_one(integer) RETURNS integer LANGUAGE sql IMMUTABLE AS 'SELECT $1 + 1'; \
         CREATE SEQUENCE invoice_numbers; \
         CREATE TABLE tags (name citext NOT NULL, mood mood NOT NULL, rank positive NOT NULL);",
        &[
            "CREATE TABLE public.users",
            "CREATE INDEX users_email_index",
            "CREATE TYPE public.mood AS ENUM",
            "CREATE DOMAIN public.positive",
            "CREATE FUNCTION public.add_one",
            "CREATE SEQUENCE public.invoice_numbers",
            USERS,
        ],
    )
    .await?;
    postgres_leftovers(&url).await
}

/// A connection whose password comes from a provider, such as an RDS IAM token, gives
/// `pg_dump` that password, as the pool gives each new connection.
#[cfg(feature = "database-postgres")]
#[tokio::test]
#[ignore = "requires LARAVEL_TEST_POSTGRES_URL and PostgreSQL's client"]
async fn postgres_dumps_log_in_with_the_provided_password() -> laravel::Result<()> {
    let url = std::env::var("LARAVEL_TEST_POSTGRES_URL")?;
    let name = format!("laravel_provided_{}", std::process::id());
    let admin = DatabaseManager::new(&Default::default(), "/tmp").connect(ConnectionConfig::new(&url))?;
    for sql in [
        format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)"),
        format!("DROP ROLE IF EXISTS {name}"),
        format!("CREATE ROLE {name} LOGIN PASSWORD 'token-{name}'"),
        format!("CREATE DATABASE {name} OWNER {name}"),
    ] {
        admin.query(db::AssertSqlSafe(sql)).unprepared().await?;
    }
    admin.close().await;

    let mut signed_in = reqwest::Url::parse(&url)?;
    signed_in.set_username(&name).unwrap();
    signed_in.set_password(None).unwrap();
    signed_in.set_path(&name);
    let root = TempDir::new("schema-provided-password");
    let app = Application::configure()
        .replace_env(Env::from_iter([
            ("APP_ENV", "testing"),
            ("APP_BASE_PATH", root.to_str().unwrap()),
            ("DB_CONNECTION", "postgres"),
            ("DATABASE_URL", signed_in.as_str()),
        ]))
        .with_config(|config, _| {
            let postgres = config.database.connections.remove("postgres").unwrap();
            let token = format!("token-laravel_provided_{}", std::process::id());
            config.database.connections.insert(
                "postgres".into(),
                postgres.password_provider(move |_| {
                    let token = token.clone();
                    async move { Ok(token) }
                }),
            );
        })
        .create();
    app.command("schema:dump --database=postgres").await.assert_successful();
    let dump = std::fs::read_to_string(root.join("database/schema/postgres-schema.sql"))?;
    assert!(dump.contains("PostgreSQL database dump"), "{dump}");
    Ok(())
}

/// `round_trip` leaves no user-defined object behind, but keeps the extension and its type.
#[cfg(feature = "database-postgres")]
async fn postgres_leftovers(url: &str) -> laravel::Result<()> {
    let (server, _) = url.rsplit_once('/').expect("the URL should name a database");
    let name = format!("laravel_leftovers_{}", std::process::id());
    let root = TempDir::new("schema-leftovers");
    let app = Application::configure()
        .replace_env(Env::from_iter([
            ("APP_ENV", "testing"),
            ("APP_BASE_PATH", root.to_str().unwrap()),
            ("DB_CONNECTION", "postgres"),
            ("DATABASE_URL", format!("{server}/{name}").as_str()),
        ]))
        .with_migrations(audits())
        .create();
    app.command("migrate --force").await.assert_successful();
    let connection = app.resolve::<DatabaseManager>().await.default_connection()?;
    connection
        .query(
            "CREATE EXTENSION IF NOT EXISTS citext; \
             CREATE TYPE mood AS ENUM ('happy'); CREATE TYPE pair AS (a int, b int); \
             CREATE FUNCTION add_one(integer) RETURNS integer LANGUAGE sql IMMUTABLE AS 'SELECT $1 + 1'; \
             CREATE DOMAIN positive AS integer CHECK (add_one(VALUE) > 1); \
             CREATE PROCEDURE noop() LANGUAGE sql AS 'SELECT 1'; CREATE SEQUENCE invoice_numbers;",
        )
        .unprepared()
        .await?;
    app.command("migrate:fresh").await.assert_successful();
    let left = connection
        .query(
            "SELECT (SELECT count(*) FROM pg_type t JOIN pg_namespace n ON n.oid = t.typnamespace \
                WHERE n.nspname = 'public' AND t.typname IN ('mood', 'pair', 'positive')) \
             + (SELECT count(*) FROM pg_proc WHERE proname IN ('add_one', 'noop')) \
             + (SELECT count(*) FROM pg_class WHERE relname = 'invoice_numbers')",
        )
        .scalar::<i64>()
        .await?;
    let citext = connection
        .query("SELECT count(*) FROM pg_type WHERE typname = 'citext'")
        .scalar::<i64>()
        .await?;
    connection.close().await;
    let observer = app
        .resolve::<DatabaseManager>()
        .await
        .connect(ConnectionConfig::new(url))?;
    observer
        .query(db::AssertSqlSafe(format!("DROP DATABASE \"{name}\" WITH (FORCE)")))
        .statement()
        .await?;
    assert_eq!(left, Some(0));
    assert_eq!(citext, Some(1), "the extension's type stays");
    Ok(())
}

#[cfg(feature = "database-mysql")]
#[tokio::test]
#[ignore = "requires LARAVEL_TEST_MYSQL_URL and MySQL's client"]
async fn mysql_dumps_and_loads_a_schema() -> laravel::Result<()> {
    let url = std::env::var("LARAVEL_TEST_MYSQL_URL")?;
    let user = format!("laravel_quote_{}", std::process::id());
    let create = format!("CREATE USER '{user}'@'%' IDENTIFIED BY 'p\"#\\\\w'; GRANT ALL ON *.* TO '{user}'@'%'");
    let url = with_user(&url, &user, "mysql", &create).await?;
    round_trip(
        &url,
        "mysql",
        "",
        &[
            "CREATE TABLE `users`",
            &format!("INSERT INTO `migrations` (`id`, `migration`, `batch`) VALUES (1,'{USERS}',1);"),
        ],
    )
    .await
}
