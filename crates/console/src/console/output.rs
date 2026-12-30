use std::io::{self, IsTerminal, Write};

use comfy_table::{
    Cell, ContentArrangement, Table,
    presets::{NOTHING, UTF8_FULL_CONDENSED},
};

use super::Verbosity;
use super::color::Colors;
use super::prompt::Script;
use super::theme::{Status, Tone};

/// A command's output and interactive input.
///
/// Plain lines, markup, and tables go to stdout. Status messages, verbose diagnostics, prompts,
/// and progress go to stderr, so piping a command's stdout leaves them on the terminal. The
/// console turns off styling for redirected streams, when `NO_COLOR` is set, and in tests. With
/// `-q`, it writes only [`error`](Self::error) messages.
#[derive(Debug)]
pub struct Console {
    output: Output,
    /// A test's scripted prompt answers, on a captured console.
    pub(super) script: Option<Script>,
    #[doc(hidden)]
    pub no_interaction: bool,
    verbosity: Verbosity,
    #[doc(hidden)]
    pub questions: Vec<String>,
    #[doc(hidden)]
    pub signals: super::signals::ScriptedSignals,
    pub(super) traps: super::signals::Callbacks,
    closed: Closed,
    failure: Option<io::Error>,
    /// Whether a prompt was just answered on the terminal, so the next output starts after a blank line.
    pub(super) answered: bool,
}

#[derive(Debug, Default)]
struct Closed {
    stdout: bool,
    stderr: bool,
}

impl Closed {
    const fn contains(&self, stream: Stream) -> bool {
        match stream {
            Stream::Stdout => self.stdout,
            Stream::Stderr => self.stderr,
        }
    }

    const fn insert(&mut self, stream: Stream) {
        match stream {
            Stream::Stdout => self.stdout = true,
            Stream::Stderr => self.stderr = true,
        }
    }
}

#[derive(Debug)]
enum Output {
    Terminal,
    Captured {
        stdout: Vec<u8>,
        stderr: Vec<u8>,
    },
    /// A closed stdout, which the application's tests of a broken pipe write to.
    ClosedStdout {
        stderr: Vec<u8>,
    },
}

#[derive(Debug, thiserror::Error)]
#[error("the console's output was closed")]
pub struct OutputClosed;

impl OutputClosed {
    pub fn is(error: &crate::Error) -> bool {
        error
            .downcast_ref::<io::Error>()
            .and_then(io::Error::get_ref)
            .is_some_and(|inner| inner.is::<Self>())
    }

    fn mark(error: io::Error) -> io::Error {
        match error.kind() {
            io::ErrorKind::BrokenPipe => io::Error::new(io::ErrorKind::BrokenPipe, Self),
            _ => error,
        }
    }
}

#[derive(Clone, Copy)]
enum Stream {
    Stdout,
    Stderr,
}

impl Console {
    fn new(output: Output) -> Self {
        Self {
            output,
            script: None,
            no_interaction: false,
            verbosity: Verbosity::Normal,
            questions: Vec::new(),
            signals: super::signals::ScriptedSignals::default(),
            traps: super::signals::Callbacks::default(),
            closed: Closed::default(),
            failure: None,
            answered: false,
        }
    }
}

/// What Laravel's own crates construct, inspect, and render on a [`Console`].
///
/// The `laravel` crate doesn't export this trait, so applications can't call these methods.
pub trait ConsoleInternals: Sized {
    /// A console writing to the terminal's stdout and stderr.
    fn terminal() -> Self;

    /// A console capturing stdout and stderr in memory, for tests and scheduled commands.
    fn captured() -> Self;

    /// A console whose stdout is closed, for testing broken-pipe handling.
    #[must_use]
    fn with_closed_stdout() -> Self;

    /// Whether this console captures output instead of writing to a terminal.
    fn is_captured(&self) -> bool;

    /// Consume a captured console and return `(stdout, stderr)`.
    fn into_output(self) -> (String, String);

    /// Write formatted clap help text to stdout.
    fn help(&mut self, help: &super::clap::builder::StyledStr);

    /// Render a clap argument parsing error to stderr.
    fn argument_error(&mut self, error: &clap::Error);

    /// Report arguments that parsed but that `command`'s handler rejects together, as a parse
    /// error with the command's usage, and return the parse errors' exit status, 2.
    fn usage_error(&mut self, command: &str, message: impl Into<String>) -> u8;

    /// The color capability of stdout, for help and listings.
    fn stdout_colors(&self) -> Colors;

    /// `text` in the muted tone when stderr shows colors, such as a duration after a message.
    fn muted(&self, text: &str) -> String;

    /// Write a blank line to stderr, which `-q` suppresses as it does a message, such as to set a
    /// message apart from a listing above it.
    fn blank_stderr_line(&mut self);

    /// Render a borderless, padded listing table to stdout.
    fn listing(&mut self, headers: Vec<&str>, rows: impl IntoIterator<Item = Vec<Cell>>);

    /// Script the prompts a command is expected to ask during a test.
    fn expect_prompts(&mut self, expected: Vec<super::prompt::ExpectedPrompt>);

    /// Any scripted prompts that were not asked or did not match.
    fn unmet_prompts(&self) -> Vec<String>;
}

impl ConsoleInternals for Console {
    fn terminal() -> Self {
        super::theme::install();
        Self::new(Output::Terminal)
    }

    fn captured() -> Self {
        Self::new(Output::Captured {
            stdout: Vec::new(),
            stderr: Vec::new(),
        })
    }

    fn with_closed_stdout() -> Self {
        Self::new(Output::ClosedStdout { stderr: Vec::new() })
    }

    fn is_captured(&self) -> bool {
        !matches!(self.output, Output::Terminal)
    }

    fn into_output(self) -> (String, String) {
        match self.output {
            Output::Captured { stdout, stderr } => (
                String::from_utf8_lossy(&stdout).into_owned(),
                String::from_utf8_lossy(&stderr).into_owned(),
            ),
            Output::Terminal => (String::new(), String::new()),
            Output::ClosedStdout { stderr } => (String::new(), String::from_utf8_lossy(&stderr).into_owned()),
        }
    }

    fn help(&mut self, help: &super::clap::builder::StyledStr) {
        let message = if self.stdout_colors() != Colors::Plain {
            help.ansi().to_string()
        } else {
            help.to_string()
        };

        self.line(message.trim_end());
    }

    fn argument_error(&mut self, error: &clap::Error) {
        self.error(super::arguments::parser_error(error));
    }

    fn usage_error(&mut self, command: &str, message: impl Into<String>) -> u8 {
        let mut definition = super::commands();
        let error = clap::Error::raw(clap::error::ErrorKind::ArgumentConflict, message.into());
        let error = match definition.find_subcommand_mut(command) {
            Some(command) => error.format(command),
            None => error.format(&mut definition),
        };
        self.argument_error(&error);

        2
    }

    fn stdout_colors(&self) -> Colors {
        if self.is_captured() {
            Colors::Plain
        } else {
            Colors::stdout()
        }
    }

    fn muted(&self, text: &str) -> String {
        Tone::Muted.paint(text, self.stderr_colors())
    }

    fn blank_stderr_line(&mut self) {
        self.write_line(Stream::Stderr, "", Verbosity::Normal);
    }

    fn listing(&mut self, headers: Vec<&str>, rows: impl IntoIterator<Item = Vec<Cell>>) {
        let muted = Tone::Muted.table(self.stdout_colors());
        let mut table = Table::new();
        table
            .load_preset(NOTHING)
            .force_no_tty()
            .set_header(headers.into_iter().map(|header| Cell::new(header).fg(muted)));
        self.fit_to_terminal(&mut table);
        if self.stdout_colors() != Colors::Plain {
            table.enforce_styling();
        }

        for row in rows {
            table.add_row(row);
        }
        for column in table.column_iter_mut() {
            column.set_padding((0, 2));
        }
        // The first column identifies each row, so narrow terminals wrap the others instead...
        if let Some(column) = table.column_mut(0) {
            column.set_constraint(comfy_table::ColumnConstraint::ContentWidth);
        }

        self.line(table.trim_fmt());
    }

    fn expect_prompts(&mut self, expected: Vec<super::prompt::ExpectedPrompt>) {
        if !expected.is_empty() {
            self.script = Some(Script::new(expected));
        }
    }

    fn unmet_prompts(&self) -> Vec<String> {
        self.script.as_ref().map(Script::unmet).unwrap_or_default()
    }
}

impl Console {
    pub(crate) const fn disable_interaction(&mut self) {
        self.no_interaction = true;
    }

    pub(super) const fn set_verbosity(&mut self, verbosity: Verbosity) {
        self.verbosity = verbosity;
    }

    /// Whether an interactive terminal is available, for drawing a terminal UI of your own.
    ///
    /// Returns `false` in tests, with `--no-interaction`, and when stdin or stderr is redirected.
    /// Tests can still answer the built-in prompts with scripted answers when this method returns
    /// `false`.
    ///
    /// ```no_run
    /// # fn example(console: &mut laravel::console::Console) {
    /// if console.is_interactive() {
    ///     // Draw the live dashboard here...
    /// } else {
    ///     console.warn("Run this command in a terminal to see the live dashboard.");
    /// }
    /// # }
    /// ```
    #[must_use]
    pub fn is_interactive(&self) -> bool {
        !self.is_captured() && !self.no_interaction && io::stdin().is_terminal() && io::stderr().is_terminal()
    }

    /// The output level selected by the global `-q` and `-v` flags.
    ///
    /// ```no_run
    /// # fn example(console: &laravel::console::Console) {
    /// use laravel::console::Verbosity;
    ///
    /// if console.verbosity() == Verbosity::VeryVerbose {
    ///     // This branch runs at -vv, but not at -vvv...
    /// }
    /// # }
    /// ```
    #[must_use]
    pub const fn verbosity(&self) -> Verbosity {
        self.verbosity
    }

    /// Whether `-q` or `--quiet` suppresses all output except errors.
    #[must_use]
    pub fn is_quiet(&self) -> bool {
        self.verbosity == Verbosity::Quiet
    }

    /// Whether verbose details are enabled, with `-v`, `-vv`, or `-vvv`.
    #[must_use]
    pub fn is_verbose(&self) -> bool {
        self.verbosity >= Verbosity::Verbose
    }

    /// Whether very verbose details are enabled, with `-vv` or `-vvv`.
    #[must_use]
    pub fn is_very_verbose(&self) -> bool {
        self.verbosity >= Verbosity::VeryVerbose
    }

    /// Whether debugging details are enabled, with `-vvv` or higher.
    #[must_use]
    pub fn is_debug(&self) -> bool {
        self.verbosity >= Verbosity::Debug
    }

    /// Write a plain diagnostic line to stderr when `-v` or a higher verbosity is set.
    ///
    /// ```no_run
    /// # fn example(console: &mut laravel::console::Console) {
    /// console.verbose("Reading configuration...");
    /// console.very_verbose("Checking each configuration entry...");
    /// console.debug("Configuration loaded from .env");
    /// # }
    /// ```
    pub fn verbose(&mut self, message: impl AsRef<str>) {
        self.write_line(Stream::Stderr, message.as_ref(), Verbosity::Verbose);
    }

    /// Write a plain diagnostic line to stderr when `-vv` or a higher verbosity is set.
    pub fn very_verbose(&mut self, message: impl AsRef<str>) {
        self.write_line(Stream::Stderr, message.as_ref(), Verbosity::VeryVerbose);
    }

    /// Write a plain diagnostic line to stderr when `-vvv` or more is set.
    pub fn debug(&mut self, message: impl AsRef<str>) {
        self.write_line(Stream::Stderr, message.as_ref(), Verbosity::Debug);
    }

    /// Write a line to stdout as given, without adding styling or removing escape sequences.
    ///
    /// `-q` suppresses it. To color a line yourself, you may format it with the `console` crate:
    ///
    /// ```no_run
    /// # fn example(console: &mut laravel::console::Console) {
    /// console.line(console::style("Hello!").cyan().bold().to_string());
    /// # }
    /// ```
    pub fn line(&mut self, message: impl AsRef<str>) {
        self.write_line(Stream::Stdout, message.as_ref(), Verbosity::Normal);
    }

    /// Write inline styled markup to stdout, followed by a newline.
    ///
    /// A tag sets the `fg`, `bg`, and `options` attributes, and `</>` closes it. A nested tag
    /// inherits the outer tag's formatting and restores it when it closes. Colors may be ANSI names,
    /// Tailwind CSS v4.3.3 shades such as `sky-400`, or `#rgb` and `#rrggbb` values. The options are
    /// `bold`, `underscore`, `blink`, `reverse`, and `conceal`. Pass interpolated or untrusted text
    /// through [`escape_markup`](super::escape_markup).
    ///
    /// An unknown or invalid tag appears in the output as written, and so does its matching `</>`.
    /// An unmatched `</>` also appears as written. Styles that are still open at the end of the
    /// message end with it. Write `\<` for a literal `<` and `\\` for a literal `\`. The method
    /// removes raw terminal escape sequences and control characters other than newlines and tabs.
    ///
    /// Captured, redirected, `NO_COLOR`, and `TERM=dumb` output leaves out the recognized tags and
    /// their styling. `-q` suppresses the line, as it does for [`line`](Self::line).
    ///
    /// Tag names and attributes are case-sensitive, but hex colors aren't. A terminal without true
    /// color gets the nearest 256-color or ANSI color. `conceal` hides text only on the screen, so
    /// don't use it to protect secrets.
    ///
    /// ```no_run
    /// # fn example(console: &mut laravel::console::Console) {
    /// console.markup("<fg=sky-400>Hello, Taylor.</>");
    /// console.markup("<fg=black;bg=cyan> Notice </> <fg=emerald-400;options=bold>Ready</>");
    /// # }
    /// ```
    pub fn markup(&mut self, message: impl AsRef<str>) {
        self.line(super::markup::render(message.as_ref(), self.stdout_colors()));
    }

    /// Write a blank line to stdout.
    ///
    /// ```no_run
    /// # fn example(console: &mut laravel::console::Console) {
    /// console.info("Import complete.");
    /// console.new_line();
    /// console.line("Next steps...");
    /// # }
    /// ```
    pub fn new_line(&mut self) {
        self.line("");
    }

    /// Write an informational message to stderr, marked with a blue dot on a terminal.
    ///
    /// Tests and redirected stderr get the message as a plain line. `-q` suppresses it.
    pub fn info(&mut self, message: impl AsRef<str>) {
        self.message(Status::Info, message.as_ref());
    }

    /// Write a success message to stderr, marked with a green solid diamond on a terminal.
    ///
    /// Tests and redirected stderr get the message as a plain line. `-q` suppresses it.
    ///
    /// ```no_run
    /// # fn example(console: &mut laravel::console::Console) {
    /// console.success("Application installed.");
    /// # }
    /// ```
    pub fn success(&mut self, message: impl AsRef<str>) {
        self.message(Status::Success, message.as_ref());
    }

    /// Write a step of a longer task to stderr, marked with a green hollow diamond on a terminal.
    ///
    /// Tests and redirected stderr get the message as a plain line. `-q` suppresses it.
    ///
    /// ```no_run
    /// # fn example(console: &mut laravel::console::Console) {
    /// console.step("Installing dependencies...");
    /// # }
    /// ```
    pub fn step(&mut self, message: impl AsRef<str>) {
        self.message(Status::Step, message.as_ref());
    }

    /// Write a warning to stderr, marked with an amber triangle on a terminal.
    ///
    /// Tests and redirected stderr get the message as a plain line. `-q` suppresses it.
    pub fn warn(&mut self, message: impl AsRef<str>) {
        self.message(Status::Warning, message.as_ref());
    }

    /// Write an error to stderr, marked with a rose square on a terminal, even with `-q`.
    ///
    /// Tests and redirected stderr get the message as a plain line. Writing an error doesn't fail
    /// the command. To fail the command, return an error or a non-zero status.
    pub fn error(&mut self, message: impl AsRef<str>) {
        self.message(Status::Error, message.as_ref());
    }

    /// Write a note to stderr, with the title on one line and the message below it.
    ///
    /// On a terminal, the note has the same marker as [`info`](Self::info).
    ///
    /// Tests and redirected stderr get plain text. `-q` suppresses it.
    ///
    /// ```no_run
    /// # fn example(console: &mut laravel::console::Console) {
    /// console.note("Next steps", "Review your configuration, then run the import.");
    /// # }
    /// ```
    pub fn note(&mut self, title: impl AsRef<str>, message: impl AsRef<str>) {
        self.message(Status::Info, &format!("{}\n{}", title.as_ref(), message.as_ref()));
    }

    /// Return the error of the first write that failed, such as a broken pipe once nothing reads
    /// stdout.
    ///
    /// The output methods don't return errors. After a write to stdout or stderr fails, they skip
    /// later writes to that stream, and the command fails with the write error when it returns. A
    /// command that writes in a long loop may call this method after each write to stop early.
    ///
    /// ```no_run
    /// # fn example(console: &mut laravel::console::Console, rows: Vec<String>) -> std::io::Result<()> {
    /// for row in rows {
    ///     console.line(row);
    ///     console.ensure_written()?;
    /// }
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Fails when a write has failed since the last call. This method returns each failure once.
    /// Unless the command handles the error, the command fails with it.
    pub fn ensure_written(&mut self) -> io::Result<()> {
        self.failure.take().map_or(Ok(()), Err)
    }

    fn message(&mut self, status: Status, message: &str) {
        let minimum = if status == Status::Error {
            Verbosity::Quiet
        } else {
            Verbosity::Normal
        };

        if self.marks_stderr() {
            let marker = status.paint(self.stderr_colors());
            self.write_line(Stream::Stderr, &marked(&marker, message), minimum);
        } else {
            self.write_line(Stream::Stderr, message, minimum);
        }
    }

    /// Whether stderr is a terminal that shows markers. `NO_COLOR` keeps them, uncolored.
    fn marks_stderr(&self) -> bool {
        !self.is_captured() && io::stderr().is_terminal() && std::env::var_os("TERM").is_none_or(|term| term != "dumb")
    }

    /// Wrap a table to the terminal's width. Tests and redirected stdout get the content's full width.
    fn fit_to_terminal(&self, table: &mut Table) {
        if !self.is_captured() && io::stdout().is_terminal() {
            table
                .set_content_arrangement(ContentArrangement::Dynamic)
                .set_width(console::Term::stdout().size().1);
        }
    }

    fn stderr_colors(&self) -> Colors {
        if self.is_captured() {
            Colors::Plain
        } else {
            Colors::stderr()
        }
    }

    /// Whether progress animates on stderr, rather than writing plain start and finish lines.
    pub(super) fn animates_progress(&self) -> bool {
        !self.is_quiet() && !self.no_interaction && self.stderr_colors() != Colors::Plain
    }

    pub(super) fn write_status(&mut self, message: &str) -> io::Result<()> {
        if self.verbosity < Verbosity::Normal {
            return Ok(());
        }

        self.try_write_line(Stream::Stderr, message)
    }

    fn write_line(&mut self, stream: Stream, message: &str, minimum: Verbosity) {
        if self.verbosity < minimum || self.closed.contains(stream) {
            return;
        }

        let result = self.try_write_line(stream, message);
        self.record(stream, result);
    }

    /// Leave a blank line after an answered prompt, before whatever the command shows next.
    pub(super) fn space_after_prompt(&mut self) -> io::Result<()> {
        if std::mem::take(&mut self.answered) {
            writeln!(io::stderr().lock()).map_err(OutputClosed::mark)?;
        }
        Ok(())
    }

    fn try_write_line(&mut self, stream: Stream, message: &str) -> io::Result<()> {
        self.space_after_prompt()?;
        match (&mut self.output, stream) {
            (Output::Terminal, Stream::Stdout) => {
                writeln!(io::stdout().lock(), "{message}").map_err(OutputClosed::mark)
            }
            (Output::Terminal, Stream::Stderr) => {
                writeln!(io::stderr().lock(), "{message}").map_err(OutputClosed::mark)
            }
            (Output::Captured { stdout, .. }, Stream::Stdout) => writeln!(stdout, "{message}"),
            (Output::Captured { stderr, .. }, Stream::Stderr) => writeln!(stderr, "{message}"),
            (Output::ClosedStdout { .. }, Stream::Stdout) => Err(OutputClosed::mark(io::ErrorKind::BrokenPipe.into())),
            (Output::ClosedStdout { stderr }, Stream::Stderr) => writeln!(stderr, "{message}"),
        }
    }

    fn record(&mut self, stream: Stream, result: io::Result<()>) {
        if let Err(error) = result {
            self.closed.insert(stream);
            self.failure.get_or_insert(error);
        }
    }

    /// Write a table with headers and rows to stdout.
    ///
    /// Cells may hold Unicode text and newlines. The header and each row are arrays of the same
    /// length, so a row with the wrong number of cells doesn't compile. On a terminal, the table
    /// wraps to the terminal's width. Tests and redirected stdout get the full width of the
    /// content. `-q` suppresses the table.
    ///
    /// ```no_run
    /// # fn example(console: &mut laravel::console::Console) {
    /// console.table(["Name", "Status"], [["Taylor", "Active"], ["Jess", "Pending"]]);
    /// # }
    /// ```
    ///
    /// Rows with fewer or more cells than the header do not compile:
    ///
    /// ```compile_fail
    /// # fn example(console: &mut laravel::console::Console) {
    /// console.table(["Name", "Status"], [["Taylor"]]);
    /// # }
    /// ```
    ///
    /// ```compile_fail
    /// # fn example(console: &mut laravel::console::Console) {
    /// console.table(["Name", "Status"], [["Taylor", "Active", "Extra"]]);
    /// # }
    /// ```
    pub fn table<H, R, C, const N: usize>(&mut self, headers: [H; N], rows: R)
    where
        H: AsRef<str>,
        R: IntoIterator<Item = [C; N]>,
        C: AsRef<str>,
    {
        let mut table = Table::new();
        table
            .load_preset(UTF8_FULL_CONDENSED)
            .set_header(headers.map(|cell| cell.as_ref().to_owned()));
        self.fit_to_terminal(&mut table);

        for row in rows {
            table.add_row(row.map(|cell| cell.as_ref().to_owned()));
        }

        self.line(table.to_string());
    }
}

fn marked(marker: &str, message: &str) -> String {
    let mut lines = message.lines();
    let mut marked = marker.to_owned();
    if let Some(first) = lines.next().filter(|line| !line.is_empty()) {
        marked.push(' ');
        marked.push_str(first);
    }
    for line in lines {
        marked.push('\n');
        if !line.is_empty() {
            marked.push_str("  ");
            marked.push_str(line);
        }
    }
    marked
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marked_messages_indent_continuations_and_keep_blank_lines_bare() {
        assert_eq!(marked("●", "Done."), "● Done.");
        assert_eq!(marked("●", "First\n\nThird"), "● First\n\n  Third");
        assert_eq!(marked("●", ""), "●");
        assert_eq!(marked("●", "\nSecond"), "●\n  Second");
    }

    #[test]
    fn a_closed_stdout_fails_once_and_leaves_stderr_writable() {
        let mut console = Console::with_closed_stdout();

        console.line("first");
        console.line("second");
        console.warn("Skipped a row.");

        let error = console.ensure_written().unwrap_err();
        assert!(
            error.get_ref().is_some_and(|inner| inner.is::<OutputClosed>()),
            "{error:?}"
        );
        assert!(console.ensure_written().is_ok());
        assert_eq!(console.into_output(), (String::new(), "Skipped a row.\n".to_owned()));
    }
}
