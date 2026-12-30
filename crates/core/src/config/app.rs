//! The `app` configuration section.

use std::convert::Infallible;
use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use super::{Env, Section};
use crate::crypt::Cipher;
use crate::str::Str;

/// The application's name, environment, URL, and encryption key.
///
/// [`App::from_env`] reads the section from the environment. Read it as
/// `laravel::config().app`.
#[derive(Clone, PartialEq, Eq, Section)]
pub struct App {
    /// The application's name, such as `Laravel`.
    #[env("APP_NAME", default = "Laravel")]
    pub name: String,
    /// The environment the application runs in, such as local or production.
    #[env("APP_ENV", default = Environment::Production)]
    pub env: Environment,
    /// Whether server errors render a detailed page with the error, its causes, and the request.
    /// Never enable this in production.
    #[env("APP_DEBUG", default = false)]
    pub debug: bool,
    /// The URL the application is served at, read from `APP_URL` without its trailing slash. URLs
    /// built outside a request, such as in a queued job, start with this URL.
    #[env(with = url_from_env, default = "http://localhost")]
    pub url: String,
    /// The base URL for built Vite assets, read from `ASSET_URL`.
    #[env("ASSET_URL")]
    pub asset_url: Option<String>,
    /// The encryption key, such as `base64:...`. Run `cargo run -- key:generate` to set it.
    #[env("APP_KEY")]
    pub key: Option<String>,
    /// Earlier encryption keys, separated by commas. After you rotate `key`, the application can
    /// still decrypt values that one of these keys encrypted.
    #[env("APP_PREVIOUS_KEYS", separator = ",")]
    pub previous_keys: Vec<String>,
    /// The encryption cipher.
    #[env("APP_CIPHER", default = Cipher::Aes256Cbc)]
    pub cipher: Cipher,
    /// The language the application speaks, such as `en` or `pt_BR`, unless
    /// [`lang::set_locale`](crate::lang::set_locale) chooses another for a request.
    #[env("APP_LOCALE", default = "en")]
    pub locale: String,
    /// The language whose translation is used when the current language has none for a text.
    #[env("APP_FALLBACK_LOCALE", default = "en")]
    pub fallback_locale: String,
    /// Query parameters, separated by commas, that may be added to or changed on any
    /// [signed URL](crate::url::signed_route) without invalidating it. For example, an email
    /// service might add `utm_source` to every link.
    #[env("APP_SIGNED_URL_IGNORE", separator = ",")]
    pub signed_url_ignore: Vec<String>,
    /// The application's root directory, which holds the `public`, `storage`, and `resources`
    /// directories. Relative paths given to [`File`](crate::http::File) resolve against it too.
    /// Set it when the application doesn't start from its root directory, such as under a
    /// process manager.
    #[env("APP_BASE_PATH", default = ".")]
    pub base_path: PathBuf,
    /// Whether the application runs on [Laravel Cloud](https://cloud.laravel.com), which sets
    /// `LARAVEL_CLOUD=1`. When it does, the application trusts Laravel Cloud's load balancers as
    /// proxies, unless the application configures its own trusted proxies. It also trusts every
    /// host that Laravel Cloud routes to it, unless the application configures its own trusted
    /// hosts.
    #[env("LARAVEL_CLOUD", default = false)]
    pub laravel_cloud: bool,
}

impl App {
    /// Returns a path in the `storage` directory of the [base path](App::base_path), such as
    /// `storage_path("app/invoices")`.
    pub fn storage_path(&self, path: impl AsRef<Path>) -> PathBuf {
        self.base_path.join("storage").join(path)
    }

    /// Returns a path in the `public` directory of the [base path](App::base_path), such as
    /// `public_path("build")`. The server serves the files in `public` without changing them.
    pub fn public_path(&self, path: impl AsRef<Path>) -> PathBuf {
        self.base_path.join("public").join(path)
    }

    /// Returns a path in the `resources` directory of the [base path](App::base_path), such as
    /// `resource_path("views")`.
    pub fn resource_path(&self, path: impl AsRef<Path>) -> PathBuf {
        self.base_path.join("resources").join(path)
    }
}

/// The environment the application runs in, from `APP_ENV`.
///
/// ```
/// # use laravel::config::Config;
/// use laravel::config::app::Environment;
///
/// # fn check(config: &Config) {
/// if config.app.env.is_local() {
///     // ...
/// }
///
/// if matches!(config.app.env, Environment::Local | Environment::Staging) {
///     // ...
/// }
/// # }
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub enum Environment {
    /// `local`, for a developer's machine.
    Local,
    /// `testing`, for the test suite.
    Testing,
    /// `staging`, for a copy of production used to check a release before it ships.
    Staging,
    /// `production`, the default.
    #[default]
    Production,
    /// Any other name, such as `preview`.
    Other(String),
}

impl Environment {
    /// Returns the environment's name, as `APP_ENV` spells it.
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Local => "local",
            Self::Testing => "testing",
            Self::Staging => "staging",
            Self::Production => "production",
            Self::Other(name) => name,
        }
    }

    /// Returns whether this is [`Environment::Local`].
    #[must_use]
    pub fn is_local(&self) -> bool {
        *self == Self::Local
    }

    /// Returns whether this is [`Environment::Production`].
    #[must_use]
    pub fn is_production(&self) -> bool {
        *self == Self::Production
    }
}

/// Parses the known environment names, and keeps any other name as [`Environment::Other`].
/// Parsing never fails. Names are case-sensitive, so `Production` parses as
/// `Environment::Other("Production")`.
impl FromStr for Environment {
    type Err = Infallible;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        Ok(match name {
            "local" => Self::Local,
            "testing" => Self::Testing,
            "staging" => Self::Staging,
            "production" => Self::Production,
            other => Self::Other(other.to_owned()),
        })
    }
}

impl fmt::Display for Environment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

pub(super) fn slug(name: &str) -> String {
    let ascii: String = name.chars().filter(char::is_ascii).collect();

    ascii.slug_with("_")
}

fn url_from_env(env: &Env) -> Option<String> {
    env.get::<String>("APP_URL")
        .map(|url| url.trim_end_matches('/').to_owned())
}

impl fmt::Debug for App {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("App")
            .field("name", &self.name)
            .field("env", &self.env)
            .field("debug", &self.debug)
            .field("url", &self.url)
            .field("asset_url", &self.asset_url)
            .field("key", &self.key.as_ref().map(|_| "[redacted]"))
            .field("previous_keys", &format!("[{} redacted]", self.previous_keys.len()))
            .field("cipher", &self.cipher)
            .field("locale", &self.locale)
            .field("fallback_locale", &self.fallback_locale)
            .field("signed_url_ignore", &self.signed_url_ignore)
            .field("base_path", &self.base_path)
            .field("laravel_cloud", &self.laravel_cloud)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn other_names_are_environments_too() {
        let env: Environment = "preview".parse().unwrap();

        assert_eq!(env, Environment::Other("preview".to_owned()));
        assert_eq!(env.as_str(), "preview");
    }

    #[test]
    fn paths_are_in_the_base_path() {
        let app = App::from_env(&Env::from_iter([("APP_BASE_PATH", "/srv/app")]));

        assert_eq!(
            app.storage_path("app/invoice.pdf"),
            Path::new("/srv/app/storage/app/invoice.pdf")
        );
        assert_eq!(app.public_path("build"), Path::new("/srv/app/public/build"));
        assert_eq!(app.resource_path("views"), Path::new("/srv/app/resources/views"));
    }
}
