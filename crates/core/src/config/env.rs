use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{Mutex, MutexGuard, PoisonError};

/// The environment variables that configuration is read from.
///
/// [`Env::from_process`] reads the process's environment along with `.env`. In tests, build an
/// `Env` from a fixed set of variables with [`Env::from_iter`]:
///
/// ```
/// use laravel::config::Env;
///
/// let env = Env::from_iter([("SESSION_LIFETIME", "60"), ("APP_DEBUG", "maybe")]);
///
/// assert_eq!(env.get::<u64>("SESSION_LIFETIME"), Some(60));
/// assert_eq!(env.get::<bool>("APP_DEBUG"), None);
/// assert!(env.validate().is_err());
/// ```
///
/// Reading a variable that's set to an invalid value doesn't fail at that point. The read
/// returns `None`, so a default can follow, and the `Env` records the problem. Later,
/// [`Env::validate`] reports every recorded problem at once. The application validates its
/// `Env` after its config files have run, so a typo stops the application at startup instead of
/// leaving the default in place without a warning.
#[derive(Default)]
pub struct Env {
    vars: HashMap<String, String>,
    problems: Mutex<Vec<Problem>>,
    /// The `.env` file's variables, for the process's environment.
    dotenv: Vec<(String, String)>,
}

#[derive(Clone)]
struct Problem {
    key: String,
    message: String,
}

#[derive(Clone, Default)]
pub(crate) struct Problems(Vec<Problem>);

/// Messages may include values, so `Debug` shows only the names.
impl fmt::Debug for Problems {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list()
            .entries(self.0.iter().map(|problem| &problem.key))
            .finish()
    }
}

impl Env {
    /// Returns the process's environment, plus the variables that the `.env` file in the working
    /// directory sets. A variable already set in the process takes precedence over `.env`.
    ///
    /// If `.env` can't be read or contains a syntax error, `from_process` loads none of its
    /// variables, and [`Env::validate`] reports the problem.
    ///
    /// `from_process` leaves the process's environment unchanged, so applications created in
    /// tests don't change the environment that they share.
    /// [`Application::run`](crate::Application::run) does load `.env` into the process's
    /// environment, so libraries that read the process's environment directly see the
    /// variables.
    #[must_use]
    pub fn from_process() -> Self {
        Self::from_process_and_files(&[(".env", PathBuf::from(".env"))], true)
    }

    fn from_process_and_files(files: &[(&str, PathBuf)], keep_dotenv: bool) -> Self {
        let mut env: Self = std::env::vars_os()
            .filter_map(|(key, value)| Some((key.into_string().ok()?, value.into_string().ok()?)))
            .collect();

        for (label, path) in files {
            match super::dotenv::read(path) {
                Ok(Some(dotenv)) => {
                    for (key, value) in &dotenv {
                        env.vars.entry(key.clone()).or_insert_with(|| value.clone());
                    }
                    if keep_dotenv {
                        env.dotenv = dotenv;
                    }
                    break;
                }
                Ok(None) => {}
                Err(message) => {
                    env.record(label, message);
                    break;
                }
            }
        }

        env
    }

    /// Returns a variable parsed into `T`, or `None` when the variable is missing, empty, or
    /// invalid, so a default can follow:
    ///
    /// ```
    /// # let env = laravel::config::Env::default();
    /// let lifetime: u64 = env.get("SESSION_LIFETIME").unwrap_or(120);
    /// ```
    ///
    /// The values `null`, `empty`, `(null)`, and `(empty)`, in any letter case, count as no
    /// value. For example, `SESSION_DOMAIN=null` sets no domain.
    ///
    /// `get` removes a matching pair of quotes around a value, as `.env` parsing does. So
    /// `APP_NAME="My App"` reads as `My App`, even when a tool such as `docker run --env-file`
    /// passes the quotes along.
    ///
    /// A boolean reads `true`, `(true)`, `1`, `on`, and `yes` as `true`, and `false`, `(false)`,
    /// `0`, `off`, and `no` as `false`, in any letter case. When a value isn't valid for `T`,
    /// `get` returns `None` and the `Env` records the problem for [`Env::validate`].
    pub fn get<T>(&self, key: &str) -> Option<T>
    where
        T: FromStr,
        T::Err: fmt::Display,
    {
        let value = self.value(key)?;

        match parse(value) {
            Ok(parsed) => Some(parsed),
            Err(error) => {
                self.record(key, format!("`{key}` is set to `{value}`, which is invalid: {error}"));
                None
            }
        }
    }

    /// Returns a variable the application can't run without, parsed into `T`.
    ///
    /// ```
    /// use laravel::config::Env;
    ///
    /// let env = Env::default();
    /// let stripe_key: String = env.require("STRIPE_KEY");
    ///
    /// let error = env.validate().unwrap_err();
    /// assert!(error.to_string().contains("`STRIPE_KEY` is required, but isn't set"));
    /// ```
    ///
    /// When the variable is missing, `require` records the problem for [`Env::validate`], in the
    /// same list where [`get`](Env::get) records invalid values. The application then refuses to
    /// start and lists the variable with every other problem. Until validation runs, `require`
    /// returns `T`'s default for a missing or invalid variable.
    pub fn require<T>(&self, key: &str) -> T
    where
        T: FromStr + Default,
        T::Err: fmt::Display,
    {
        if self.value(key).is_none() {
            self.record(key, format!("`{key}` is required, but isn't set"));
        }

        self.get(key).unwrap_or_default()
    }

    /// Checks that every variable read so far was valid.
    ///
    /// # Errors
    ///
    /// Returns an [`InvalidEnv`] that lists every problem recorded so far. A problem is a
    /// variable set to a value that isn't valid for the type it was read as, a
    /// [required](Env::require) variable that isn't set, or a `.env` file that can't be read.
    pub fn validate(&self) -> Result<(), InvalidEnv> {
        let problems = self.problems();

        if problems.is_empty() {
            Ok(())
        } else {
            Err(InvalidEnv {
                problems: problems.iter().map(|problem| problem.message.clone()).collect(),
            })
        }
    }

    pub(crate) fn read_apart<T>(&self, read: impl FnOnce(&Self) -> T) -> (T, Problems) {
        let others = std::mem::take(&mut *self.problems());
        let value = read(self);
        let recorded = std::mem::replace(&mut *self.problems(), others);

        (value, Problems(recorded))
    }

    pub(crate) fn record_all(&self, problems: &Problems) {
        for problem in &problems.0 {
            self.record(&problem.key, problem.message.clone());
        }
    }

    /// The names of the variables that are set.
    pub(super) fn keys(&self) -> impl Iterator<Item = &str> {
        self.vars.keys().map(String::as_str)
    }

    fn value(&self, key: &str) -> Option<&str> {
        Some(unquote(self.vars.get(key)?)).filter(|value| !is_blank(value))
    }

    fn record(&self, key: &str, message: String) {
        let mut problems = self.problems();

        if !problems.iter().any(|problem| problem.key == key) {
            problems.push(Problem {
                key: key.to_owned(),
                message,
            });
        }
    }

    fn problems(&self) -> MutexGuard<'_, Vec<Problem>> {
        self.problems.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Framework-only helpers on [`Env`], used to assemble test environments and to record problems.
pub trait EnvInternals {
    /// Returns the process's environment plus `.env.testing` in `dir` when it exists, or `.env`
    /// in `dir` otherwise. Process variables take precedence over the file.
    fn from_testing_dir(dir: &Path) -> Self;

    /// Returns whether `key` is set to a non-blank value.
    fn is_set(&self, key: &str) -> bool;

    /// Inserts each `(key, value)` whose `key` is currently unset or blank.
    fn set_fallbacks<'a>(&mut self, vars: impl IntoIterator<Item = (&'a str, &'a str)>);

    /// Inserts or replaces variables from `vars`.
    fn set(&mut self, vars: Vec<(String, String)>);

    /// Records a problem with `key`, such as a combination of variables a section can't use, for
    /// [`Env::validate`].
    fn record_problem(&self, key: &str, message: String);

    /// Takes the `.env` file's variables, which `Application::run` exports to the process.
    fn take_dotenv(&mut self) -> Vec<(String, String)>;
}

impl EnvInternals for Env {
    fn from_testing_dir(dir: &Path) -> Self {
        Self::from_process_and_files(
            &[(".env.testing", dir.join(".env.testing")), (".env", dir.join(".env"))],
            false,
        )
    }

    fn is_set(&self, key: &str) -> bool {
        self.value(key).is_some()
    }

    fn set_fallbacks<'a>(&mut self, vars: impl IntoIterator<Item = (&'a str, &'a str)>) {
        for (key, value) in vars {
            if self.value(key).is_none() {
                self.vars.insert(key.to_owned(), value.to_owned());
            }
        }
    }

    fn set(&mut self, vars: Vec<(String, String)>) {
        self.vars.extend(vars);
    }

    fn record_problem(&self, key: &str, message: String) {
        self.record(key, message);
    }

    fn take_dotenv(&mut self) -> Vec<(String, String)> {
        std::mem::take(&mut self.dotenv)
    }
}

impl<K: Into<String>, V: Into<String>> FromIterator<(K, V)> for Env {
    fn from_iter<I: IntoIterator<Item = (K, V)>>(vars: I) -> Self {
        Self {
            vars: vars
                .into_iter()
                .map(|(key, value)| (key.into(), value.into()))
                .collect(),
            problems: Mutex::default(),
            dotenv: Vec::new(),
        }
    }
}

/// Values are often secrets, so `Debug` shows only the names.
impl fmt::Debug for Env {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut keys: Vec<_> = self.vars.keys().collect();
        keys.sort_unstable();

        f.debug_struct("Env").field("vars", &keys).finish_non_exhaustive()
    }
}

/// The error that [`Env::validate`] returns.
///
/// `InvalidEnv` lists every variable that was invalid or required but missing, and any problem
/// reading `.env`. Its `Display` output shows one problem per line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidEnv {
    problems: Vec<String>,
}

impl fmt::Display for InvalidEnv {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the environment is invalid:")?;

        for problem in &self.problems {
            write!(f, "\n  - {problem}")?;
        }

        Ok(())
    }
}

impl std::error::Error for InvalidEnv {}

fn parse<T: FromStr>(value: &str) -> Result<T, T::Err> {
    value.parse().or_else(|error| match boolean(value) {
        Some(boolean) => boolean.parse().map_err(|_| error),
        None => Err(error),
    })
}

fn boolean(value: &str) -> Option<&'static str> {
    match value.to_ascii_lowercase().as_str() {
        "true" | "1" | "on" | "yes" | "(true)" => Some("true"),
        "false" | "0" | "off" | "no" | "(false)" => Some("false"),
        _ => None,
    }
}

fn is_blank(value: &str) -> bool {
    value.is_empty()
        || ["null", "(null)", "empty", "(empty)"]
            .iter()
            .any(|word| value.eq_ignore_ascii_case(word))
}

fn unquote(value: &str) -> &str {
    ['"', '\'']
        .into_iter()
        .find_map(|quote| value.strip_prefix(quote)?.strip_suffix(quote))
        .unwrap_or(value)
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case::one("1", true)]
    #[case::on("on", true)]
    #[case::yes("YES", true)]
    #[case::upper("TRUE", true)]
    #[case::parenthesized("(true)", true)]
    #[case::zero("0", false)]
    #[case::off("off", false)]
    #[case::no("no", false)]
    #[case::title("False", false)]
    fn booleans_accept_common_words_in_any_case(#[case] value: &str, #[case] expected: bool) {
        let env = Env::from_iter([("FLAG", value)]);

        assert_eq!(env.get("FLAG"), Some(expected));
        assert!(env.validate().is_ok());
    }

    #[rstest]
    #[case::blank("")]
    #[case("null")]
    #[case("(null)")]
    #[case("NULL")]
    #[case("empty")]
    #[case("(empty)")]
    #[case::quoted("\"null\"")]
    #[case::single_quoted("'(empty)'")]
    fn null_and_empty_are_no_value(#[case] value: &str) {
        assert_eq!(
            Env::from_iter([("SESSION_DOMAIN", value)]).get::<String>("SESSION_DOMAIN"),
            None
        );
    }

    #[rstest]
    #[case::double("\"My App\"", "My App")]
    #[case::single("'My App'", "My App")]
    #[case::inner("My \"App\"", "My \"App\"")]
    #[case::mismatched("\"My App'", "\"My App'")]
    #[case::lone("\"", "\"")]
    fn matching_quotes_around_values_are_removed(#[case] value: &str, #[case] expected: &str) {
        assert_eq!(
            Env::from_iter([("APP_NAME", value)])
                .get::<String>("APP_NAME")
                .as_deref(),
            Some(expected)
        );
    }

    #[test]
    fn quoted_values_parse_as_their_type() {
        let env = Env::from_iter([
            ("APP_DEBUG", "\"true\""),
            ("SESSION_LIFETIME", "'60'"),
            ("EMPTY", "\"\""),
        ]);

        assert_eq!(env.get("APP_DEBUG"), Some(true));
        assert_eq!(env.get::<u64>("SESSION_LIFETIME"), Some(60));
        assert_eq!(env.get::<String>("EMPTY"), None);
        assert!(env.validate().is_ok());
    }

    #[test]
    fn numbers_are_not_mistaken_for_booleans() {
        assert_eq!(Env::from_iter([("COUNT", "1")]).get::<u64>("COUNT"), Some(1));
    }

    #[test]
    fn validating_lists_every_invalid_variable_once() {
        let env = Env::from_iter([("APP_DEBUG", "maybe"), ("SESSION_LIFETIME", "forever")]);
        env.get::<bool>("APP_DEBUG");
        env.get::<bool>("APP_DEBUG");
        env.get::<u64>("SESSION_LIFETIME");

        assert_eq!(
            env.validate().unwrap_err().to_string(),
            "the environment is invalid:\n  \
             - `APP_DEBUG` is set to `maybe`, which is invalid: provided string was not `true` or `false`\n  \
             - `SESSION_LIFETIME` is set to `forever`, which is invalid: invalid digit found in string"
        );
    }

    #[test]
    fn invalid_required_variables_are_listed_once() {
        let env = Env::from_iter([("SESSION_LIFETIME", "forever")]);

        assert_eq!(env.require::<u64>("SESSION_LIFETIME"), 0);
        assert_eq!(
            env.validate().unwrap_err().to_string(),
            "the environment is invalid:\n  \
             - `SESSION_LIFETIME` is set to `forever`, which is invalid: invalid digit found in string"
        );
    }

    #[test]
    fn debug_output_hides_values() {
        let output = format!("{:?}", Env::from_iter([("APP_KEY", "base64:secret")]));

        assert!(output.contains("APP_KEY"));
        assert!(!output.contains("secret"));
    }

    #[test]
    fn dotenv_is_read_without_changing_the_process() {
        let path = std::env::temp_dir().join(format!("laravel-env-{}", std::process::id()));
        std::fs::write(&path, "LARAVEL_ENV_TEST_NAME=Laravel\nPATH=/from/dotenv\n").unwrap();

        let mut env = Env::from_process_and_files(&[(".env", path.clone())], true);
        let _ = std::fs::remove_file(&path);

        assert_eq!(env.get::<String>("LARAVEL_ENV_TEST_NAME").as_deref(), Some("Laravel"));
        assert_ne!(
            env.get::<String>("PATH").as_deref(),
            Some("/from/dotenv"),
            "the process wins"
        );
        assert!(std::env::var_os("LARAVEL_ENV_TEST_NAME").is_none());
        assert!(
            env.take_dotenv()
                .contains(&("LARAVEL_ENV_TEST_NAME".to_owned(), "Laravel".to_owned()))
        );
    }

    #[test]
    fn testing_dir_prefers_env_testing_over_dotenv_and_keeps_set_values_over_fallbacks() {
        let dir = std::env::temp_dir().join(format!("laravel-env-testing-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(".env"),
            "LARAVEL_FROM_DOTENV=yes\nLARAVEL_SHARED=dotenv\nLARAVEL_BLANK=\n",
        )
        .unwrap();

        let mut from_dotenv = Env::from_testing_dir(&dir);
        from_dotenv.set_fallbacks([("LARAVEL_SHARED", "fallback"), ("LARAVEL_BLANK", "filled")]);
        assert_eq!(from_dotenv.get::<String>("LARAVEL_FROM_DOTENV").as_deref(), Some("yes"));
        assert_eq!(from_dotenv.get::<String>("LARAVEL_SHARED").as_deref(), Some("dotenv"));
        assert_eq!(from_dotenv.get::<String>("LARAVEL_BLANK").as_deref(), Some("filled"));
        assert!(from_dotenv.take_dotenv().is_empty());

        std::fs::write(dir.join(".env.testing"), "LARAVEL_SHARED=testing\n").unwrap();
        let from_testing = Env::from_testing_dir(&dir);
        assert_eq!(from_testing.get::<String>("LARAVEL_SHARED").as_deref(), Some("testing"));
        assert_eq!(
            from_testing.get::<String>("LARAVEL_FROM_DOTENV"),
            None,
            ".env.testing replaces .env instead of merging with it"
        );

        std::fs::write(dir.join(".env.testing"), "BROKEN LINE WITHOUT EQUALS\n").unwrap();
        let broken = Env::from_testing_dir(&dir);
        let error = broken.validate().expect_err("malformed .env.testing fails validation");
        assert!(error.to_string().contains(".env.testing"), "{error}");
        assert_eq!(
            broken.get::<String>("LARAVEL_FROM_DOTENV"),
            None,
            "malformed .env.testing doesn't fall back to .env"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
