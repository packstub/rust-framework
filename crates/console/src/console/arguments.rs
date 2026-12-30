//! The console's global options, and the clap code that parses them across subcommands, stops
//! commands from redefining them, and renders parse errors and help.

use std::ffi::OsString;

use clap::error::{ContextKind, ContextValue};
use clap::parser::ValueSource;

use super::{Console, ConsoleInternals as _, Verbosity};
use crate::errors::cloud::redact;

/// The global options every command accepts, as long and short names.
const GLOBAL_OPTIONS: [(&str, char); 3] = [("no-interaction", 'n'), ("quiet", 'q'), ("verbose", 'v')];

/// Where the global options sit in help: after a command's own options, as `-q`, `-v`, `-n`, and
/// then clap's generated `-h`, which sorts at 999.
const QUIET_ORDER: usize = 996;
const VERBOSE_ORDER: usize = 997;
const NO_INTERACTION_ORDER: usize = 998;

/// The global options' definitions, shown after a command's own options.
pub(super) fn global_options() -> [clap::Arg; 3] {
    [
        clap::Arg::new("no-interaction")
            .long("no-interaction")
            .short('n')
            .global(true)
            .display_order(NO_INTERACTION_ORDER)
            .help("Use prompt defaults without asking questions")
            .action(clap::ArgAction::SetTrue),
        clap::Arg::new("quiet")
            .long("quiet")
            .short('q')
            .global(true)
            .display_order(QUIET_ORDER)
            .conflicts_with("verbose")
            .help("Show errors only")
            .action(clap::ArgAction::SetTrue),
        verbose_option(),
    ]
}

pub(super) fn render_parse_error(
    mut error: clap::Error,
    definition: &clap::Command,
    bin_name: &str,
    arguments: &[OsString],
    console: &mut Console,
) -> u8 {
    let code = error.exit_code() as u8;
    let mut built = definition.clone().bin_name(bin_name);
    built.build();
    let command = invoked(&mut built, arguments);

    if error.use_stderr() {
        // Clap's usage lists only the arguments parsed so far, and a derived command's arguments as one required group...
        if error.get(ContextKind::Usage).is_some() {
            error.insert(ContextKind::Usage, ContextValue::StyledStr(command.render_usage()));
        }
        console.argument_error(&error);

        return code;
    }

    let mut parser = without_display_actions(with_local_verbosity(definition.clone())).ignore_errors(true);
    if let Ok(matches) = parser.try_get_matches_from_mut(arguments) {
        console.set_verbosity(Verbosity::from_matches(&matches));

        if error.kind() == clap::error::ErrorKind::DisplayHelp {
            let help = if matches.subcommand().is_some() {
                command.render_long_help()
            } else {
                command.render_help()
            };
            console.help(&help);

            return code;
        }
    }

    console.help(&error.render());

    code
}

/// `-q` before a command and `-v` after it, or the reverse, which clap's per-command conflict check misses.
pub(super) fn quiet_with_verbose(root: &clap::Command) -> clap::Error {
    let mut error = clap::Error::new(clap::error::ErrorKind::ArgumentConflict).with_cmd(root);
    error.insert(ContextKind::InvalidArg, ContextValue::String("--quiet".to_owned()));
    error.insert(ContextKind::PriorArg, ContextValue::String("--verbose".to_owned()));
    error.insert(
        ContextKind::Usage,
        ContextValue::StyledStr(clap::builder::StyledStr::new()),
    );
    error
}

/// The command the arguments run: the deepest subcommand they name.
fn invoked<'a>(mut command: &'a mut clap::Command, arguments: &[OsString]) -> &'a mut clap::Command {
    for argument in arguments.iter().skip(1) {
        let Some(name) = argument.to_str() else {
            continue;
        };
        if command.find_subcommand(name).is_some() {
            command = command
                .find_subcommand_mut(name)
                .expect("the subcommand was just found");
        }
    }
    command
}

pub(super) fn validate_global_options(command: &clap::Command) -> Result<(), String> {
    for argument in command.get_arguments() {
        if is_reserved_option(argument) {
            return Err(format!(
                "command `{}` defines argument `{}`, which conflicts with the console's reserved quiet, verbose, or no-interaction options; remove it and use `Console::verbosity()` or `Console::is_interactive()` instead",
                command.get_name(),
                argument.get_id(),
            ));
        }
    }

    for child in command.get_subcommands() {
        validate_global_options(child)?;
    }

    Ok(())
}

fn is_global_long(name: &str) -> bool {
    GLOBAL_OPTIONS.iter().any(|(long, _)| *long == name)
}

fn is_global_short(flag: char) -> bool {
    GLOBAL_OPTIONS.iter().any(|(_, short)| *short == flag)
}

fn is_reserved_option(argument: &clap::Arg) -> bool {
    is_global_long(argument.get_id().as_str())
        || argument.get_long().is_some_and(is_global_long)
        || argument.get_short().is_some_and(is_global_short)
        || argument.get_all_aliases().into_iter().flatten().any(is_global_long)
        || argument
            .get_all_short_aliases()
            .into_iter()
            .flatten()
            .any(is_global_short)
}

pub(super) fn with_local_verbosity(mut command: clap::Command) -> clap::Command {
    // Local counters sum `-v` across subcommands, where a global counter would keep only the last count...
    command = if command.get_arguments().any(|arg| arg.get_id() == "verbose") {
        command.mut_arg("verbose", |arg| arg.global(false))
    } else {
        command.arg(verbose_option().global(false))
    };

    command.mut_subcommands(with_local_verbosity)
}

fn without_display_actions(mut command: clap::Command) -> clap::Command {
    if !command.is_disable_help_flag_set() && !command.get_arguments().any(|arg| arg.get_id() == "help") {
        command = command.arg(
            clap::Arg::new("help")
                .long("help")
                .short('h')
                .action(clap::ArgAction::SetTrue),
        );
    }

    if !command.is_disable_version_flag_set()
        && (command.get_version().is_some() || command.get_long_version().is_some())
        && !command.get_arguments().any(|arg| arg.get_id() == "version")
    {
        command = command.arg(
            clap::Arg::new("version")
                .long("version")
                .short('V')
                .action(clap::ArgAction::SetTrue),
        );
    }

    command = command.disable_help_flag(true).disable_version_flag(true);

    let display: Vec<_> = command
        .get_arguments()
        .filter(|arg| {
            matches!(
                arg.get_action(),
                clap::ArgAction::Help
                    | clap::ArgAction::HelpShort
                    | clap::ArgAction::HelpLong
                    | clap::ArgAction::Version
            )
        })
        .map(|arg| arg.get_id().clone())
        .collect();
    for id in display {
        command = command.mut_arg(id, |arg| arg.action(clap::ArgAction::SetTrue));
    }

    command.mut_subcommands(without_display_actions)
}

fn verbose_option() -> clap::Arg {
    clap::Arg::new("verbose")
        .long("verbose")
        .short('v')
        .global(true)
        .display_order(VERBOSE_ORDER)
        .help("Increase output detail (-v, -vv, -vvv)")
        .action(clap::ArgAction::Count)
}

/// The command line, rebuilt from what clap parsed rather than redacted in place, so it can't disagree
/// with clap about which argument a value belongs to.
pub(super) fn command_line(definition: &clap::Command, matches: &clap::ArgMatches, redacts: &[String]) -> String {
    let mut line = vec![definition.get_bin_name().unwrap_or("app").to_owned()];
    let mut level = Some((definition, matches));

    while let Some((command, matches)) = level {
        let subcommand = matches.subcommand();
        let mut words = Vec::new();
        for argument in command.get_arguments() {
            let id = argument.get_id().as_str();
            // Clap copies a global option to the subcommand's matches, which show it instead...
            if matches.value_source(id) != Some(ValueSource::CommandLine)
                || (argument.is_global_set() && subcommand.is_some())
            {
                continue;
            }
            words.extend(words_of(argument, matches, is_redacted(argument, redacts)));
        }
        words.sort_by_key(|(index, _)| *index);
        line.extend(words.into_iter().map(|(_, word)| word));

        // An external subcommand has no definition to redact its arguments by, so only its name shows...
        level = subcommand.and_then(|(name, matches)| {
            line.push(quote(name));
            Some((command.find_subcommand(name)?, matches))
        });
    }

    line.join(" ")
}

/// Each word comes with its position on the command line.
fn words_of(argument: &clap::Arg, matches: &clap::ArgMatches, redacted: bool) -> Vec<(usize, String)> {
    let id = argument.get_id().as_str();
    let mut indices = matches.indices_of(id).into_iter().flatten();
    let mut index = || indices.next().unwrap_or(usize::MAX);
    let flag = match (argument.get_long(), argument.get_short()) {
        (Some(long), _) => format!("--{long}"),
        (None, Some(short)) => format!("-{short}"),
        (None, None) => String::new(),
    };

    if !argument.get_action().takes_values() {
        let times = match argument.get_action() {
            clap::ArgAction::Count => matches.get_count(id).into(),
            _ => 1,
        };
        return vec![(index(), vec![flag; times].join(" "))];
    }

    let mut words = Vec::new();
    for values in matches.get_raw_occurrences(id).into_iter().flatten() {
        let mut values = values.peekable();
        if values.peek().is_none() {
            words.push((index(), flag.clone()));
        }
        for value in values {
            let value = value.to_string_lossy();
            let value = if redacted { redact(&value) } else { quote(&value) };
            let word = if flag.is_empty() {
                value
            } else {
                format!("{flag}={value}")
            };
            words.push((index(), word));
        }
    }

    words
}

fn quote(word: &str) -> String {
    shlex::try_quote(word).map_or_else(|_| word.to_owned(), std::borrow::Cow::into_owned)
}

/// Either spelling matches, since the `api_token` field is the `--api-token` option.
fn is_redacted(argument: &clap::Arg, redacts: &[String]) -> bool {
    let normalize = |name: &str| name.replace('-', "_").to_ascii_lowercase();
    let names: Vec<_> = std::iter::once(argument.get_id().as_str())
        .chain(argument.get_long())
        .chain(argument.get_all_aliases().into_iter().flatten())
        .map(normalize)
        .collect();

    redacts.iter().any(|redact| names.contains(&normalize(redact)))
}

pub fn is_global_option(argument: &std::ffi::OsStr) -> bool {
    let Some(argument) = argument.to_str() else {
        return false;
    };

    if let Some(long) = argument.strip_prefix("--") {
        return is_global_long(long);
    }
    argument
        .strip_prefix('-')
        .is_some_and(|flags| !flags.is_empty() && flags.chars().all(is_global_short))
}

/// A parse error as console error text, with Laravel's headline and without clap's tips.
pub(super) fn parser_error(error: &clap::Error) -> String {
    let message = error.to_string();
    let mut paragraphs = message.strip_prefix("error: ").unwrap_or(&message).split("\n\n");
    let original = paragraphs.next().unwrap_or_default();
    let normalized = parser_message(error);
    let headline = normalized.as_deref().unwrap_or(original);
    let paragraphs = paragraphs.skip_while(|paragraph| {
        normalized.is_some() && !paragraph.starts_with("Usage:") && !paragraph.starts_with("For more information,")
    });
    std::iter::once(headline.to_owned())
        .chain(paragraphs.map(|paragraph| paragraph.replace("'--help'", "`--help`")))
        .filter(|paragraph| !paragraph.trim_start().starts_with("tip:"))
        .collect::<Vec<_>>()
        .join("\n\n")
        .trim_end()
        .to_owned()
}

fn parser_message(error: &clap::Error) -> Option<String> {
    use clap::error::{ContextKind as Context, ContextValue as Value, ErrorKind as Kind};

    let string = |kind| match error.get(kind) {
        Some(Value::String(value)) => Some(value.as_str()),
        _ => None,
    };
    // Name arguments without their value placeholder: `--queue`, not `--queue <QUEUE>`...
    let argument = |kind| string(kind).map(placeholderless);
    let number = |kind| match error.get(kind) {
        Some(Value::Number(value)) => Some(value),
        _ => None,
    };
    let choices = |kind, label: &str| match error.get(kind) {
        Some(Value::Strings(values)) if !values.is_empty() => format!("\n{label}: {}", values.join(", ")),
        _ => String::new(),
    };

    Some(match error.kind() {
        Kind::InvalidSubcommand => format!("unknown command `{}`", string(Context::InvalidSubcommand)?),
        Kind::UnknownArgument => format!("unexpected argument `{}`", string(Context::InvalidArg)?),
        Kind::MissingRequiredArgument => {
            let Some(Value::Strings(arguments)) = error.get(Context::InvalidArg) else {
                return None;
            };
            match arguments.as_slice() {
                [argument] => format!("missing required argument `{}`", placeholderless(argument)),
                arguments => format!(
                    "missing required arguments:\n  {}",
                    arguments
                        .iter()
                        .map(|argument| placeholderless(argument))
                        .collect::<Vec<_>>()
                        .join("\n  ")
                ),
            }
        }
        Kind::MissingSubcommand => format!(
            "command `{}` requires a subcommand{}",
            string(Context::InvalidSubcommand)?,
            choices(Context::ValidSubcommand, "Available commands"),
        ),
        Kind::NoEquals => format!(
            "argument `{}` requires a value using `=`",
            argument(Context::InvalidArg)?
        ),
        Kind::InvalidValue | Kind::ValueValidation => {
            let argument = argument(Context::InvalidArg)?;
            let value = string(Context::InvalidValue)?;
            let mut message = if value.is_empty() && error.kind() == Kind::InvalidValue {
                format!("argument `{argument}` requires a value")
            } else {
                format!("invalid value `{value}` for `{argument}`")
            };
            message.push_str(&choices(Context::ValidValue, "Valid values"));
            if error.kind() == Kind::ValueValidation
                && let Some(source) = std::error::Error::source(error)
            {
                message.push('\n');
                message.push_str(&validation(source));
            }
            message
        }
        Kind::TooManyValues => format!(
            "unexpected value `{}` for `{}`; no more values were expected",
            string(Context::InvalidValue)?,
            argument(Context::InvalidArg)?,
        ),
        Kind::TooFewValues | Kind::WrongNumberOfValues => {
            let (expected, minimum) = if error.kind() == Kind::TooFewValues {
                (number(Context::MinValues)?, "at least ")
            } else {
                (number(Context::ExpectedNumValues)?, "")
            };
            let unit = if *expected == 1 { "value" } else { "values" };
            format!(
                "argument `{}` requires {minimum}{expected} {unit}; received {}",
                argument(Context::InvalidArg)?,
                number(Context::ActualNumValues)?,
            )
        }
        Kind::ArgumentConflict => {
            let subject = if let Some(argument) = argument(Context::InvalidArg) {
                format!("argument `{argument}`")
            } else {
                format!("command `{}`", string(Context::InvalidSubcommand)?)
            };
            match error.get(Context::PriorArg)? {
                Value::String(prior) if Some(prior.as_str()) == string(Context::InvalidArg) => {
                    format!("{subject} can't be used multiple times")
                }
                Value::String(prior) => format!("{subject} can't be used with `{}`", placeholderless(prior)),
                Value::Strings(prior) => format!("{subject} can't be used with:\n  {}", prior.join("\n  ")),
                Value::None => format!("{subject} can't be used with the other specified arguments"),
                _ => return None,
            }
        }
        Kind::InvalidUtf8 => "an argument contains invalid UTF-8".to_owned(),
        _ => return None,
    })
}

/// Explain clap's built-in number parsers in console terms; keep custom validators' text as written.
fn validation(source: &(dyn std::error::Error + 'static)) -> String {
    if source.is::<std::num::ParseIntError>() {
        return "expected a whole number".to_owned();
    }
    let message = source.to_string();
    if let Some((_, range)) = message.split_once(" is not in ")
        && let Some((low, high)) = range.split_once("..=")
    {
        return format!("expected a number from {low} to {high}");
    }
    message
}

fn placeholderless(argument: &str) -> String {
    match argument.strip_prefix('-') {
        Some(_) => argument
            .split([' ', '='])
            .next()
            .unwrap_or(argument)
            .trim_end_matches("...")
            .to_owned(),
        None => format!("<{}>", argument.trim_matches(['[', ']', '<', '>', '.'])),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_command_line_shows_what_was_given_and_redacts_values_by_any_name() {
        #[expect(dead_code, reason = "only the definitions matter")]
        #[derive(clap::Parser)]
        #[command(name = "app")]
        struct App {
            #[command(subcommand)]
            command: Commands,
        }
        #[expect(dead_code, reason = "only the definitions matter")]
        #[derive(clap::Subcommand)]
        enum Commands {
            #[command(name = "keys")]
            Keys {
                #[arg(short = 'k', long = "api-key", visible_alias = "credential")]
                api_key: Vec<String>,
                #[arg(short)]
                owner: Option<String>,
                #[arg(long, num_args = 0..=1, require_equals = true)]
                force: Option<Option<String>>,
                #[arg(long, default_value = "s3")]
                disk: String,
                #[command(subcommand)]
                action: Option<Action>,
            },
        }
        #[expect(dead_code, reason = "only the definitions matter")]
        #[derive(clap::Subcommand)]
        enum Action {
            Set {
                secret: Vec<String>,
            },
            #[command(external_subcommand)]
            Other(Vec<String>),
        }

        let line = |input: &str, redacts: &[&str]| {
            let command = <App as clap::CommandFactory>::command().args(global_options());
            let mut root = with_local_verbosity(command);
            let matches = root.try_get_matches_from_mut(input.split(' ')).unwrap();
            command_line(
                &root,
                &matches,
                &redacts.iter().map(ToString::to_string).collect::<Vec<_>>(),
            )
        };

        for (input, redacts, expected) in [
            ("app keys", &[][..], "app keys"),
            (
                "app keys -k abc -o Ann --api-key defg",
                &[],
                "app keys --api-key=abc -o=Ann --api-key=defg",
            ),
            ("app -n keys -vv", &[], "app keys --no-interaction --verbose --verbose"),
            ("app keys --force", &[], "app keys --force"),
            ("app keys --force=x --disk s3", &[], "app keys --force=x --disk=s3"),
            ("app keys -k abc", &["api_key"], "app keys --api-key=[3 bytes redacted]"),
            ("app keys -k abc", &["API-KEY"], "app keys --api-key=[3 bytes redacted]"),
            (
                "app keys --credential a",
                &["credential"],
                "app keys --api-key=[1 byte redacted]",
            ),
            ("app keys -k abc", &["key"], "app keys --api-key=abc"),
            (
                "app keys set abc defg",
                &["secret"],
                "app keys set [3 bytes redacted] [4 bytes redacted]",
            ),
            ("app keys rotate --secret=abc", &["secret"], "app keys rotate"),
        ] {
            assert_eq!(line(input, redacts), expected, "{input} {redacts:?}");
        }
    }
}
