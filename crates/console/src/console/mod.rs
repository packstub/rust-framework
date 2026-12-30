//! `laravel::console`, which the `laravel-rust` package documents.

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fmt::Write;
use std::sync::{Arc, OnceLock};

use futures_util::future::BoxFuture;
use indexmap::IndexMap;
use tracing::Instrument;

use crate::context::{Context, Internals};
use crate::error::Result;
use crate::errors::cloud::{self, Execution};
use crate::errors::panic::catch_quietly;
use crate::time::{Span, ToSpan};

mod arguments;
#[doc(hidden)]
pub mod color;
#[doc(hidden)]
pub mod markup;
mod output;
mod progress;
mod prompt;
#[doc(hidden)]
pub mod signals;
#[doc(hidden)]
pub mod theme;
mod verbosity;

#[doc(hidden)]
pub use arguments::is_global_option;
use color::Colors;
pub use markup::escape_markup;
#[doc(hidden)]
pub use output::OutputClosed;
pub use output::{Console, ConsoleInternals};
pub use progress::{Progress, ProgressGroup, ProgressUpdate};
#[doc(hidden)]
pub use prompt::{Answer, ChoiceAnswer, ExpectedPrompt};
pub use prompt::{Choice, ChoicePrompt, MultiselectPrompt, PasswordPrompt, Prompt, PromptError, SearchPrompt, Suggest};
#[doc(hidden)]
pub use signals::trap_stop;
pub use signals::{Shutdown, Signal, Signals};
use theme::Tone;
pub use verbosity::Verbosity;

/// The clap crate, re-exported so commands can define their arguments without depending on clap
/// directly.
pub use clap;

/// Turn an async function into a command, or implement [`Command`] from a command struct's
/// async `handle` method.
///
/// On a function, the attribute takes the command's name, followed by any of clap's
/// `#[command(..)]` options, such as `visible_alias = "mail"` or `hide = true`. The function's doc
/// comment becomes the command's description. Its arguments become the command's arguments and
/// options, which take their help from their doc comments and accept clap's `#[arg(..)]` options.
///
/// Some arguments come from Laravel instead of the command line. A command function may take one
/// `&mut Console`, one `&Application`, and any number of `Inject<T>` services and `Section<T>`
/// config sections, and Laravel resolves them when the command runs. [`Commands::discover`]
/// registers the command functions in the `app` crate.
///
/// ```
/// use laravel::console::{Console, command};
///
/// /// Greet someone by name.
/// #[command("greet", visible_alias = "hello")]
/// async fn greet(
///     /// The person to greet.
///     name: String,
///     /// Shout the greeting.
///     #[arg(long)]
///     loud: bool,
///     console: &mut Console,
/// ) -> laravel::Result<()> {
///     let greeting = format!("Hello, {name}!");
///     console.line(if loud { greeting.to_uppercase() } else { greeting });
///
///     Ok(())
/// }
///
/// # fn main() {
/// let app = laravel::Application::configure()
///     .replace_env(laravel::config::Env::default())
///     .with_commands(|commands, _| { commands.add::<greet>(); })
///     .create();
///
/// laravel::testing::__run(async {
///     use laravel::testing::MakesConsoleRequests;
///
///     app.command("hello Taylor --loud")
///         .await
///         .assert_successful()
///         .assert_output_contains("HELLO, TAYLOR!");
/// });
/// # }
/// ```
///
/// On an impl, the struct derives `clap::Parser` and names the command with
/// `#[command(name = ..)]`. Its `handle` method consumes `self` and takes the same Laravel-provided
/// arguments in any order. The [module example](self) shows this form. Both forms return `()`,
/// `u8`, `laravel::Result<()>`, or `laravel::Result<u8>`.
///
/// The attribute doesn't support generic functions, impls, or methods. Declare a command function
/// at the top level of a module, not inside another function.
///
/// The `long_running` option marks a command that runs until something stops it, as a server or a
/// worker does. Laravel runs such a command without a `command` span, so no span stays open for
/// the life of the process.
///
/// The `with_ticks` option also runs the application's [ticks](crate::task::Ticks) while the command
/// runs, with [`Host::Command`](crate::foundation::Host::Command) and the command's name as their
/// host, and their shutdown ticks once it returns. A command with `with_ticks` is long-running too.
///
/// `isolatable` adds `--isolated[=<CODE>]` to skip a run when another instance holds the
/// command's cache lock. Use `isolated` to take the lock even without the flag. A skipped run
/// exits with `CODE`, or `isolated_exit_code` (default `0`). Set `isolated_for = 10.minutes()`
/// to change how long the lock survives if the command stops without releasing it (default one
/// hour). A command struct can define [`isolatable_id`](Command::isolatable_id) and
/// [`isolated_for`](Command::isolated_for) alongside `handle` to choose the lock from its arguments.
///
/// ```
/// use laravel::console::command;
///
/// /// Fetch new posts from every feed until stopped.
/// #[command("feeds:watch", with_ticks)]
/// async fn watch_feeds() {
///     std::future::pending::<()>().await;
/// }
/// # fn main() {}
/// ```
///
/// A `handle` method that borrows `self`, or that takes an argument Laravel can't provide, doesn't
/// compile:
///
/// ```compile_fail
/// use laravel::console::clap;
/// #[derive(clap::Parser)]
/// struct Invalid;
/// #[laravel::console::command]
/// impl Invalid {
///     async fn handle(&self) {}
/// }
/// ```
///
/// ```compile_fail
/// use laravel::console::clap;
/// #[derive(clap::Parser)]
/// struct Invalid;
/// #[laravel::console::command]
/// impl Invalid {
///     async fn handle(self, request: laravel::http::Request) {}
/// }
/// ```
pub use laravel_rust_macros::command;

/// A discovered command, which [`Commands::discover`] registers for its crate.
#[doc(hidden)]
#[derive(Debug)]
pub struct __Registration {
    pub crate_name: &'static str,
    pub name: fn() -> &'static str,
    pub definition: fn() -> clap::Command,
    pub register: fn(&mut Commands),
}
inventory::collect!(__Registration);

/// When a command takes its cache lock and how it reports contention.
#[derive(Clone, Copy, Debug, Default)]
pub struct Isolation {
    /// Take the lock even when the caller omits `--isolated`.
    pub by_default: bool,
    /// Exit status when another run holds the lock and the caller didn't specify a code.
    pub exit_code: u8,
}

/// A command that parses its arguments with clap.
///
/// Most commands implement this trait with [`macro@command`]. The command's clap definition
/// supplies its name, description, arguments, and options. Each run boots the application and
/// gets a fresh application context.
pub trait Command: clap::Parser + Send + 'static {
    /// Whether the command runs until something stops it, as a server or a worker does.
    ///
    /// A long-running command has no `command` span, so no span stays open for the life of the
    /// process. [`macro@command`] sets this constant from its `long_running` option.
    const LONG_RUNNING: bool = false;

    /// Whether the command runs the application's [ticks](crate::task::Ticks) while it runs.
    ///
    /// Tests that run the command don't run its ticks. [`macro@command`] sets this constant from
    /// its `with_ticks` option.
    const TICKS: bool = false;

    /// Offer `--isolated` when set. [`macro@command`] sets this for `isolatable` and `isolated`.
    const ISOLATION: Option<Isolation> = None;

    /// An optional suffix for the command's lock name, such as a tenant ID.
    fn isolatable_id(&self) -> Option<String> {
        None
    }

    /// How long the lock survives if the command stops without releasing it.
    fn isolated_for(&self) -> Span {
        1.hour()
    }

    /// Run the command and return its exit status.
    ///
    /// # Errors
    ///
    /// An error fails the command. The console prints the error to stderr, Laravel reports it
    /// through the application's error handler, and the command exits with status `1`.
    fn handle(self, console: &mut Console) -> impl Future<Output = Result<u8>> + Send;
}

/// The current application's console definition, with every registered command.
///
/// Returns a copy that includes the global options and help, so changing it doesn't change the
/// registered commands. During a command, the definition's binary name is the name the command
/// was run with. In HTTP handlers and application scopes, the binary name is `app`.
///
/// ```
/// # let app = laravel::Application::configure().replace_env(laravel::config::Env::default()).create();
/// # laravel::testing::__run(app.scope(async || {
/// let definition = laravel::console::commands();
/// assert!(definition.find_subcommand("route:list").is_some());
/// # }));
/// ```
///
/// # Panics
///
/// Panics outside a request, a command, or [`Application::scope`].
#[track_caller]
#[must_use]
pub fn commands() -> clap::Command {
    let context = Context::expect("laravel::console::commands()");
    let mut definition = context
        .local::<Running>()
        .definition
        .get()
        .cloned()
        .unwrap_or_else(|| context.part::<Commands>().definition());
    definition.build();

    definition
}

/// The command a context runs: its console definition, with the binary name it was run with, and
/// its span.
#[derive(Default)]
struct Running {
    definition: OnceLock<clap::Command>,
    span: OnceLock<tracing::Span>,
}

/// The span of the command `context` runs, or a disabled span when it runs none or the command is
/// long-running.
pub fn command_span(context: &Context) -> tracing::Span {
    context
        .local::<Running>()
        .span
        .get()
        .cloned()
        .unwrap_or_else(tracing::Span::none)
}

fn record(context: &Context, root: &clap::Command, matches: &clap::ArgMatches) {
    let config = context.config();
    if let Some(monitoring) = &config.cloud.error_monitoring
        && let Some(name) = matches.subcommand_name()
    {
        let line = arguments::command_line(root, matches, &monitoring.redact_command_input_fields);
        let execution = Execution::command(config, name.to_owned(), line);
        let _ = context.local::<cloud::Running>().0.set(Arc::new(execution));
    }
}

/// What a command function or a command struct's `handle` method may return.
///
/// `()` and `Ok(())` exit with status `0`, and a `u8` exits with that status. The error type must
/// be [`laravel::Error`](crate::Error), which `?` converts other errors into, so a command that
/// returns another `Result` doesn't compile:
///
/// ```compile_fail
/// use laravel::console::clap;
/// #[derive(clap::Parser)]
/// struct Invalid;
/// #[laravel::console::command]
/// impl Invalid {
///     async fn handle(self) -> std::io::Result<()> { Ok(()) }
/// }
/// ```
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not a command result",
    label = "return `()`, `u8`, `laravel::Result<()>` or `laravel::Result<u8>`",
    note = "`?` converts other errors into `laravel::Error`"
)]
pub trait CommandResult: sealed::Result {
    /// Normalize a handler's return value into a numeric exit status.
    #[doc(hidden)]
    fn __into_result(self) -> Result<u8>;
}

impl CommandResult for () {
    fn __into_result(self) -> Result<u8> {
        Ok(0)
    }
}

impl CommandResult for u8 {
    fn __into_result(self) -> Result<u8> {
        Ok(self)
    }
}

impl CommandResult for Result<()> {
    fn __into_result(self) -> Result<u8> {
        self.map(|()| 0)
    }
}

impl CommandResult for Result<u8> {
    fn __into_result(self) -> Result<u8> {
        self
    }
}

mod sealed {
    pub trait Result {}
    impl Result for () {}
    impl Result for u8 {}
    impl Result for crate::Result<()> {}
    impl Result for crate::Result<u8> {}
}

type Run = for<'a> fn(&'a str, clap::ArgMatches, &'a mut Console) -> BoxFuture<'a, Result<u8>>;

async fn run_command<C: Command>(name: &str, matches: clap::ArgMatches, console: &mut Console) -> Result<u8> {
    let command = C::from_arg_matches(&matches)?;
    let Some(isolation) = C::ISOLATION.filter(|settings| settings.by_default || matches.contains_id("isolated")) else {
        return handle(name, command, console).await;
    };

    let mut key = format!("framework/command:{}:{name}", name.len());
    if let Some(id) = command.isolatable_id() {
        key.push(':');
        key.push_str(&id);
    }
    let lock = crate::cache::lock(&key, command.isolated_for())?;
    if let Some(code) = lock.get(|| handle(name, command, console)).await? {
        return Ok(code);
    }

    console.line(format!("The [{name}] command is already running."));
    Ok(matches
        .get_one::<u8>("isolated")
        .copied()
        .unwrap_or(isolation.exit_code))
}

async fn handle<C: Command>(name: &str, command: C, console: &mut Console) -> Result<u8> {
    // Tests run commands with a captured console, and run ticks themselves...
    if C::TICKS && !console.is_captured() {
        let context = Context::expect("console command execution");
        crate::task::ticks::start(&context, crate::foundation::Host::Command(name.to_owned()));
    }

    command.handle(console).await
}

struct Registered {
    definition: clap::Command,
    long_running: bool,
    run: Run,
}

/// The commands that service providers and the application register.
///
/// Registration runs after the configuration is final and before services boot. Registering a
/// command under a name that's already taken replaces the earlier command.
#[derive(Default)]
pub struct Commands {
    registered: IndexMap<String, Registered>,
    discovered_crates: HashSet<String>,
    conflicts: Vec<String>,
}

impl std::fmt::Debug for Commands {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.registered.keys()).finish()
    }
}

impl Commands {
    /// Register a command by type, replacing any command with the same name.
    ///
    /// ```
    /// use laravel::console::{Commands, clap};
    ///
    /// /// Display an inspiring quote.
    /// #[derive(clap::Parser)]
    /// #[command(name = "inspire")]
    /// struct Inspire;
    ///
    /// #[laravel::console::command]
    /// impl Inspire {
    ///     async fn handle(self) {}
    /// }
    ///
    /// let mut commands = Commands::default();
    /// commands.add::<Inspire>();
    /// ```
    pub fn add<C: Command>(&mut self) -> &mut Self {
        let mut definition = C::command();
        if C::ISOLATION.is_some() {
            definition = definition.arg(
                clap::Arg::new("isolated")
                    .long("isolated")
                    .help("Do not run the command if another instance of the command is already running")
                    .value_name("CODE")
                    .num_args(0..=1)
                    .require_equals(true)
                    .value_parser(clap::value_parser!(u8)),
            );
        }
        self.registered.insert(
            definition.get_name().to_owned(),
            Registered {
                definition,
                long_running: C::LONG_RUNNING,
                run: |name, matches, console| Box::pin(run_command::<C>(name, matches, console)),
            },
        );

        self
    }

    /// Register every command function that [`macro@command`] marks in a crate.
    ///
    /// Discovery finds only command functions, so register command structs with
    /// [`add`](Self::add). Applications discover the `app` crate automatically, before their
    /// `with_commands` callbacks run, so the callbacks can still replace or add commands. A package
    /// discovers its own crate with [`Registrar::discover`](crate::container::Registrar::discover).
    ///
    /// Discovering a crate twice does nothing. If two command functions in one crate share a
    /// name, the application fails to start.
    ///
    /// ```
    /// use laravel::console::Commands;
    ///
    /// let mut commands = Commands::default();
    /// commands.discover(env!("CARGO_CRATE_NAME"));
    /// ```
    pub fn discover(&mut self, crate_name: &str) -> &mut Self {
        if !self.discovered_crates.insert(crate_name.to_owned()) {
            return self;
        }

        let mut commands: Vec<_> = inventory::iter::<__Registration>
            .into_iter()
            .filter(|command| command.crate_name == crate_name)
            .collect();
        commands.sort_unstable_by_key(|command| (command.name)());

        let mut names = HashMap::new();
        for command in commands {
            let name = (command.definition)().get_name().to_owned();
            if let Some(previous) = names.insert(name.clone(), (command.name)()) {
                self.conflicts.push(format!(
                    "command `{name}` is registered by both `{previous}` and `{}`",
                    (command.name)()
                ));
            }
            (command.register)(self);
        }

        self
    }

    fn listing(&self, colors: Colors, heading: clap::builder::styling::Style) -> clap::builder::StyledStr {
        let mut commands: Vec<_> = self
            .registered
            .values()
            .map(|command| &command.definition)
            .filter(|command| !command.is_hide_set())
            .collect();
        commands.sort_by_key(|command| (namespace(command.get_name()), command.get_name()));

        let width = commands
            .iter()
            .map(|command| command.get_name().len())
            .max()
            .unwrap_or(0)
            // Line descriptions up with the global options above, whose widest is `-n, --no-interaction`...
            .max("-n, --no-interaction".len());
        let literal = Tone::Accent.clap(colors);
        let mut listing = format!("{heading}Commands:{heading:#}\n");
        let mut previous_namespace = "";

        for command in commands {
            let name = command.get_name();
            let namespace = namespace(name);
            if namespace != previous_namespace {
                let _ = writeln!(listing, "\n{heading} {namespace}{heading:#}");
                previous_namespace = namespace;
            }

            let _ = write!(listing, "  {literal}{name:width$}{literal:#}  ");
            if let Some(about) = command.get_about().or_else(|| command.get_long_about()) {
                let _ = write!(listing, "{}", about.ansi());
            }
            let aliases: Vec<_> = command.get_visible_aliases().collect();
            if !aliases.is_empty() {
                let _ = write!(listing, " [aliases: {}]", aliases.join(", "));
            }
            listing.push('\n');
        }

        listing.into()
    }
}

/// A command's first namespace, such as `cache` for `cache:clear`, or nothing for a bare command.
fn namespace(name: &str) -> &str {
    name.split_once(':').map_or("", |(namespace, _)| namespace)
}

/// What Laravel's own crates validate and execute on [`Commands`].
///
/// The `laravel` crate doesn't export this trait, so applications can't call these methods.
pub trait CommandsInternals {
    /// Build the root `clap::Command` definition for the application's registered commands.
    fn definition(&self) -> clap::Command;

    /// Validate all registered commands for conflicts and invalid clap definitions.
    ///
    /// # Errors
    ///
    /// Returns an error describing the first conflict or invalid command definition.
    fn validate(&self) -> Result<(), String>;

    /// Records the command for error reports when the application fails to boot, so
    /// [`run`](Self::run) never records it.
    fn record(&self, program: OsString, arguments: Vec<OsString>);

    /// Parse `arguments` and execute the matched command.
    ///
    /// # Errors
    ///
    /// Fails when the command returns an error.
    fn run(
        &self,
        program: OsString,
        arguments: Vec<OsString>,
        console: &mut Console,
    ) -> impl Future<Output = Result<u8>> + Send;
}

impl CommandsInternals for Commands {
    fn definition(&self) -> clap::Command {
        let colors = Colors::stdout();
        let heading = clap::builder::styling::Style::new().bold();
        let styles = clap::builder::Styles::styled()
            .header(heading)
            .usage(heading)
            .literal(Tone::Accent.clap(colors))
            .placeholder(Tone::Muted.clap(colors))
            .valid(Tone::Accent.clap(colors))
            .invalid(Tone::Warning.clap(colors))
            .error(Tone::Error.clap(colors));

        clap::Command::new("app")
            .display_name("Laravel for Rust")
            .version(crate::VERSION)
            .styles(styles)
            .help_template(format!(
                "{{name}} {{version}}\n\n{{usage-heading}} {{usage}}\n\n{heading}Options:{heading:#}\n{{options}}{{after-help}}"
            ))
            .after_help(self.listing(colors, heading))
            .disable_help_subcommand(true)
            .subcommand_required(true)
            .args(arguments::global_options())
            .subcommands(self.registered.values().map(|command| command.definition.clone()))
    }

    fn validate(&self) -> Result<(), String> {
        if let Some(conflict) = self.conflicts.first() {
            return Err(conflict.clone());
        }

        let mut names = HashMap::new();

        for command in self.registered.values() {
            arguments::validate_global_options(&command.definition)?;
            let owner = command.definition.get_name();

            for name in std::iter::once(owner).chain(command.definition.get_all_aliases()) {
                if let Some(previous) = names.insert(name, owner) {
                    return Err(format!(
                        "command `{name}` is registered by both `{previous}` and `{owner}`"
                    ));
                }
            }
        }

        // Clap reports an invalid definition by panicking...
        for command in self.registered.values() {
            let name = command.definition.get_name();
            catch_quietly(|| command.definition.clone().debug_assert())
                .map_err(|reason| format!("command `{name}` is invalid: {reason}"))?;
        }

        catch_quietly(|| self.definition().debug_assert())
    }

    fn record(&self, program: OsString, arguments: Vec<OsString>) {
        let mut root = arguments::with_local_verbosity(self.definition());
        if let Ok(matches) = root.try_get_matches_from_mut(std::iter::once(program).chain(arguments)) {
            record(&Context::expect("console command execution"), &root, &matches);
        }
    }

    async fn run(&self, program: OsString, arguments: Vec<OsString>, console: &mut Console) -> Result<u8> {
        let definition = self.definition();
        let mut root = arguments::with_local_verbosity(definition.clone());
        let input: Vec<_> = std::iter::once(program).chain(arguments).collect();
        let parsed = root.try_get_matches_from_mut(&input).and_then(|matches| {
            if matches.get_flag("quiet") && verbosity::verbose_count(&matches) > 0 {
                Err(arguments::quiet_with_verbose(&root))
            } else {
                Ok(matches)
            }
        });
        let bin_name = root.get_bin_name().unwrap_or("app");
        let mut matches = match parsed {
            Ok(matches) => matches,
            Err(error) => {
                return Ok(arguments::render_parse_error(
                    error,
                    &definition,
                    bin_name,
                    &input,
                    console,
                ));
            }
        };

        console.set_verbosity(Verbosity::from_matches(&matches));

        if matches.get_flag("no-interaction") {
            console.disable_interaction();
        }

        let context = Context::expect("console command execution");
        record(&context, &root, &matches);

        let (name, matches) = matches.remove_subcommand().expect("a subcommand is required");
        let registered = &self.registered[&name];
        let mut definition = definition.bin_name(bin_name);
        definition.build();

        let running = context.local::<Running>();
        let _ = running.definition.set(definition);

        if !registered.long_running {
            let span = tracing::info_span!(
                target: crate::foundation::telemetry::COMMAND_TARGET,
                "command",
                command = %name,
                otel.name = %name,
                sentry.name = %name,
                sentry.op = "console.command",
                otel.status_code = tracing::field::Empty,
                process.exit.code = tracing::field::Empty,
            );
            crate::foundation::telemetry::continue_from_env(&span);
            let _ = running.span.set(span);
        }

        signals::SignalScope::new(console)
            .run((registered.run)(&name, matches, console))
            .instrument(command_span(&context))
            .await?
    }
}

/// A function that runs a command line in the current command's application, as the application's
/// binary would, and returns the exit status.
///
/// The scheduler runs each task's command through it, because the crate that builds the
/// application depends on the console, not the other way around.
#[derive(Clone)]
pub struct Invoke(pub Arc<InvokeFn>);

type InvokeFn = dyn for<'a> Fn(Vec<OsString>, &'a mut Console) -> BoxFuture<'a, u8> + Send + Sync;

impl std::fmt::Debug for Invoke {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Invoke")
    }
}

/// The running command's [`Invoke`], which the application sets before it runs a command.
#[derive(Debug, Default)]
pub struct Invoker(pub std::sync::OnceLock<Invoke>);

impl Invoke {
    /// The current command's application.
    ///
    /// # Panics
    ///
    /// Panics outside a console command.
    #[must_use]
    #[track_caller]
    pub fn current() -> Self {
        Context::expect("running a command from a command")
            .local::<Invoker>()
            .0
            .get()
            .cloned()
            .expect("the application sets how a command runs another before it runs one")
    }
}
