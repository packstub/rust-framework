#![allow(
    dead_code,
    unused_macros,
    unused_imports,
    reason = "each test file uses what it needs"
)]

use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use laravel::Application;

#[derive(Debug)]
pub struct TempDir(PathBuf);

impl TempDir {
    pub fn new(name: &str) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);

        let path = std::env::temp_dir().join(format!(
            "laravel-{name}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("the directory should be created");

        Self(path)
    }

    pub fn with_files(name: &str, files: &[(&str, &str)]) -> Self {
        let directory = Self::new(name);
        for (path, contents) in files {
            directory.write(path, contents);
        }
        directory
    }

    pub fn write(&self, path: &str, contents: &str) {
        let path = self.0.join(path);
        std::fs::create_dir_all(path.parent().expect("a file's directory")).expect("the directory should be created");
        std::fs::write(path, contents).expect("the file should be written");
    }
}

impl Deref for TempDir {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.0
    }
}

impl AsRef<Path> for TempDir {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub struct WithDir {
    app: Application,
    _directory: TempDir,
}

impl WithDir {
    pub fn new(app: Application, directory: TempDir) -> Self {
        Self {
            app,
            _directory: directory,
        }
    }
}

impl Deref for WithDir {
    type Target = Application;

    fn deref(&self) -> &Application {
        &self.app
    }
}

pub trait Invalid {
    fn invalid(&self) -> &laravel::validation::InvalidInput;
}

impl Invalid for laravel::validation::ValidationError {
    fn invalid(&self) -> &laravel::validation::InvalidInput {
        match self {
            Self::Invalid(errors) => errors,
            Self::Failed(error) => panic!("validation failed operationally: {error}"),
        }
    }
}

pub fn received_cookie(response: &laravel::testing::TestResponse, name: &str) -> Option<String> {
    response
        .headers()
        .get_all(laravel::http::header::SET_COOKIE)
        .iter()
        .filter_map(|value| cookie::Cookie::parse_encoded(value.to_str().ok()?).ok())
        .find(|cookie| cookie.name() == name)
        .map(|cookie| cookie.value().to_owned())
}

/// The outcome of each `queue:work` line in a command's stderr: `done`, or the word after the
/// job's name, such as `failed`.
pub fn outcomes(stderr: &str) -> Vec<&str> {
    stderr
        .lines()
        .filter_map(|line| {
            let (job, duration) = line.rsplit_once("  ")?;
            duration.starts_with(|c: char| c.is_ascii_digit()).then_some(())?;
            Some(job.split_once(' ').map_or("done", |(_, outcome)| outcome))
        })
        .collect()
}

/// `LARAVEL_TEST_MYSQL_URL` with the scheme of the server it points at. The variable may name a MySQL
/// or a MariaDB server, and the scheme tells the query and schema builders which one they write for.
#[cfg(feature = "database-mysql")]
pub async fn mysql_or_mariadb_url() -> laravel::Result<String> {
    use laravel::config::database::{ConnectionConfig, Database};

    let url = std::env::var("LARAVEL_TEST_MYSQL_URL")?;
    let connection =
        laravel::db::DatabaseManager::new(&Database::default(), "/tmp").connect(ConnectionConfig::new(url.clone()))?;
    let version = connection.server_version().await?;
    connection.close().await;

    Ok(match url.split_once("://") {
        Some((_, rest)) if version.contains("MariaDB") => format!("mariadb://{rest}"),
        _ => url,
    })
}

/// A connection to a new, empty database named `name` on the server that `url` points at.
#[cfg(any(feature = "database-postgres", feature = "database-mysql"))]
pub async fn fresh_database(url: &str, name: &str) -> laravel::Result<laravel::config::database::ConnectionConfig> {
    use laravel::config::database::{ConnectionConfig, Database};
    use laravel::db::AssertSqlSafe;
    use laravel::db::DatabaseManager;

    let (server, _) = url.rsplit_once('/').expect("the URL names a database");
    let force = if url.starts_with("postgres") {
        " WITH (FORCE)"
    } else {
        ""
    };
    let connection = DatabaseManager::new(&Database::default(), "/tmp").connect(ConnectionConfig::new(url))?;
    for sql in [
        format!("DROP DATABASE IF EXISTS {name}{force}"),
        format!("CREATE DATABASE {name}"),
    ] {
        connection.query(AssertSqlSafe(sql)).statement().await?;
    }
    connection.close().await;

    Ok(ConnectionConfig::new(format!("{server}/{name}")))
}

/// Runs `run` and returns its result alongside the SQL statements executed during it.
#[cfg(feature = "database")]
pub async fn statements<T>(run: impl AsyncFnOnce() -> laravel::Result<T>) -> laravel::Result<(T, Vec<String>)> {
    let statements = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let listening = std::sync::Arc::new(std::sync::Mutex::new(true));
    laravel::db::listen({
        let statements = std::sync::Arc::clone(&statements);
        let listening = std::sync::Arc::clone(&listening);
        move |query| {
            if *listening.lock().unwrap() {
                statements.lock().unwrap().push(query.sql.clone());
            }
        }
    });
    let result = run().await?;
    *listening.lock().unwrap() = false;
    let statements = std::mem::take(&mut *statements.lock().unwrap());

    Ok((result, statements))
}

/// The message of the panic that `assertion` fails with.
#[track_caller]
pub fn failure(assertion: impl FnOnce()) -> String {
    let panic =
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(assertion)).expect_err("the assertion should fail");

    panic_message(&*panic)
}

/// The message of the panic that awaiting `future`, or dropping its output, fails with.
pub async fn awaited_failure(future: impl std::future::IntoFuture) -> String {
    use futures_util::FutureExt;

    let panic = std::panic::AssertUnwindSafe(async { drop(future.await) })
        .catch_unwind()
        .await
        .expect_err("awaiting should fail");

    panic_message(&*panic)
}

fn panic_message(panic: &(dyn std::any::Any + Send)) -> String {
    panic
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| panic.downcast_ref::<&str>().map(ToString::to_string))
        .unwrap_or_default()
}

/// One test per scenario and database: SQLite in memory, and a fresh database named `$database`
/// on the PostgreSQL and MySQL servers the environment names. Each scenario is a function in the
/// calling module that takes the `Application` its `app(connection)` function builds.
#[cfg(feature = "database-sqlite")]
macro_rules! on_each_database {
    ($($scenario:ident => $database:literal,)*) => {
        mod sqlite {
            $(
                #[tokio::test]
                async fn $scenario() -> laravel::Result<()> {
                    let mut connection = laravel::config::database::ConnectionConfig::new("sqlite::memory:");
                    connection.max_connections = 1;
                    super::$scenario(super::app(connection)).await
                }
            )*
        }

        #[cfg(feature = "database-postgres")]
        mod postgres {
            $(
                #[tokio::test]
                #[ignore = "requires LARAVEL_TEST_POSTGRES_URL pointing to a disposable database"]
                async fn $scenario() -> laravel::Result<()> {
                    let url = std::env::var("LARAVEL_TEST_POSTGRES_URL")?;
                    let connection = crate::support::fresh_database(&url, $database).await?;
                    super::$scenario(super::app(connection)).await
                }
            )*
        }

        #[cfg(feature = "database-mysql")]
        mod mysql {
            $(
                #[tokio::test]
                #[ignore = "requires LARAVEL_TEST_MYSQL_URL pointing to a disposable MySQL or MariaDB database"]
                async fn $scenario() -> laravel::Result<()> {
                    let url = crate::support::mysql_or_mariadb_url().await?;
                    let connection = crate::support::fresh_database(&url, $database).await?;
                    super::$scenario(super::app(connection)).await
                }
            )*
        }
    };
}
#[cfg(feature = "database-sqlite")]
pub(crate) use on_each_database;

#[derive(Clone, Default)]
pub struct Lines(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl Lines {
    pub fn capture() -> (Self, tracing::subscriber::DefaultGuard) {
        // With one live thread-local subscriber, tracing decides whether a log line is enabled on whichever thread...
        // reaches it first, so a test thread without one caches the kernel's request line as disabled...
        // A second subscriber, registered for the whole run, prevents that caching...
        static REGISTERED: std::sync::LazyLock<tracing::Dispatch> = std::sync::LazyLock::new(|| {
            let dispatch = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
            drop(tracing::dispatcher::set_default(&dispatch));
            dispatch
        });
        std::sync::LazyLock::force(&REGISTERED);

        let lines = Self::default();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .json()
            .with_current_span(true)
            .with_writer(lines.clone())
            .finish();

        (lines, tracing::subscriber::set_default(subscriber))
    }

    pub fn json(&self) -> Vec<serde_json::Value> {
        let bytes = self.0.lock().unwrap();
        String::from_utf8_lossy(&bytes)
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    pub fn find(&self, message: &str) -> serde_json::Value {
        self.json()
            .into_iter()
            .find(|line| {
                line["fields"]["message"]
                    .as_str()
                    .is_some_and(|line| line.starts_with(message))
            })
            .unwrap_or_else(|| panic!("no line says `{message}`: {:#?}", self.json()))
    }

    /// The line of the first reported error.
    pub fn report(&self) -> serde_json::Value {
        self.json()
            .into_iter()
            .find(|line| line["target"] == "laravel::errors")
            .unwrap_or_else(|| panic!("no error was reported: {:#?}", self.json()))
    }
}

impl std::io::Write for Lines {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Lines {
    type Writer = Self;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

#[cfg(feature = "redis")]
pub mod redis {
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// The server for tests marked `#[ignore]`, such as `redis://127.0.0.1:6379`. They use databases 13 to 15.
    pub fn server() -> String {
        std::env::var("LARAVEL_TEST_REDIS_URL").expect("LARAVEL_TEST_REDIS_URL points to a disposable Redis server")
    }

    pub fn key(name: &str) -> String {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let nanos = std::time::SystemTime::UNIX_EPOCH.elapsed().unwrap().as_nanos();

        format!("laravel-test:{name}:{nanos}:{}", NEXT.fetch_add(1, Ordering::Relaxed))
    }
}

#[cfg(feature = "database")]
pub mod queue {
    use laravel::db::Driver;

    pub fn create_table(driver: Driver) -> &'static str {
        match driver {
            Driver::Postgres => {
                "CREATE TABLE jobs (
                    id BIGSERIAL PRIMARY KEY,
                    queue VARCHAR(255) NOT NULL,
                    payload TEXT NOT NULL,
                    attempts INTEGER NOT NULL DEFAULT 0,
                    reserved_at TIMESTAMP(6),
                    available_at TIMESTAMP(6) NOT NULL,
                    created_at TIMESTAMP(6) NOT NULL
                )"
            }
            Driver::MySql | Driver::MariaDb => {
                "CREATE TABLE jobs (
                    id BIGINT AUTO_INCREMENT PRIMARY KEY,
                    queue VARCHAR(255) NOT NULL,
                    payload LONGTEXT NOT NULL,
                    attempts INT NOT NULL DEFAULT 0,
                    reserved_at DATETIME(6) NULL,
                    available_at DATETIME(6) NOT NULL,
                    created_at DATETIME(6) NOT NULL,
                    INDEX jobs_queue_index (queue)
                )"
            }
            _ => {
                "CREATE TABLE jobs (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    queue VARCHAR(255) NOT NULL,
                    payload TEXT NOT NULL,
                    attempts INTEGER NOT NULL DEFAULT 0,
                    reserved_at TIMESTAMP(6),
                    available_at TIMESTAMP(6) NOT NULL,
                    created_at TIMESTAMP(6) NOT NULL
                )"
            }
        }
    }

    pub fn create_failed_table(driver: Driver) -> &'static str {
        match driver {
            Driver::Postgres => {
                "CREATE TABLE failed_jobs (
                    id BIGSERIAL PRIMARY KEY,
                    job_id VARCHAR(36) NOT NULL UNIQUE,
                    connection VARCHAR(255) NOT NULL,
                    queue VARCHAR(255) NOT NULL,
                    payload TEXT NOT NULL,
                    error TEXT NOT NULL,
                    failed_at TIMESTAMP(6) NOT NULL
                )"
            }
            Driver::MySql | Driver::MariaDb => {
                "CREATE TABLE failed_jobs (
                    id BIGINT AUTO_INCREMENT PRIMARY KEY,
                    job_id VARCHAR(36) NOT NULL UNIQUE,
                    connection VARCHAR(255) NOT NULL,
                    queue VARCHAR(255) NOT NULL,
                    payload LONGTEXT NOT NULL,
                    error LONGTEXT NOT NULL,
                    failed_at DATETIME(6) NOT NULL
                )"
            }
            _ => {
                "CREATE TABLE failed_jobs (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    job_id VARCHAR(36) NOT NULL UNIQUE,
                    connection VARCHAR(255) NOT NULL,
                    queue VARCHAR(255) NOT NULL,
                    payload TEXT NOT NULL,
                    error TEXT NOT NULL,
                    failed_at TIMESTAMP(6) NOT NULL
                )"
            }
        }
    }
}
