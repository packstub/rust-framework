//! The `server` configuration section.

use std::num::NonZeroU16;

use super::{Env, Section};
use crate::time::ExactDuration;

/// The address the server listens on, its request limits, and how it shuts down.
///
/// [`Server::from_env`] reads the section from the environment. On
/// [Laravel Cloud](https://cloud.laravel.com), whose pods are IPv6-only, the server listens on
/// `::` and on the port in Cloud's `PORT` variable, unless `SERVER_HOST` or `SERVER_PORT` is
/// set.
#[derive(Debug, Clone, PartialEq, Eq, Section)]
pub struct Server {
    /// The address to listen on, read from `SERVER_HOST`. Set it to `0.0.0.0` to listen on every
    /// interface, as a container needs. On Laravel Cloud, the default is `::`.
    #[env(with = host_from_env, default = "127.0.0.1")]
    pub host: String,
    /// The port to listen on, read from `SERVER_PORT`. On Laravel Cloud, the default is the
    /// value of `PORT`.
    #[env(with = port_from_env, default = 8000)]
    pub port: u16,
    /// How long requests in progress may take to finish after the server receives a signal to
    /// stop. Keep it under your platform's own limit, such as Kubernetes' 30-second grace period.
    #[env("SERVER_SHUTDOWN_TIMEOUT", seconds, default = 20)]
    pub shutdown_timeout: ExactDuration,
    /// How many connections the server holds open at once, or `0` for no limit. Past the limit,
    /// new connections wait to be accepted until an open one closes. A connection serves one
    /// request at a time, so the limit also caps how many requests run at once, and the memory
    /// they use.
    #[env("SERVER_MAX_CONNECTIONS", default = 8192)]
    pub max_connections: usize,
    /// How long the server waits for a request before it closes the connection, or `0` to wait
    /// forever, read from `SERVER_IDLE_TIMEOUT`. The wait starts when a connection opens and after
    /// each response, and it also limits how long a request's headers may take to arrive. Keep it
    /// above the idle timeout of the proxy in front of the server.
    #[env("SERVER_IDLE_TIMEOUT", seconds, default = 75)]
    pub idle_timeout: ExactDuration,
    /// How long the server waits, on average, for each 16 KB of a request's body before reading it
    /// fails with a `408` response, or `0` to disable, read from `SERVER_BODY_TIMEOUT`.
    #[env("SERVER_BODY_TIMEOUT", seconds, default = 60)]
    pub body_timeout: ExactDuration,
    /// How many files one request may upload. The body limit caps the total size of the files
    /// but not their number, and the server writes each upload to a temporary file. A request
    /// with more files fails with a `413` response.
    #[env("SERVER_MAX_FILE_UPLOADS", default = 20)]
    pub max_file_uploads: usize,
    /// How many fields, not counting files, one URL-encoded or multipart form may send. A request
    /// with more fields fails with a `413` response.
    #[env("SERVER_MAX_INPUT_VARS", default = 1000)]
    pub max_input_vars: usize,
}

fn host_from_env(env: &Env) -> Option<String> {
    env.get("SERVER_HOST")
        .or_else(|| is_laravel_cloud(env).then(|| "::".to_owned()))
}

fn port_from_env(env: &Env) -> Option<u16> {
    if !is_laravel_cloud(env) || env.get::<String>("SERVER_PORT").is_some() {
        return env.get("SERVER_PORT");
    }

    // An invalid `PORT` is Cloud's to set, not the application's, so it keeps the default...
    env.get::<String>("PORT")?
        .parse::<NonZeroU16>()
        .ok()
        .map(NonZeroU16::get)
}

fn is_laravel_cloud(env: &Env) -> bool {
    env.get("LARAVEL_CLOUD").unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    fn server(vars: &[(&str, &str)]) -> (Server, Env) {
        let env = Env::from_iter(vars.iter().copied());

        (Server::from_env(&env), env)
    }

    #[rstest]
    #[case::cloud_with_port(&[("LARAVEL_CLOUD", "1"), ("PORT", "8080")], "::", 8080)]
    #[case::cloud_without_port(&[("LARAVEL_CLOUD", "1")], "::", 8000)]
    #[case::cloud_with_invalid_port(&[("LARAVEL_CLOUD", "true"), ("PORT", "http")], "::", 8000)]
    #[case::cloud_with_port_zero(&[("LARAVEL_CLOUD", "1"), ("PORT", "0")], "::", 8000)]
    #[case::cloud_with_explicit_host(
        &[("LARAVEL_CLOUD", "1"), ("PORT", "8080"), ("SERVER_HOST", "0.0.0.0")],
        "0.0.0.0",
        8080
    )]
    #[case::cloud_with_explicit_port(
        &[("LARAVEL_CLOUD", "1"), ("PORT", "8080"), ("SERVER_PORT", "9000")],
        "::",
        9000
    )]
    #[case::cloud_with_both_explicit(
        &[("LARAVEL_CLOUD", "1"), ("PORT", "8080"), ("SERVER_HOST", "127.0.0.1"), ("SERVER_PORT", "9000")],
        "127.0.0.1",
        9000
    )]
    #[case::cloud_switched_off(&[("LARAVEL_CLOUD", "0"), ("PORT", "8080")], "127.0.0.1", 8000)]
    #[case::not_cloud(&[("PORT", "8080")], "127.0.0.1", 8000)]
    #[case::not_cloud_with_explicit(&[("SERVER_HOST", "0.0.0.0"), ("SERVER_PORT", "9000")], "0.0.0.0", 9000)]
    fn laravel_cloud_defaults_to_its_host_and_port(
        #[case] vars: &[(&str, &str)],
        #[case] host: &str,
        #[case] port: u16,
    ) {
        let (server, env) = server(vars);

        assert_eq!((server.host.as_str(), server.port), (host, port));
        assert!(env.validate().is_ok());
    }

    #[test]
    fn an_invalid_server_port_on_cloud_is_still_reported() {
        let (server, env) = server(&[("LARAVEL_CLOUD", "1"), ("PORT", "8080"), ("SERVER_PORT", "eighty")]);

        assert_eq!(server.port, 8000);
        assert!(env.validate().is_err());
    }
}
