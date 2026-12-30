//! The `search` configuration section, which chooses the search engine and how the index syncs.

use std::fmt;
use std::time::Duration;

use crate::config::{__Builtin, Config, DriverSettings, Env, EnvInternals as _};
use crate::context::Internals as _;
use crate::time::ExactDuration;

fn non_empty(env: &Env, key: &str) -> Option<String> {
    env.get::<String>(key).filter(|value| !value.is_empty())
}

/// The search engine, the prefix of its index names, and how model writes reach the index.
///
/// | Field | Variable | Default |
/// | --- | --- | --- |
/// | `engine` | `SEARCH_ENGINE` and the engine's own variables | `database` |
/// | `prefix` | `SEARCH_PREFIX` | No prefix |
/// | `queue` | `SEARCH_QUEUE` | `false` |
/// | `debounce_for` | | 5 seconds |
/// | `max_wait` | | 1 minute |
///
/// Read it as `laravel::config().section::<Search>()`. To change it in code, write a config file
/// that returns it:
///
/// ```
/// use laravel::config::search::Search;
/// use laravel::config::{self, Env};
/// use laravel::time::ToSpan;
///
/// #[config::section]
/// fn search(env: &Env) -> Search {
///     Search {
///         debounce_for: 10.seconds().into(),
///         ..Search::from_env(env)
///     }
/// }
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Search {
    /// The engine that holds the index, read from `SEARCH_ENGINE` and the engine's own variables.
    pub engine: EngineConfig,
    /// The text before each index's name, such as `staging_`, read from `SEARCH_PREFIX`. A row's
    /// sync lock and debounce ID use the prefixed name too, so applications with different prefixes
    /// can share a cache.
    pub prefix: String,
    /// Whether a model write syncs the index from a queued job instead of during the write, read
    /// from `SEARCH_QUEUE`.
    pub queue: bool,
    /// How long a queued sync of a row waits for more writes of the row before it runs.
    pub debounce_for: ExactDuration,
    /// How long a queued sync of a row may wait while the row keeps changing.
    pub max_wait: ExactDuration,
}

impl Default for Search {
    fn default() -> Self {
        Self {
            engine: EngineConfig::Database,
            prefix: String::new(),
            queue: false,
            debounce_for: Duration::from_secs(5).into(),
            max_wait: Duration::from_secs(60).into(),
        }
    }
}

impl Search {
    /// Read the section from `SEARCH_ENGINE`, `SEARCH_PREFIX`, `SEARCH_QUEUE`, and the chosen
    /// engine's variables, starting from its defaults.
    #[must_use]
    pub fn from_env(env: &Env) -> Self {
        let defaults = Self::default();
        Self {
            engine: EngineConfig::from_env(env),
            prefix: env.get("SEARCH_PREFIX").unwrap_or(defaults.prefix),
            queue: env.get("SEARCH_QUEUE").unwrap_or(defaults.queue),
            ..defaults
        }
    }

    /// The section of the current application, or its defaults outside one.
    pub(crate) fn current() -> Self {
        crate::context::Context::current()
            .and_then(|context| context.config().get::<Self>().cloned())
            .unwrap_or_default()
    }
}

impl __Builtin for Search {
    fn __assign(self, config: &mut Config) {
        config.set(self);
    }
}

/// The engine that holds a search index, and its settings.
///
/// `SEARCH_ENGINE` chooses the variant by name. Any other name chooses a [custom
/// engine](CustomEngine) of that name, which a package registers with `app.search().extend(..)`.
///
/// ```
/// use laravel::config::Env;
/// use laravel::config::search::EngineConfig;
///
/// let env = Env::from_iter([("SEARCH_ENGINE", "meilisearch"), ("MEILISEARCH_HOST", "http://search:7700")]);
/// let EngineConfig::Meilisearch(meilisearch) = EngineConfig::from_env(&env) else {
///     unreachable!()
/// };
/// assert_eq!(meilisearch.host, "http://search:7700");
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum EngineConfig {
    /// Searches the model's table with SQL, so it needs no other service and no index to sync.
    #[default]
    Database,
    /// A [Meilisearch](https://www.meilisearch.com) server.
    Meilisearch(MeilisearchEngine),
    /// A [Typesense](https://typesense.org) server.
    Typesense(TypesenseEngine),
    /// [Turbopuffer](https://turbopuffer.com).
    Turbopuffer(TurbopufferEngine),
    /// Keeps nothing and finds nothing, for environments that shouldn't reach a search service.
    Discard,
    /// An engine that the application or a package registers by name.
    Custom(CustomEngine),
}

impl EngineConfig {
    /// Read the engine named by `SEARCH_ENGINE`, case-insensitively, with its own variables.
    #[must_use]
    pub fn from_env(env: &Env) -> Self {
        let name = env
            .get::<String>("SEARCH_ENGINE")
            .unwrap_or_else(|| "database".to_owned());
        match name.to_ascii_lowercase().as_str() {
            "database" => Self::Database,
            "meilisearch" => Self::Meilisearch(MeilisearchEngine::from_env(env)),
            "typesense" => Self::Typesense(TypesenseEngine::from_env(env)),
            "turbopuffer" => Self::Turbopuffer(TurbopufferEngine::from_env(env)),
            "discard" => Self::Discard,
            _ => Self::Custom(CustomEngine::new(name)),
        }
    }

    /// A custom engine whose driver is registered under `driver`.
    #[must_use]
    pub fn custom(driver: impl Into<String>) -> CustomEngine {
        CustomEngine::new(driver)
    }

    /// The engine's driver name, such as `meilisearch`.
    #[must_use]
    pub fn driver(&self) -> &str {
        match self {
            Self::Database => "database",
            Self::Meilisearch(_) => "meilisearch",
            Self::Typesense(_) => "typesense",
            Self::Turbopuffer(_) => "turbopuffer",
            Self::Discard => "discard",
            Self::Custom(engine) => &engine.driver,
        }
    }
}

/// A Meilisearch server, read from `MEILISEARCH_HOST`, `MEILISEARCH_KEY`, and the embedder's
/// variables, as [`MeilisearchEmbedder`] describes.
#[derive(Clone, PartialEq, Eq)]
pub struct MeilisearchEngine {
    /// The server's URL, such as `http://127.0.0.1:7700`. The default is `http://localhost:7700`.
    pub host: String,
    /// The API key, sent as a bearer token, or `None` for a server without a master key.
    pub key: Option<String>,
    /// The embedder that embeds the documents and the terms of semantic and hybrid searches, for
    /// models that declare no embeddings, or `None` for none.
    pub embedder: Option<MeilisearchEmbedder>,
}

impl MeilisearchEngine {
    /// Read `MEILISEARCH_HOST`, `MEILISEARCH_KEY`, and the embedder's variables.
    #[must_use]
    pub fn from_env(env: &Env) -> Self {
        Self {
            host: env
                .get("MEILISEARCH_HOST")
                .unwrap_or_else(|| "http://localhost:7700".to_owned()),
            key: non_empty(env, "MEILISEARCH_KEY"),
            embedder: MeilisearchEmbedder::from_env(env),
        }
    }
}

impl fmt::Debug for MeilisearchEngine {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("MeilisearchEngine")
            .field("host", &self.host)
            .field("key", &self.key.as_ref().map(|_| "[redacted]"))
            .field("embedder", &self.embedder)
            .finish()
    }
}

/// The embedder that Meilisearch embeds documents and search terms with, for models that declare
/// no embeddings.
///
/// `search:index` sets up a Hugging Face or OpenAI embedder named `laravel` in each such model's
/// index, whose document template joins the model's text fields with blank lines. Meilisearch
/// embeds at most the first 400 bytes of that text, and embeds every document again when the
/// embedder's source, model, or template changes. A [`Named`](Self::Named) embedder is one the
/// application set up in each index's settings itself, which Laravel leaves as it is.
///
/// | Variant | Variables |
/// | --- | --- |
/// | `HuggingFace` | `MEILISEARCH_EMBEDDING_SOURCE=huggingFace` and `MEILISEARCH_EMBEDDING_MODEL` |
/// | `OpenAi` | `MEILISEARCH_EMBEDDING_SOURCE=openAi`, `MEILISEARCH_EMBEDDING_MODEL`, and `MEILISEARCH_EMBEDDING_API_KEY` |
/// | `Named` | `MEILISEARCH_EMBEDDER` |
///
/// ```
/// use laravel::config::Env;
/// use laravel::config::search::{MeilisearchEmbedder, MeilisearchEngine};
///
/// let env = Env::from_iter([
///     ("MEILISEARCH_EMBEDDING_SOURCE", "huggingFace"),
///     ("MEILISEARCH_EMBEDDING_MODEL", "BAAI/bge-small-en-v1.5"),
/// ]);
/// assert_eq!(
///     MeilisearchEngine::from_env(&env).embedder,
///     Some(MeilisearchEmbedder::HuggingFace {
///         model: "BAAI/bge-small-en-v1.5".into()
///     })
/// );
/// ```
///
/// Setting both `MEILISEARCH_EMBEDDER` and `MEILISEARCH_EMBEDDING_SOURCE`, a source other than
/// `huggingFace` and `openAi`, a source without a model, or `openAi` without an API key stops the
/// application from starting.
#[derive(Clone, PartialEq, Eq)]
pub enum MeilisearchEmbedder {
    /// A [Hugging Face](https://huggingface.co/models) model that Meilisearch runs itself, such as
    /// `BAAI/bge-small-en-v1.5`.
    HuggingFace {
        /// The model's name.
        model: String,
    },
    /// An [OpenAI](https://platform.openai.com/docs/guides/embeddings) embedding model, such as
    /// `text-embedding-3-small`, which Meilisearch calls with the API key.
    OpenAi {
        /// The model's name.
        model: String,
        /// The OpenAI API key that Meilisearch embeds with.
        api_key: String,
    },
    /// An embedder that the application set up in each index's settings, by its name.
    Named(String),
}

impl MeilisearchEmbedder {
    /// Read `MEILISEARCH_EMBEDDER`, or `MEILISEARCH_EMBEDDING_SOURCE`, `MEILISEARCH_EMBEDDING_MODEL`,
    /// and `MEILISEARCH_EMBEDDING_API_KEY`, recording a problem for `Env::validate` when they don't
    /// make an embedder.
    fn from_env(env: &Env) -> Option<Self> {
        let name = non_empty(env, "MEILISEARCH_EMBEDDER");
        let source = env.get::<Source>("MEILISEARCH_EMBEDDING_SOURCE");
        let model = non_empty(env, "MEILISEARCH_EMBEDDING_MODEL");
        let api_key = non_empty(env, "MEILISEARCH_EMBEDDING_API_KEY");
        let Some(source) = source else {
            return name.map(Self::Named);
        };
        if name.is_some() {
            env.record_problem(
                "MEILISEARCH_EMBEDDING_SOURCE",
                "`MEILISEARCH_EMBEDDER` and `MEILISEARCH_EMBEDDING_SOURCE` are both set, but Meilisearch embeds with \
                 one embedder: set `MEILISEARCH_EMBEDDER` to use an embedder you set up in each index's settings, \
                 or `MEILISEARCH_EMBEDDING_SOURCE` to have `search:index` set one up"
                    .to_owned(),
            );
            return None;
        }
        let Some(model) = model else {
            let (name, example) = match source {
                Source::HuggingFace => ("huggingFace", "`BAAI/bge-small-en-v1.5`"),
                Source::OpenAi => ("openAi", "`text-embedding-3-small`"),
            };
            env.record_problem(
                "MEILISEARCH_EMBEDDING_MODEL",
                format!(
                    "`MEILISEARCH_EMBEDDING_SOURCE` is set to `{name}`, but `MEILISEARCH_EMBEDDING_MODEL` isn't set: \
                     name the model to embed with, such as {example}"
                ),
            );
            return None;
        };
        match source {
            Source::HuggingFace => Some(Self::HuggingFace { model }),
            Source::OpenAi => {
                let Some(api_key) = api_key else {
                    env.record_problem(
                        "MEILISEARCH_EMBEDDING_API_KEY",
                        "`MEILISEARCH_EMBEDDING_SOURCE` is set to `openAi`, but `MEILISEARCH_EMBEDDING_API_KEY` isn't \
                         set: set it to the OpenAI API key that Meilisearch embeds with"
                            .to_owned(),
                    );
                    return None;
                };
                Some(Self::OpenAi { model, api_key })
            }
        }
    }
}

impl fmt::Debug for MeilisearchEmbedder {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::HuggingFace { model } => formatter.debug_struct("HuggingFace").field("model", model).finish(),
            Self::OpenAi { model, .. } => formatter
                .debug_struct("OpenAi")
                .field("model", model)
                .field("api_key", &"[redacted]")
                .finish(),
            Self::Named(name) => formatter.debug_tuple("Named").field(name).finish(),
        }
    }
}

/// A value of `MEILISEARCH_EMBEDDING_SOURCE`, which Meilisearch spells this way.
#[derive(Clone, Copy)]
enum Source {
    HuggingFace,
    OpenAi,
}

impl std::str::FromStr for Source {
    type Err = &'static str;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "huggingFace" => Ok(Self::HuggingFace),
            "openAi" => Ok(Self::OpenAi),
            _ => Err("it isn't an embedding source: use `huggingFace` or `openAi`"),
        }
    }
}

/// A Typesense server, read from `TYPESENSE_HOST`, `TYPESENSE_PORT`, `TYPESENSE_PROTOCOL`,
/// `TYPESENSE_API_KEY`, `TYPESENSE_EMBEDDING_MODEL`, and `TYPESENSE_EMBEDDING_API_KEY`.
#[derive(Clone, PartialEq, Eq)]
pub struct TypesenseEngine {
    /// The server's host. The default is `localhost`.
    pub host: String,
    /// The server's port. The default is `8108`.
    pub port: u16,
    /// `http` or `https`. The default is `http`.
    pub protocol: String,
    /// The API key, which Typesense requires.
    pub api_key: Option<String>,
    /// A model that Typesense embeds the text fields and the terms of semantic and hybrid
    /// searches with, such as `ts/all-MiniLM-L12-v2`, for models that declare no embeddings. The
    /// collection then has an `embedding` field that Typesense fills.
    pub embedding_model: Option<String>,
    /// The API key of a hosted embedding model, such as `openai/text-embedding-3-small`.
    pub embedding_api_key: Option<String>,
}

impl TypesenseEngine {
    /// Read `TYPESENSE_HOST`, `TYPESENSE_PORT`, `TYPESENSE_PROTOCOL`, `TYPESENSE_API_KEY`,
    /// `TYPESENSE_EMBEDDING_MODEL`, and `TYPESENSE_EMBEDDING_API_KEY`.
    #[must_use]
    pub fn from_env(env: &Env) -> Self {
        Self {
            host: env.get("TYPESENSE_HOST").unwrap_or_else(|| "localhost".to_owned()),
            port: env.get("TYPESENSE_PORT").unwrap_or(8108),
            protocol: env.get("TYPESENSE_PROTOCOL").unwrap_or_else(|| "http".to_owned()),
            api_key: non_empty(env, "TYPESENSE_API_KEY"),
            embedding_model: non_empty(env, "TYPESENSE_EMBEDDING_MODEL"),
            embedding_api_key: non_empty(env, "TYPESENSE_EMBEDDING_API_KEY"),
        }
    }

    /// The server's URL, such as `http://localhost:8108`.
    #[must_use]
    pub fn url(&self) -> String {
        format!("{}://{}:{}", self.protocol, self.host, self.port)
    }
}

impl fmt::Debug for TypesenseEngine {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("TypesenseEngine")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("protocol", &self.protocol)
            .field("api_key", &self.api_key.as_ref().map(|_| "[redacted]"))
            .field("embedding_model", &self.embedding_model)
            .field(
                "embedding_api_key",
                &self.embedding_api_key.as_ref().map(|_| "[redacted]"),
            )
            .finish()
    }
}

/// Turbopuffer, read from `TURBOPUFFER_API_KEY`, `TURBOPUFFER_REGION`, `TURBOPUFFER_BASE_URL`, and
/// `TURBOPUFFER_EMBEDDING_MODEL`.
#[derive(Clone, PartialEq, Eq)]
pub struct TurbopufferEngine {
    /// The API key, which Turbopuffer requires.
    pub api_key: Option<String>,
    /// The region, such as `gcp-us-central1`, the default.
    pub region: String,
    /// The API's URL, or `None` for the region's, `https://{region}.turbopuffer.com`.
    pub base_url: Option<String>,
    /// A model that Turbopuffer embeds the text fields and the terms of semantic and hybrid
    /// searches with, for models that declare no embeddings. The namespace then has an
    /// `embedding_input` attribute that Turbopuffer embeds.
    pub embedding_model: Option<String>,
}

impl TurbopufferEngine {
    /// Read `TURBOPUFFER_API_KEY`, `TURBOPUFFER_REGION`, `TURBOPUFFER_BASE_URL`, and
    /// `TURBOPUFFER_EMBEDDING_MODEL`.
    #[must_use]
    pub fn from_env(env: &Env) -> Self {
        Self {
            api_key: non_empty(env, "TURBOPUFFER_API_KEY"),
            region: env
                .get("TURBOPUFFER_REGION")
                .unwrap_or_else(|| "gcp-us-central1".to_owned()),
            base_url: non_empty(env, "TURBOPUFFER_BASE_URL"),
            embedding_model: non_empty(env, "TURBOPUFFER_EMBEDDING_MODEL"),
        }
    }

    /// The API's URL.
    #[must_use]
    pub fn url(&self) -> String {
        self.base_url
            .clone()
            .unwrap_or_else(|| format!("https://{}.turbopuffer.com", self.region))
    }
}

impl fmt::Debug for TurbopufferEngine {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("TurbopufferEngine")
            .field("api_key", &self.api_key.as_ref().map(|_| "[redacted]"))
            .field("region", &self.region)
            .field("base_url", &self.base_url)
            .field("embedding_model", &self.embedding_model)
            .finish()
    }
}

/// An engine that a driver registered by name creates.
///
/// [`EngineConfig::custom`] returns one, and `SEARCH_ENGINE` set to the driver's name chooses
/// one without settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomEngine {
    /// The driver's name, matched case-insensitively.
    pub driver: String,
    /// The engine's own settings, which the driver's factory reads with
    /// [`EngineDefinition::settings`](crate::search::EngineDefinition::settings).
    pub settings: Option<DriverSettings>,
}

impl CustomEngine {
    fn new(driver: impl Into<String>) -> Self {
        Self {
            driver: driver.into(),
            settings: None,
        }
    }

    /// Gives the engine settings of a type that the driver defines.
    ///
    /// ```
    /// use laravel::config::search::{EngineConfig, Search};
    ///
    /// #[derive(Debug)]
    /// struct AlgoliaSettings {
    ///     app_id: String,
    /// }
    ///
    /// let search = Search {
    ///     engine: EngineConfig::custom("algolia")
    ///         .settings(AlgoliaSettings { app_id: "ABC123".into() })
    ///         .into(),
    ///     ..Search::default()
    /// };
    /// ```
    #[must_use]
    pub fn settings<T: fmt::Debug + Send + Sync + 'static>(mut self, settings: T) -> Self {
        self.settings = Some(crate::config::driver_settings(settings));
        self
    }
}

impl From<CustomEngine> for EngineConfig {
    fn from(engine: CustomEngine) -> Self {
        Self::Custom(engine)
    }
}
