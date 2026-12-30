//! The `logging` configuration section.
//!
//! # Lines
//!
//! Each line carries the span of the work that wrote it:
//!
//! - A `request` span, with the request's `id`, `method`, `path`, and `route`.
//! - A `command` span, with the command's name.
//! - A `scheduled_task` span, with the task's description.
//! - A `job` span, with the job's ID, name, connection, queue, and attempt.
//! - A `workflow` span, with the workflow's name, run ID, and active step and attempt.
//!
//! In the `json` format, each line is one JSON object:
//!
//! ```json
//! {"time":"2026-11-26T01:34:45.210307Z","level":"info","message":"order shipped","target":"app::orders",
//!  "request":{"id":"7b8b…","method":"POST","path":"/orders","route":"/orders"},
//!  "fields":{"order_id":7},"context":{"tenant":"acme"}}
//! ```
//!
//! `time` is in UTC, and `level` is `trace`, `debug`, `info`, `warning`, or `error`. Each span of the
//! work the line belongs to is an object named after the span, with the work's name as `name`, such
//! as `"job":{"name":"podcasts.process",…}`, and a request's object has its `Cloud-Request-ID`
//! header as `cloud_request_id`. Other spans are in `spans`, by name. The line's own fields are in
//! `fields`, and values added with [`context::add`](crate::context::add) are in `context`. A
//! reported error's line also has an `error` object with the error's `type`, its `location`, and
//! its `causes`, when it has any. When OpenTelemetry tracing is active, the line also includes
//! `trace_id` and `span_id`.
//!
//! The `laravel-cloud-socket` channel always writes these JSON lines, whatever its format.
//!
//! When a command fails, the `stdout` and `stderr` channels leave out the reported error, because
//! the command already displays it. Finished requests log on the `laravel::request` target at
//! `info` with `APP_ENV=local` and at `debug` otherwise, since hosting platforms keep their own
//! access logs. With `APP_ENV=local`, text lines on those channels show a finished request in a
//! short form, such as `GET /users 200 12ms`. Files, JSON lines, and added layers keep the full
//! fields.
//!
//! Queries, cache operations, Redis commands, and mail also run in their own `debug` spans for
//! tracing. The channels leave out those spans and their OpenTelemetry attributes. A layer added
//! with [`with_logging`](crate::foundation::ApplicationBuilder::with_logging) receives every
//! field. Field names are stable, but the wording of messages may change.
//!
//! # Colors
//!
//! Text lines on `stdout` and `stderr` are colored when they go to a terminal. Set
//! `FORCE_COLOR=1` to keep colors when output is piped. A nonempty `NO_COLOR` turns colors off,
//! even when `FORCE_COLOR` is set. Files and JSON lines are never colored.

use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;

use tracing_subscriber::EnvFilter;

use super::{Env, Section, UnknownValue};

/// The default log level and format, and the channels that receive each line.
///
/// | Field | Variable | Default |
/// | --- | --- | --- |
/// | `level` | `RUST_LOG`, or `LOG_LEVEL` when `RUST_LOG` isn't set | `info` |
/// | `format` | `LOG_FORMAT` | `text` |
/// | `channels` | `LOG_CHANNEL`, such as `daily,stderr` or `stderr,laravel-cloud-socket` | `stderr` |
/// | A channel's `level` | `LOG_DAILY_LEVEL`, `LOG_STDERR_LEVEL`, `LOG_STDOUT_LEVEL`, or `LOG_LARAVEL_CLOUD_SOCKET_LEVEL` | `level` |
/// | `path` | | `storage/logs` |
/// | `days` | `LOG_DAILY_DAYS` | `14` |
///
/// Every channel receives every line. A channel may set its own level and format:
///
/// ```
/// use laravel::config::logging::{LogChannel, LogFormat, Logging};
///
/// fn logging(logging: &mut Logging) {
///     logging.channels = vec![
///         LogChannel::stderr(),
///         LogChannel::daily().level("warn").format(LogFormat::Json),
///     ];
/// }
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Section)]
pub struct Logging {
    /// What's logged, unless a channel sets its own level. The value is a level such as `debug`,
    /// or a filter such as `info,my_app=debug` in [`tracing`'s syntax](tracing_subscriber::EnvFilter).
    #[env("RUST_LOG", "LOG_LEVEL")]
    pub level: LogLevel,
    /// How lines are written, unless a channel sets its own format.
    #[env("LOG_FORMAT")]
    pub format: LogFormat,
    /// Where lines are written. Every channel receives every line.
    #[env(with = channels_from_env, default = default_channels())]
    pub channels: Vec<LogChannel>,
    /// The directory where the `daily` channel writes its files. A relative path resolves
    /// against the application's [base path](super::app::App::base_path).
    #[section(default = "storage/logs")]
    pub path: PathBuf,
    /// How many days of files the `daily` channel keeps, or `0` to keep every file.
    #[env("LOG_DAILY_DAYS", default = 14)]
    pub days: usize,
}

/// Reads the channels that `LOG_CHANNEL` lists, each with the level from its own variable.
#[expect(
    clippy::unnecessary_wraps,
    reason = "`#[env(with = ..)]` takes a function that returns an `Option`"
)]
fn channels_from_env(env: &Env) -> Option<Vec<LogChannel>> {
    let channels = env
        .get::<Channels>("LOG_CHANNEL")
        .map_or_else(default_channels, |channels| channels.0);

    Some(
        channels
            .into_iter()
            .map(|channel| channel.with_env_level(env))
            .collect(),
    )
}

fn default_channels() -> Vec<LogChannel> {
    vec![LogChannel::stderr()]
}

/// What's logged, as a level or as a filter of levels per module.
///
/// Parsing checks the value, so a typo stops the application instead of silencing the logs.
/// Besides `tracing`'s levels, `LogLevel` accepts syslog names: `notice` means `info`, `warning`
/// means `warn`, and `critical`, `alert`, and `emergency` mean `error`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogLevel(String);

impl LogLevel {
    /// Returns the level or filter, as written.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Default for LogLevel {
    fn default() -> Self {
        Self("info".to_owned())
    }
}

/// Parses a level or filter. Each directive without a `=` must be a level, because `tracing`
/// would read a typo such as `verbose` as the name of a module, and log nothing else.
impl FromStr for LogLevel {
    type Err = InvalidLogLevel;

    fn from_str(filter: &str) -> Result<Self, Self::Err> {
        const LEVELS: [&str; 6] = ["trace", "debug", "info", "warn", "error", "off"];

        // `tracing` reads spaces around a comma as part of a module's name, which matches nothing...
        let directives = filter
            .split(',')
            .map(str::trim)
            .filter(|directive| !directive.is_empty())
            .map(|directive| match directive.rsplit_once('=') {
                Some((target, level)) => Ok(format!("{target}={}", level_name(level))),
                None => {
                    let level = level_name(directive);
                    if LEVELS.iter().any(|known| known.eq_ignore_ascii_case(level)) {
                        Ok(level.to_owned())
                    } else {
                        Err(InvalidLogLevel(format!(
                            "`{directive}` isn't one of: {}, or a filter such as `info,my_app=debug`",
                            LEVELS.join(", ")
                        )))
                    }
                }
            });
        let filter = directives.collect::<Result<Vec<_>, _>>()?.join(",");

        EnvFilter::try_new(&filter).map_err(|error| InvalidLogLevel(error.to_string()))?;

        Ok(Self(filter))
    }
}

/// Maps syslog level names, such as `notice` and `critical`, to their closest `tracing` level.
fn level_name(level: &str) -> &str {
    match level.to_ascii_lowercase().as_str() {
        "notice" => "info",
        "warning" => "warn",
        "critical" | "alert" | "emergency" => "error",
        _ => level,
    }
}

/// The error for a log level that isn't a level, or a filter that doesn't parse.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct InvalidLogLevel(String);

impl fmt::Display for LogLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// How each log line is written.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum LogFormat {
    /// Writes one readable line per event, for people.
    #[default]
    Text,
    /// Writes one JSON object per line, for log aggregators.
    Json,
}

impl FromStr for LogFormat {
    type Err = UnknownValue;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.to_ascii_lowercase().as_str() {
            "text" => Ok(Self::Text),
            "json" => Ok(Self::Json),
            _ => Err(UnknownValue::new(value, "text, json")),
        }
    }
}

/// A destination for log lines, with its own level and format when they differ from the
/// defaults.
#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use]
pub struct LogChannel {
    /// Where the channel writes.
    pub destination: Destination,
    /// The channel's level, or `None` to use [`Logging::level`].
    pub level: Option<LogLevel>,
    /// The channel's format, or `None` to use [`Logging::format`].
    pub format: Option<LogFormat>,
}

/// Where a channel writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Destination {
    /// Writes to standard error, where process managers and containers collect logs.
    Stderr,
    /// Writes to standard output.
    Stdout,
    /// Writes one file per day in [`Logging::path`], and keeps [`Logging::days`] of them.
    Daily,
    /// Writes to [Laravel Cloud](https://cloud.laravel.com)'s socket, which the
    /// [`cloud`](super::cloud::Cloud) section names, for Laravel Cloud's Logs page.
    LaravelCloudSocket,
}

impl Destination {
    /// Returns the destination's name, as `LOG_CHANNEL` lists it.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Stderr => "stderr",
            Self::Stdout => "stdout",
            Self::Daily => "daily",
            Self::LaravelCloudSocket => "laravel-cloud-socket",
        }
    }
}

impl LogChannel {
    /// Returns a channel that writes to standard error, where process managers and containers
    /// collect logs.
    pub const fn stderr() -> Self {
        Self::to(Destination::Stderr)
    }

    /// Returns a channel that writes to standard output.
    pub const fn stdout() -> Self {
        Self::to(Destination::Stdout)
    }

    /// Returns a channel that writes one file per day in [`Logging::path`], and keeps
    /// [`Logging::days`] of them.
    pub const fn daily() -> Self {
        Self::to(Destination::Daily)
    }

    /// Returns a channel that writes to [Laravel Cloud](https://cloud.laravel.com)'s socket, for
    /// Laravel Cloud's Logs page. Its lines are always the `json` format's, whatever the channel's
    /// format.
    pub const fn laravel_cloud_socket() -> Self {
        Self::to(Destination::LaravelCloudSocket)
    }

    fn with_env_level(mut self, env: &Env) -> Self {
        let key = format!(
            "LOG_{}_LEVEL",
            self.destination.name().replace('-', "_").to_ascii_uppercase()
        );
        self.level = env.get(&key).or(self.level);

        self
    }

    const fn to(destination: Destination) -> Self {
        Self {
            destination,
            level: None,
            format: None,
        }
    }

    /// Sets the channel's level or filter, such as `warn`, instead of the default level. The
    /// channel then writes only lines at that level and above, or lines that match the filter.
    ///
    /// # Panics
    ///
    /// Panics when `level` isn't a level or filter. Config files run when the application starts,
    /// so this panic happens at startup, not while the application serves requests.
    #[track_caller]
    pub fn level(mut self, level: &str) -> Self {
        match level.parse() {
            Ok(level) => self.level = Some(level),
            Err(error) => panic!("{error}"),
        }

        self
    }

    /// Sets the channel's format, instead of the default format.
    pub const fn format(mut self, format: LogFormat) -> Self {
        self.format = Some(format);

        self
    }
}

impl FromStr for LogChannel {
    type Err = UnknownValue;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let value = value.trim();

        match value.to_ascii_lowercase().as_str() {
            "stderr" => Ok(Self::stderr()),
            "stdout" => Ok(Self::stdout()),
            "daily" => Ok(Self::daily()),
            "laravel-cloud-socket" => Ok(Self::laravel_cloud_socket()),
            _ => Err(UnknownValue::new(value, "stderr, stdout, daily, laravel-cloud-socket")),
        }
    }
}

struct Channels(Vec<LogChannel>);

impl FromStr for Channels {
    type Err = UnknownValue;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        value
            .split(',')
            .filter(|channel| !channel.trim().is_empty())
            .map(str::parse)
            .collect::<Result<_, _>>()
            .map(Self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rust_log_wins_over_log_level() {
        let env = Env::from_iter([("RUST_LOG", "debug"), ("LOG_LEVEL", "warn")]);

        assert_eq!(Logging::from_env(&env).level.as_str(), "debug");
    }

    #[test]
    fn syslog_levels_map_to_their_closest_tracing_level() {
        for (level, closest) in [
            ("notice", "info"),
            ("WARNING", "warn"),
            ("critical", "error"),
            ("emergency", "error"),
        ] {
            assert_eq!(level.parse::<LogLevel>().unwrap().as_str(), closest);
        }
    }

    #[test]
    fn filters_may_have_spaces_around_their_commas() {
        for filter in ["info ,my_app=debug", "info, my_app=debug", " info , my_app=debug "] {
            assert_eq!(
                filter.parse::<LogLevel>().unwrap().as_str(),
                "info,my_app=debug",
                "{filter:?}"
            );
        }
    }

    #[test]
    fn levels_in_filters_are_levels_too() {
        assert_eq!(
            "warning,my_app=notice".parse::<LogLevel>().unwrap().as_str(),
            "warn,my_app=info"
        );
    }

    #[test]
    fn words_and_filters_that_arent_levels_are_invalid() {
        for level in ["verbose", "info,verbose", "info,my_app=loud"] {
            assert!(level.parse::<LogLevel>().is_err(), "{level}");
        }
    }

    #[test]
    fn channels_are_listed() {
        let env = Env::from_iter([("LOG_CHANNEL", "daily, stderr,")]);

        assert_eq!(
            Logging::from_env(&env).channels,
            [LogChannel::daily(), LogChannel::stderr()]
        );
    }

    #[test]
    fn unknown_channels_are_invalid() {
        let env = Env::from_iter([("LOG_CHANNEL", "daily, slack")]);
        Logging::from_env(&env);

        assert!(
            env.validate()
                .unwrap_err()
                .to_string()
                .ends_with("which is invalid: `slack` isn't one of: stderr, stdout, daily, laravel-cloud-socket")
        );
    }

    #[test]
    fn channels_read_levels_of_their_own() {
        let env = Env::from_iter([
            ("LOG_CHANNEL", "stderr,daily"),
            ("LOG_LEVEL", "debug"),
            ("LOG_DAILY_LEVEL", "warn"),
        ]);

        assert_eq!(
            Logging::from_env(&env).channels,
            [LogChannel::stderr(), LogChannel::daily().level("warn")]
        );
    }

    #[test]
    fn laravel_clouds_channel_reads_a_level_of_its_own() {
        let env = Env::from_iter([
            ("LOG_CHANNEL", "stderr,laravel-cloud-socket"),
            ("LOG_LARAVEL_CLOUD_SOCKET_LEVEL", "debug"),
        ]);

        assert_eq!(
            Logging::from_env(&env).channels,
            [LogChannel::stderr(), LogChannel::laravel_cloud_socket().level("debug")]
        );
    }

    #[test]
    fn invalid_channel_levels_are_invalid() {
        let env = Env::from_iter([("LOG_STDERR_LEVEL", "loud")]);
        Logging::from_env(&env);

        assert!(env.validate().is_err());
    }
}
