#![cfg(feature = "database-sqlite")]

use std::time::Duration;

use laravel::config::Env;
use laravel::config::database::{ConnectionConfig, Database, Endpoint, Host, Source, SqliteOptions};
use laravel::db::{DatabaseManager, Driver};

fn manager() -> DatabaseManager {
    DatabaseManager::new(&Database::default(), "/tmp")
}

#[tokio::test]
async fn initialization_runs_on_each_physical_connection_and_replacement() -> laravel::Result<()> {
    let directory = tempfile::tempdir()?;
    let url = format!("sqlite://{}?mode=rwc", directory.path().join("init.sqlite").display());
    let connection = manager().connect(
        ConnectionConfig::new(url)
            .initialize("CREATE TEMP TABLE session_policy (value INTEGER)")
            .initialize("INSERT INTO session_policy VALUES (42)"),
    )?;
    let mut first = connection.begin().await?;
    assert_eq!(
        first.query("SELECT value FROM session_policy").scalar::<i64>().await?,
        Some(42)
    );
    assert_eq!(
        connection
            .query("SELECT value FROM session_policy")
            .scalar::<i64>()
            .await?,
        Some(42)
    );

    drop(first);
    let mut second = connection.begin().await?;
    assert_eq!(
        second.query("SELECT value FROM session_policy").scalar::<i64>().await?,
        Some(42)
    );
    assert_eq!(
        connection
            .query("SELECT value FROM session_policy")
            .scalar::<i64>()
            .await?,
        Some(42)
    );
    second.commit().await?;
    Ok(())
}

#[tokio::test]
async fn endpoint_url_replaces_base_url_but_keeps_initialization() -> laravel::Result<()> {
    let mut config = ConnectionConfig::new("sqlite://missing/native.sqlite").initialize("PRAGMA cache_size = 1234");
    config.write = Some(Endpoint::new("sqlite::memory:"));
    let connection = manager().connect(config)?;
    assert_eq!(connection.query("PRAGMA cache_size").scalar::<i64>().await?, Some(1234));
    Ok(())
}

#[tokio::test]
async fn sqlite_urls_accept_journal_mode_synchronous_and_busy_timeout() -> laravel::Result<()> {
    let directory = tempfile::tempdir()?;
    let connection = manager().connect(ConnectionConfig::new(format!(
        "sqlite://{}?mode=rwc&journal_mode=wal&synchronous=normal&busy_timeout=1500",
        directory.path().join("app.sqlite").display()
    )))?;
    assert_eq!(
        connection
            .query("PRAGMA journal_mode")
            .scalar::<String>()
            .await?
            .as_deref(),
        Some("wal")
    );
    assert_eq!(connection.query("PRAGMA synchronous").scalar::<i64>().await?, Some(1));
    assert_eq!(
        connection.query("PRAGMA busy_timeout").scalar::<i64>().await?,
        Some(1500)
    );

    let invalid = async |url: &str| {
        manager()
            .connect(ConnectionConfig::new(url))
            .unwrap()
            .query("SELECT 1")
            .select()
            .await
            .unwrap_err()
            .to_string()
    };
    assert!(
        invalid("sqlite::memory:?busy_timeout=5s")
            .await
            .contains(r#"unknown value "5s" for `busy_timeout`"#)
    );
    assert!(
        invalid("sqlite::memory:?journal_mode=sideways")
            .await
            .contains("journal_mode")
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn sqlite_connections_open_through_the_named_vfs() -> laravel::Result<()> {
    let directory = tempfile::tempdir()?;
    let from_url = directory.path().join("url.sqlite");
    let from_options = directory.path().join("options.sqlite");
    let url = format!("sqlite://{}?mode=rwc&vfs=unix-dotfile", from_url.display());
    let options = SqliteOptions::new()
        .filename(&from_options)
        .vfs("unix-dotfile")
        .create_if_missing(true);

    for (path, config) in [
        (from_url, ConnectionConfig::new(url)),
        (from_options, ConnectionConfig::sqlite(options)),
    ] {
        let connection = manager().connect(config)?;
        let mut transaction = connection.begin().await?;
        transaction.query("CREATE TABLE users (id INTEGER)").statement().await?;
        // Only the `unix-dotfile` VFS locks a database with a `.lock` entry beside it.
        assert!(path.with_extension("sqlite.lock").exists());
        transaction.commit().await?;
    }
    Ok(())
}

#[tokio::test]
async fn sqlite_connections_reject_empty_and_unregistered_vfs_names() -> laravel::Result<()> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("app.sqlite");

    for (vfs, message) in [
        ("", "SQLite `vfs` must not be empty"),
        ("missing", "no such vfs: missing"),
    ] {
        let url = format!("sqlite://{}?mode=rwc&vfs={vfs}", path.display());
        let error = manager()
            .connect(ConnectionConfig::new(url))?
            .query("SELECT 1")
            .select()
            .await
            .unwrap_err();
        assert!(
            error.chain().any(|cause| cause.to_string().contains(message)),
            "{error:?}"
        );
    }
    assert!(!path.exists());
    Ok(())
}

#[tokio::test]
async fn failed_initialization_never_leases_a_connection() -> laravel::Result<()> {
    let mut config = ConnectionConfig::new("sqlite::memory:").initialize("SELECT * FROM missing_session_table");
    config.acquire_timeout = Duration::from_millis(100).into();
    let connection = manager().connect(config)?;
    assert!(connection.query("SELECT 1").select().await.is_err());
    Ok(())
}

#[test]
fn debug_redacts_url_credentials_and_initialization() {
    let config = ConnectionConfig::new("postgres://app:secret-password@localhost/app")
        .initialize("SELECT 'secret-session-value'");
    let debug = format!("{config:?}");
    assert!(!debug.contains("secret"));
}

#[cfg(feature = "database-mysql")]
#[test]
fn the_source_tells_mysql_and_mariadb_apart() -> laravel::Result<()> {
    let driver = |config: ConnectionConfig| manager().connect(config).map(|connection| connection.driver());
    assert_eq!(
        driver(ConnectionConfig::new("mysql://app@localhost/app"))?,
        Driver::MySql
    );
    assert_eq!(
        driver(ConnectionConfig::new("mariadb://app@localhost/app"))?,
        Driver::MariaDb
    );
    Ok(())
}

#[cfg(feature = "database-mysql")]
#[tokio::test]
async fn mariadb_url_scheme_selects_its_driver() -> laravel::Result<()> {
    use laravel::Application;
    use laravel::db;

    let app = Application::configure()
        .replace_env(Env::from_iter([
            ("DB_CONNECTION", "primary"),
            ("DATABASE_URL", "mariadb://app:secret@127.0.0.1:1/app"),
        ]))
        .create();

    app.scope(async || {
        assert_eq!(db::default_connection()?.driver(), Driver::MariaDb);
        Ok(())
    })
    .await
}

#[test]
fn database_url_replaces_the_default_connection_s_url_and_keeps_its_settings() {
    let env = Env::from_iter([("DB_CONNECTION", "primary"), ("DATABASE_URL", "sqlite::memory:")]);
    let mut database = Database::from_env(&env);
    let mut primary = ConnectionConfig::new("postgres://primary/app");
    primary.max_connections = 20;
    database
        .add_connection("primary", primary)
        .add_connection("reporting", ConnectionConfig::new("postgres://reporting/app"))
        .apply_env(&env);

    let url = |name: &str| match &database.connections[name].source {
        Source::Url(url) => url.clone(),
        _ => unreachable!("connections here are URLs"),
    };
    assert_eq!(url("primary"), "sqlite::memory:");
    assert_eq!(database.connections["primary"].max_connections, 20);
    assert_eq!(url("reporting"), "postgres://reporting/app");
}

#[test]
fn db_max_connections_sizes_only_the_default_connection_s_pool() {
    let env = Env::from_iter([("DB_CONNECTION", "primary"), ("DB_MAX_CONNECTIONS", "25")]);
    let mut database = Database::from_env(&env);
    database
        .add_connection("primary", ConnectionConfig::new("postgres://primary/app"))
        .add_connection("reporting", ConnectionConfig::new("postgres://reporting/app"))
        .apply_env(&env);

    assert_eq!(database.connections["primary"].max_connections, 25);
    assert_eq!(database.connections["reporting"].max_connections, 10);

    let env = Env::from_iter([("DATABASE_URL", "sqlite::memory:"), ("DB_MAX_CONNECTIONS", "3")]);
    assert_eq!(Database::from_env(&env).connections["postgres"].max_connections, 3);
}

#[test]
fn replica_variables_replace_only_the_default_connection_s_settings_they_name() {
    let env = Env::from_iter([
        ("DB_CONNECTION", "primary"),
        (
            "DB_READ_HOSTS",
            " replica-1:5432, ,postgres://reader:reader-secret@replica-2/app",
        ),
        ("DB_WRITE_URL", "postgres://writer:writer-secret@writer/app"),
        ("DB_STICKY", "yes"),
    ]);
    let code = ConnectionConfig::new("postgres://app@primary/app").read(Endpoint::hosts(["code-replica"]));
    let mut database = Database::from_env(&env);
    database
        .add_connection("primary", code.clone())
        .add_connection("reporting", code.clone())
        .apply_env(&env);
    assert!(env.validate().is_ok());

    let primary = &database.connections["primary"];
    assert!(matches!(
        primary.read.as_ref().unwrap().hosts.as_slice(),
        [Host::Address(address), Host::Url(url)]
            if address == "replica-1:5432" && url == "postgres://reader:reader-secret@replica-2/app"
    ));
    assert!(matches!(
        primary.write.as_ref().unwrap().hosts.as_slice(),
        [Host::Url(url)] if url == "postgres://writer:writer-secret@writer/app"
    ));
    assert!(primary.sticky);
    let reporting = &database.connections["reporting"];
    assert!(matches!(
        reporting.read.as_ref().unwrap().hosts.as_slice(),
        [Host::Address(address)] if address == "code-replica"
    ));
    assert!(reporting.write.is_none() && reporting.sticky);
    let debug = format!("{database:?}");
    assert!(debug.contains("replica-1:5432"));
    assert!(!debug.contains("reader-secret") && !debug.contains("writer-secret"));

    let env = Env::from_iter([("DB_CONNECTION", "primary")]);
    let mut database = Database::from_env(&env);
    database.add_connection("primary", code.sticky(true)).apply_env(&env);
    let primary = &database.connections["primary"];
    assert!(matches!(
        primary.read.as_ref().unwrap().hosts.as_slice(),
        [Host::Address(address)] if address == "code-replica"
    ));
    assert!(primary.write.is_none() && primary.sticky);
}

#[cfg(feature = "database-postgres")]
#[tokio::test]
async fn endpoints_of_another_driver_or_with_invalid_urls_fail_without_showing_passwords() -> laravel::Result<()> {
    for (key, value) in [
        ("DB_WRITE_URL", "mysql://app:hunter2@primary/app"),
        ("DB_WRITE_URL", "postgres://app:hunter2@primary:port/app"),
        ("DB_READ_HOSTS", "mysql://app:hunter2@replica/app"),
        ("DB_READ_HOSTS", "replica:port"),
    ] {
        let env = Env::from_iter([("DATABASE_URL", "postgres://app:hunter2@primary/app"), (key, value)]);
        let config = Database::from_env(&env).connections.remove("postgres").unwrap();
        let connection = manager().connect(config)?;
        let error = connection.query("SELECT 1").select().await.unwrap_err();
        let shown = format!("{error} {error:?}");
        assert!(!shown.contains("hunter2"), "{key}={value}: {shown}");
    }
    Ok(())
}

/// Connects through `DB_READ_HOSTS` and `DB_WRITE_URL` to the server at `server_url`, and checks
/// which database each query reads with `current`. `other` is another database on that server.
#[cfg(any(feature = "database-postgres", feature = "database-mysql"))]
async fn replicas_and_writer_follow_the_environment(
    server_url: &str,
    other: &str,
    current: &'static str,
) -> laravel::Result<()> {
    use laravel::Application;
    use laravel::db;

    let server = reqwest::Url::parse(server_url)?;
    let writer_database = server.path().trim_start_matches('/').to_owned();
    let address = format!("{}:{}", server.host_str().unwrap(), server.port().unwrap());
    let mut unreachable = server.clone();
    unreachable.set_port(Some(1)).unwrap();
    unreachable.set_path(other);
    let mut replica = server.clone();
    replica.set_path(other);

    let application = |vars: Vec<(&str, String)>| {
        let env = Env::from_iter(std::iter::once(("DB_CONNECTION", "primary".to_owned())).chain(vars));
        Application::configure().replace_env(env).create()
    };
    let read = async || db::default_connection()?.query(current).scalar::<String>().await;
    let written = async || {
        db::default_connection()?
            .query(current)
            .use_write_connection()
            .scalar::<String>()
            .await
    };

    // A host-only replica takes the rest of `DATABASE_URL`, which nothing else connects to, and...
    // `DB_WRITE_URL` takes writes, transactions, and sticky reads...
    let app = application(vec![
        ("DATABASE_URL", unreachable.to_string()),
        ("DB_READ_HOSTS", address),
        ("DB_WRITE_URL", server.to_string()),
        ("DB_STICKY", "true".into()),
    ]);
    app.scope(async || {
        assert_eq!(read().await?.as_deref(), Some(other));
        assert_eq!(written().await?.as_deref(), Some(writer_database.as_str()));
        let in_transaction = db::default_connection()?
            .transaction(async |tx| tx.query(current).scalar::<String>().await)
            .await?;
        assert_eq!(in_transaction.as_deref(), Some(writer_database.as_str()));
        assert_eq!(
            read().await?.as_deref(),
            Some(other),
            "a transaction alone isn't a write"
        );
        db::default_connection()?
            .query("CREATE TEMPORARY TABLE laravel_sticky_probe (id INT)")
            .statement()
            .await?;
        assert_eq!(read().await?.as_deref(), Some(writer_database.as_str()));
        Ok::<_, laravel::Error>(())
    })
    .await?;

    // A full URL is used as written, and without `DB_WRITE_URL`, `DATABASE_URL` is the writer...
    let app = application(vec![
        ("DATABASE_URL", server.to_string()),
        ("DB_READ_HOSTS", replica.to_string()),
    ]);
    app.scope(async || {
        assert_eq!(read().await?.as_deref(), Some(other));
        assert_eq!(written().await?.as_deref(), Some(writer_database.as_str()));
        Ok::<_, laravel::Error>(())
    })
    .await
}

#[cfg(feature = "database-postgres")]
#[tokio::test]
#[ignore = "requires LARAVEL_TEST_POSTGRES_URL pointing to a disposable database"]
async fn postgres_replicas_and_writer_follow_the_environment() -> laravel::Result<()> {
    let url = std::env::var("LARAVEL_TEST_POSTGRES_URL")?;
    replicas_and_writer_follow_the_environment(&url, "postgres", "SELECT current_database()::text").await
}

#[cfg(feature = "database-mysql")]
#[tokio::test]
#[ignore = "requires LARAVEL_TEST_MYSQL_URL pointing to a disposable database"]
async fn mysql_replicas_and_writer_follow_the_environment() -> laravel::Result<()> {
    let url = std::env::var("LARAVEL_TEST_MYSQL_URL")?;
    replicas_and_writer_follow_the_environment(&url, "information_schema", "SELECT DATABASE()").await
}

#[tokio::test]
async fn sqlite_connections_refuse_a_password_provider() -> laravel::Result<()> {
    let config = ConnectionConfig::new("sqlite::memory:").password_provider(|_| async { Ok("secret".to_owned()) });
    let error = manager().connect(config)?.query("SELECT 1").select().await.unwrap_err();
    assert!(error.to_string().contains("SQLite"), "{error}");
    Ok(())
}

#[cfg(any(feature = "database-postgres", feature = "database-mysql"))]
const ROTATING_USER: &str = "laravel_rotating_password";

/// Logs in to the server at `server_url` as a user whose password the test rotates between new
/// physical connections, as an RDS IAM token or a rotated secret changes, and checks each new
/// connection asks the provider for the current one.
#[cfg(any(feature = "database-postgres", feature = "database-mysql"))]
async fn new_connections_log_in_with_the_provided_password(
    server_url: &str,
    database: &str,
    create_user: &str,
    set_password: fn(&str) -> String,
) -> laravel::Result<()> {
    use std::sync::{Arc, Mutex};

    use laravel::config::database::PasswordRequest;
    use laravel::db::AssertSqlSafe;

    let admin = manager().connect(ConnectionConfig::new(server_url))?;
    admin.query(AssertSqlSafe(create_user.to_owned())).unprepared().await?;

    let server = reqwest::Url::parse(server_url)?;
    let mut url = server.clone();
    url.set_username(ROTATING_USER).unwrap();
    url.set_password(None).unwrap();
    url.set_path(database);

    let current = Arc::new(Mutex::new(String::new()));
    let requests = Arc::new(Mutex::new(Vec::new()));
    let rotate = async |password: &str| {
        admin.query(AssertSqlSafe(set_password(password))).unprepared().await?;
        *current.lock().unwrap() = password.to_owned();
        Ok::<_, laravel::Error>(())
    };
    let config = ConnectionConfig::new(url.to_string()).password_provider({
        let current = Arc::clone(&current);
        let requests = Arc::clone(&requests);
        move |request| {
            requests.lock().unwrap().push(request);
            let password = current.lock().unwrap().clone();
            async move { Ok(password) }
        }
    });
    let connection = manager().connect(config)?;

    rotate("first-token").await?;
    let first = connection.begin().await?;
    // The first password no longer logs in, so the second physical connection needs the new one.
    rotate("second-token").await?;
    let mut second = connection.begin().await?;
    assert_eq!(second.query("SELECT 1").scalar::<i64>().await?, Some(1));
    second.commit().await?;
    first.commit().await?;

    // An open connection is reused without asking again.
    assert_eq!(connection.query("SELECT 1").scalar::<i64>().await?, Some(1));
    let requests = requests.lock().unwrap().clone();
    let expected = PasswordRequest::new(server.host_str().unwrap(), server.port().unwrap(), ROTATING_USER);
    assert_eq!(requests, [expected.clone(), expected]);
    Ok(())
}

#[cfg(feature = "database-postgres")]
#[tokio::test]
#[ignore = "requires LARAVEL_TEST_POSTGRES_URL pointing to a disposable database"]
async fn postgres_new_connections_log_in_with_the_provided_password() -> laravel::Result<()> {
    let url = std::env::var("LARAVEL_TEST_POSTGRES_URL")?;
    let database = reqwest::Url::parse(&url)?.path().to_owned();
    let create_user =
        format!("DO $$ BEGIN CREATE ROLE {ROTATING_USER} LOGIN; EXCEPTION WHEN duplicate_object THEN NULL; END $$");
    new_connections_log_in_with_the_provided_password(&url, &database, &create_user, |password| {
        format!("ALTER ROLE {ROTATING_USER} PASSWORD '{password}'")
    })
    .await
}

#[cfg(feature = "database-mysql")]
#[tokio::test]
#[ignore = "requires LARAVEL_TEST_MYSQL_URL pointing to a disposable database"]
async fn mysql_new_connections_log_in_with_the_provided_password() -> laravel::Result<()> {
    let url = std::env::var("LARAVEL_TEST_MYSQL_URL")?;
    let create_user = format!("CREATE USER IF NOT EXISTS '{ROTATING_USER}'@'%'");
    new_connections_log_in_with_the_provided_password(&url, "information_schema", &create_user, |password| {
        format!("ALTER USER '{ROTATING_USER}'@'%' IDENTIFIED BY '{password}'")
    })
    .await
}
