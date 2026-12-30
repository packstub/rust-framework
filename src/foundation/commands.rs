use std::path::Path;

use comfy_table::Cell;

use super::{Application, ServiceProvider};
use crate::ErrorContext as _;
use crate::config::dotenv;
use crate::console::markup::clean;
use crate::console::theme::Tone;
use crate::console::{Console, ConsoleInternals as _, Verbosity, clap};
use crate::container::Registrar;
use crate::crypt::Encrypter;
use crate::event::DispatcherInternals as _;
use crate::routing::RouteInfo;

pub(super) struct ConsoleServiceProvider;

impl ServiceProvider for ConsoleServiceProvider {
    fn register(&self, app: &mut Registrar) {
        app.instance(super::Inspiring::default());

        let commands = app.commands();
        commands.add::<Serve>();
        commands.add::<RouteList>();
        commands.add::<EventList>();
        commands.add::<KeyGenerate>();
        commands.add::<List>();
        commands.add::<Help>();
        crate::schedule::commands::register(commands);
        crate::queue::commands::register(commands);
        crate::workflow::commands::register(commands);
        #[cfg(feature = "reverb")]
        laravel_reverb::reverb::register(commands);
        #[cfg(feature = "database")]
        crate::db::register_commands(commands);
        #[cfg(feature = "database")]
        crate::db::register_seed_command(commands);
        #[cfg(feature = "database")]
        crate::auth::tokens::register_commands(commands);
    }
}

/// Serve the application.
#[derive(clap::Parser)]
#[command(name = "serve")]
struct Serve {
    /// The address to listen on, instead of the server configuration's.
    #[arg(long, value_name = "ADDRESS")]
    host: Option<String>,
    /// The port to listen on, instead of the server configuration's.
    #[arg(long, value_name = "PORT")]
    port: Option<u16>,
}

#[crate::console::command(long_running)]
impl Serve {
    async fn handle(self, app: &Application, console: &mut Console) -> crate::Result<u8> {
        if console.is_captured() {
            console.error("the `serve` command requires the application's binary; use HTTP requests to test the application in-process");
            return Ok(1);
        }

        let host = self.host.unwrap_or_else(|| app.config().server.host.clone());
        let port = self.port.unwrap_or_else(|| app.config().server.port);

        #[cfg(not(target_arch = "wasm32"))]
        {
            use crate::ErrorContext as _;

            app.clone()
                .serve_with_output((host.as_str(), port), console)
                .await
                .with_context(|| format!("failed to serve on `{host}:{port}`"))?;

            Ok(0)
        }
        // On Cloudflare Workers the Worker's fetch handler serves the router.
        #[cfg(target_arch = "wasm32")]
        {
            let _ = (app, host, port);
            console.error("the `serve` command can't run on Cloudflare Workers; the Worker serves the application");
            Ok(1)
        }
    }
}

/// List registered routes.
#[derive(clap::Parser)]
#[command(name = "route:list")]
struct RouteList {
    /// Print the routes as JSON.
    #[arg(long)]
    json: bool,
    /// Only include handlers containing this text.
    #[arg(long, value_name = "TEXT")]
    handler: Option<String>,
    /// Only include URIs containing this text.
    #[arg(long, value_name = "TEXT")]
    path: Option<String>,
    /// Only include routes that answer this method.
    #[arg(long, value_name = "METHOD")]
    method: Option<String>,
    /// Show each route's middleware under its handler, as `-v` does.
    #[arg(long)]
    middleware: bool,
}

#[crate::console::command]
impl RouteList {
    async fn handle(self, app: &Application, console: &mut Console) -> crate::Result<()> {
        let routes: Vec<&RouteInfo> = app
            .routes()
            .iter()
            .filter(|route| {
                self.handler
                    .as_ref()
                    .is_none_or(|handler| route.handler.contains(handler.as_str()))
            })
            .filter(|route| self.path.as_ref().is_none_or(|path| route.uri.contains(path.as_str())))
            .filter(|route| {
                self.method.as_ref().is_none_or(|method| {
                    route.methods.iter().any(|candidate| {
                        candidate.eq_ignore_ascii_case("ANY") || candidate.eq_ignore_ascii_case(method)
                    })
                })
            })
            .collect();

        if self.json {
            console.line(serde_json::to_string(&routes)?);
            return Ok(());
        }

        if routes.is_empty() {
            console.info("No routes found.");
            return Ok(());
        }

        let (headers, rows) = route_rows(&routes, self.middleware || console.is_verbose(), console);
        console.listing(headers, rows);

        Ok(())
    }
}

/// List the application's events and their listeners.
#[derive(clap::Parser)]
#[command(name = "event:list")]
struct EventList {
    /// Only include events whose name contains this text.
    #[arg(long, value_name = "TEXT")]
    event: Option<String>,
    /// Print the listeners as JSON.
    #[arg(long)]
    json: bool,
}

#[crate::console::command]
impl EventList {
    async fn handle(
        self,
        events: crate::container::Inject<crate::event::Dispatcher>,
        console: &mut Console,
    ) -> crate::Result<()> {
        let listeners: Vec<_> = events
            .listing()
            .into_iter()
            .filter(|listed| {
                self.event
                    .as_ref()
                    .is_none_or(|text| listed.event.contains(text.as_str()))
            })
            .collect();

        if self.json {
            let listeners: Vec<_> = listeners
                .iter()
                .map(|listed| {
                    serde_json::json!({
                        "event": listed.event,
                        "listener": listed.listener,
                        "at_dispatch": listed.at_dispatch,
                        "queued": listed.queued,
                    })
                })
                .collect();
            console.line(serde_json::to_string(&listeners)?);
            return Ok(());
        }

        if listeners.is_empty() {
            console.info("No listeners found.");
            return Ok(());
        }

        let full_paths = console.verbosity() >= Verbosity::VeryVerbose;
        let event_names: Vec<_> = listeners.iter().map(|listed| listed.event).collect();
        let names: Vec<_> = listeners.iter().map(|listed| listed.listener).collect();
        let mut previous = None;
        let rows: Vec<_> = listeners
            .iter()
            .map(|listed| {
                let event = if previous == Some(listed.event) {
                    String::new()
                } else if full_paths {
                    listed.event.to_owned()
                } else {
                    event_label(listed.event, &event_names)
                };
                previous = Some(listed.event);
                let mut listener = if full_paths {
                    listed.listener.to_owned()
                } else {
                    handler_label(listed.listener, &names)
                };
                match (listed.at_dispatch, listed.queued) {
                    (true, true) => listener.push_str(" (at dispatch, queued)"),
                    (true, false) => listener.push_str(" (at dispatch)"),
                    (false, true) => listener.push_str(" (queued)"),
                    (false, false) => {}
                }
                vec![Cell::new(event), Cell::new(listener)]
            })
            .collect();
        console.listing(vec!["Event", "Listener"], rows);

        Ok(())
    }
}

/// Generate an application key.
#[derive(clap::Parser)]
#[command(name = "key:generate")]
struct KeyGenerate {
    /// Print the key without changing `.env`.
    #[arg(long)]
    show: bool,
    /// Replace an existing key, making previously encrypted data unreadable.
    #[arg(long)]
    force: bool,
}

#[crate::console::command]
impl KeyGenerate {
    async fn handle(self, console: &mut Console) -> crate::Result<u8> {
        let key = Encrypter::generate_key(crate::config().app.cipher);
        if self.show {
            console.line(key);
            return Ok(0);
        }

        let path = Path::new(".env");
        let contents = read_env_file(path, Path::new(".env.example")).context("failed to read `.env`")?;
        let contents = match with_key(&contents, &key, self.force) {
            Ok(contents) => contents,
            Err(error) => {
                console.error(clean(&error));
                return Ok(1);
            }
        };

        std::fs::write(path, contents).context("failed to write `.env`")?;
        console.success("Application key set.");

        Ok(0)
    }
}

/// List the available commands.
#[derive(clap::Parser)]
#[command(name = "list")]
struct List;

#[crate::console::command]
impl List {
    async fn handle(self, console: &mut Console) -> crate::Result<()> {
        let mut definition = crate::console::commands();
        console.help(&definition.render_help());
        Ok(())
    }
}

/// Display help for a command.
#[derive(clap::Parser)]
#[command(name = "help")]
struct Help {
    /// The command to describe; omit it to list all commands.
    command: Option<String>,
}

#[crate::console::command]
impl Help {
    async fn handle(self, console: &mut Console) -> crate::Result<u8> {
        let mut definition = crate::console::commands();
        let Some(name) = self.command else {
            console.help(&definition.render_help());
            return Ok(0);
        };

        if let Some(command) = definition.find_subcommand_mut(&name) {
            console.help(&command.render_long_help());
            Ok(0)
        } else {
            let error = clap::Error::raw(
                clap::error::ErrorKind::InvalidSubcommand,
                format!("unknown command `{name}`"),
            )
            .format(&mut definition);
            console.argument_error(&error);
            Ok(2)
        }
    }
}

/// The `.env` file's contents, or the example file's when there's no `.env`
/// yet, so a fresh checkout starts from the example's settings.
///
/// Only missing files fall back. Other read failures must not discard the
/// real file's secrets or the example's settings.
fn read_env_file(path: &Path, example: &Path) -> std::io::Result<String> {
    match std::fs::read_to_string(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => match std::fs::read_to_string(example) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
            result => result,
        },
        result => result,
    }
}

fn with_key(contents: &str, key: &str, force: bool) -> Result<String, String> {
    let vars = dotenv::parse(contents).map_err(|error| format!("failed to read `.env`: {error}"))?;

    if dotenv::value(&vars, "APP_KEY").is_some_and(|current| !current.is_empty()) && !force {
        return Err(
            "an application key is already set; pass `--force` to replace it, which signs out every visitor and makes existing encrypted data unreadable unless the old key is in `APP_PREVIOUS_KEYS`"
                .to_owned(),
        );
    }

    let line = format!("APP_KEY={key}");
    let contents = contents.strip_prefix('\u{feff}').unwrap_or(contents);
    let contents = if contents.lines().any(|existing| dotenv::assigns(existing, "APP_KEY")) {
        contents
            .lines()
            .map(|existing| {
                if dotenv::assigns(existing, "APP_KEY") {
                    line.as_str()
                } else {
                    existing
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
            + "\n"
    } else {
        format!("{line}\n{contents}")
    };

    match dotenv::parse(&contents) {
        Ok(vars) if dotenv::value(&vars, "APP_KEY") == Some(key) => Ok(contents),
        _ => Err("failed to set the key: write `APP_KEY=` on a line of its own in `.env`, and try again".to_owned()),
    }
}

fn route_rows(routes: &[&RouteInfo], with_middleware: bool, console: &Console) -> (Vec<&'static str>, Vec<Vec<Cell>>) {
    let domains = routes.iter().any(|route| route.domain.is_some());
    let full_paths = console.verbosity() >= Verbosity::VeryVerbose;
    let handlers: Vec<_> = routes.iter().map(|route| route.handler.as_str()).collect();
    let accent = Tone::Accent.table(console.stdout_colors());
    let mut headers = vec!["Method"];
    if domains {
        headers.push("Domain");
    }
    headers.extend(["URI", "Handler"]);

    let rows = routes
        .iter()
        .map(|route| {
            let mut handler = if full_paths {
                route.handler.clone()
            } else {
                handler_label(&route.handler, &handlers)
            };
            if with_middleware {
                for middleware in &route.middleware {
                    handler.push_str("\n⇂ ");
                    handler.push_str(if full_paths {
                        middleware
                    } else {
                        middleware
                            .split('<')
                            .next()
                            .unwrap_or(middleware)
                            .rsplit("::")
                            .next()
                            .unwrap_or(middleware)
                    });
                }
            }
            let mut row = vec![Cell::new(route.methods.join("|")).fg(accent)];
            if domains {
                row.push(Cell::new(route.domain.as_deref().unwrap_or_default()));
            }
            row.extend([Cell::new(&route.uri), Cell::new(handler)]);
            row
        })
        .collect();

    (headers, rows)
}

fn handler_label(handler: &str, handlers: &[&str]) -> String {
    if handler.contains("{{closure}}") {
        return "Closure".to_owned();
    }

    for depth in 2..=handler.split("::").count() {
        let label = handler_suffix(handler, depth);
        if !handlers
            .iter()
            .any(|other| *other != handler && handler_suffix(other, depth) == label)
        {
            return label;
        }
    }

    handler.to_owned()
}

/// A type's name shortened for display, keeping non-`app` crate prefixes and widening colliding
/// paths until each event in `events` is distinct, as `OrderPlaced` for
/// `app::events::OrderPlaced` and `laravel::Created<User>` for
/// `laravel::model::Created<app::models::User>`.
fn event_label(event: &str, events: &[&str]) -> String {
    for depth in 1..=max_path_segments(event) {
        let label = type_suffix(event, depth);
        if !events
            .iter()
            .any(|other| *other != event && type_suffix(other, depth) == label)
        {
            return label;
        }
    }

    event.to_owned()
}

fn max_path_segments(name: &str) -> usize {
    let mut max = 1;
    let mut path = String::new();
    for character in name.chars() {
        if character.is_alphanumeric() || character == '_' || character == ':' {
            path.push(character);
        } else {
            max = max.max(path.split("::").count());
            path.clear();
        }
    }
    max.max(path.split("::").count())
}

fn type_suffix(name: &str, depth: usize) -> String {
    let mut label = String::with_capacity(name.len());
    let mut path = String::new();
    for character in name.chars() {
        if character.is_alphanumeric() || character == '_' || character == ':' {
            path.push(character);
        } else {
            if !path.is_empty() {
                label.push_str(&handler_suffix(&path, depth));
                path.clear();
            }
            label.push(character);
        }
    }
    if !path.is_empty() {
        label.push_str(&handler_suffix(&path, depth));
    }
    label
}

fn handler_suffix(handler: &str, depth: usize) -> String {
    let parts: Vec<_> = handler.split("::").collect();
    let start = parts.len().saturating_sub(depth);
    if start == 0 {
        return handler.to_owned();
    }
    let suffix = parts[start..].join("::");
    if parts[0] == "app" {
        suffix
    } else {
        format!("{}::{suffix}", parts[0])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_are_set_where_theyre_assigned() {
        let contents = with_key("APP_NAME=Laravel\nAPP_KEY=\nAPP_ENV=local\n", "base64:new", false).unwrap();

        assert_eq!(contents, "APP_NAME=Laravel\nAPP_KEY=base64:new\nAPP_ENV=local\n");
    }

    #[test]
    fn keys_are_added_when_missing() {
        assert_eq!(
            with_key("APP_NAME=Laravel\n", "base64:new", false).unwrap(),
            "APP_KEY=base64:new\nAPP_NAME=Laravel\n"
        );
    }

    #[rstest::rstest]
    #[case::plain("APP_KEY=base64:old\n")]
    #[case::exported("export APP_KEY=base64:old\n")]
    #[case::spaced("  APP_KEY = base64:old\n")]
    #[case::quoted("APP_KEY=\"base64:old\"\n")]
    #[case::after_a_byte_order_mark("\u{feff}APP_KEY=base64:old\n")]
    #[case::after_an_empty_one("APP_KEY=base64:old\nAPP_KEY=\n")]
    fn existing_keys_are_only_replaced_by_force(#[case] contents: &str) {
        assert!(with_key(contents, "base64:new", false).is_err());

        let replaced = with_key(contents, "base64:new", true).unwrap();
        let vars = dotenv::parse(&replaced).unwrap();
        assert_eq!(dotenv::value(&vars, "APP_KEY"), Some("base64:new"));
        assert!(!replaced.contains("old"), "{replaced}");
    }

    #[test]
    fn invalid_env_files_are_left_alone() {
        assert!(with_key("APP NAME=Laravel\n", "base64:new", true).is_err());
    }

    #[test]
    fn a_missing_env_file_starts_from_the_example() {
        let directory = tempfile::tempdir().unwrap();
        let (env, example) = (directory.path().join(".env"), directory.path().join(".env.example"));
        assert_eq!(read_env_file(&env, &example).unwrap(), "");

        std::fs::write(&example, "APP_NAME=Laravel\n").unwrap();
        assert_eq!(read_env_file(&env, &example).unwrap(), "APP_NAME=Laravel\n");
    }

    #[test]
    fn env_and_example_files_that_cant_be_read_are_errors() {
        for (env, example) in [
            (Some(&b"DB_PASSWORD=secret\n# caf\xe9\n"[..]), &b"APP_KEY=\n"[..]),
            (None, &b"APP_KEY=\n# caf\xe9\n"[..]),
        ] {
            let directory = tempfile::tempdir().unwrap();
            if let Some(env) = env {
                std::fs::write(directory.path().join(".env"), env).unwrap();
            }
            std::fs::write(directory.path().join(".env.example"), example).unwrap();

            let result = read_env_file(&directory.path().join(".env"), &directory.path().join(".env.example"));

            assert!(result.is_err(), "{env:?}");
        }
    }

    #[test]
    fn event_labels_strip_app_keep_packages_and_disambiguate_collisions() {
        let events = [
            "app::events::OrderPlaced",
            "stripe::events::InvoicePaid",
            "laravel::model::Created<app::models::User>",
            "app::billing::RefundIssued",
            "app::shipping::RefundIssued",
            "laravel::model::Updated<app::billing::Account>",
            "laravel::model::Updated<app::shipping::Account>",
        ];
        assert_eq!(event_label(events[0], &events), "OrderPlaced");
        assert_eq!(event_label(events[1], &events), "stripe::InvoicePaid");
        assert_eq!(event_label(events[2], &events), "laravel::Created<User>");
        assert_eq!(event_label(events[3], &events), "billing::RefundIssued");
        assert_eq!(event_label(events[4], &events), "shipping::RefundIssued");
        assert_eq!(
            event_label(events[5], &events),
            "laravel::model::Updated<billing::Account>"
        );
        assert_eq!(
            event_label(events[6], &events),
            "laravel::model::Updated<shipping::Account>"
        );
    }
}
