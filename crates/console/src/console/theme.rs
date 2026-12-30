//! The console's palette. Messages, prompts, progress, help, listings, and request logs take their
//! colors from these Tailwind shades.

use std::fmt::{Display, Write};

use cliclack::ThemeState;

use super::color::{Code, Colors};

/// A role in console output. Each role has one Tailwind shade.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    /// Neutral status, such as `●` messages and 3xx statuses.
    Info,
    /// Completed work, such as `◆` and `◇` markers, `Ran`, and 2xx statuses.
    Success,
    /// Warnings, retries, and 4xx statuses.
    Warning,
    /// Failures and 5xx statuses.
    Error,
    /// Names the reader acts on, such as command names, options, HTTP methods, and the active
    /// prompt.
    Accent,
    /// Supporting detail, such as headers, durations, hints, and answered prompts.
    Muted,
}

impl Tone {
    pub(crate) const fn shade(self) -> &'static str {
        match self {
            Self::Info => "blue-400",
            Self::Success => "emerald-400",
            Self::Warning => "amber-400",
            Self::Error => "rose-400",
            Self::Accent => "sky-300",
            Self::Muted => "zinc-500",
        }
    }

    /// The nearest of the 16 ANSI colors, for terminals without 256 colors.
    const fn ansi(self) -> u8 {
        match self {
            Self::Info => 4,
            Self::Success => 2,
            Self::Warning => 3,
            Self::Error => 1,
            Self::Accent => 6,
            Self::Muted => 8,
        }
    }

    fn code(self, colors: Colors) -> Code {
        match colors {
            Colors::Plain | Colors::Ansi => Code::Ansi(self.ansi()),
            colors => Code::shade(self.shade(), colors),
        }
    }

    /// `text` in this tone, or `text` unchanged when `colors` is plain.
    pub fn paint(self, text: impl Display, colors: Colors) -> String {
        if matches!(colors, Colors::Plain) {
            return text.to_string();
        }
        format!("{}{text}\x1b[0m", self.code(colors).sgr(false))
    }

    /// This tone as a `console` style, for prompts and progress. Without it, the `console` crate
    /// would decide from stdout whether to color text, but prompts and progress write to stderr.
    pub(crate) fn style(self, colors: Colors) -> console::Style {
        let style = console::Style::new().force_styling(colors != Colors::Plain);
        match self.code(colors) {
            Code::Rgb([red, green, blue]) => style.true_color(red, green, blue),
            Code::Indexed(index) | Code::Ansi(index) => style.color256(index),
        }
    }

    /// This tone as a clap style, for help and usage.
    pub(crate) fn clap(self, colors: Colors) -> clap::builder::styling::Style {
        use clap::builder::styling::{Ansi256Color, Color, RgbColor, Style};

        let color = match self.code(colors) {
            Code::Rgb([red, green, blue]) => Color::Rgb(RgbColor(red, green, blue)),
            Code::Indexed(index) | Code::Ansi(index) => Color::Ansi256(Ansi256Color(index)),
        };
        Style::new().fg_color(Some(color))
    }

    /// This tone as a table cell color, for listings.
    pub fn table(self, colors: Colors) -> comfy_table::Color {
        match self.code(colors) {
            Code::Rgb([r, g, b]) => comfy_table::Color::Rgb { r, g, b },
            Code::Indexed(index) | Code::Ansi(index) => comfy_table::Color::AnsiValue(index),
        }
    }
}

/// A console message's kind, which picks its marker and tone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Status {
    Info,
    Success,
    Step,
    Warning,
    Error,
}

impl Status {
    const fn marker(self) -> &'static str {
        match self {
            Self::Info => "●",
            Self::Success => "◆",
            Self::Step => "◇",
            Self::Warning => "▲",
            Self::Error => "■",
        }
    }

    const fn tone(self) -> Tone {
        match self {
            Self::Info => Tone::Info,
            Self::Success | Self::Step => Tone::Success,
            Self::Warning => Tone::Warning,
            Self::Error => Tone::Error,
        }
    }

    /// This status's marker, in its tone.
    pub(crate) fn paint(self, colors: Colors) -> String {
        self.tone().paint(self.marker(), colors)
    }
}

/// An application type's name for display, without its `app::` prefix, in the way that
/// `route:list` shortens handler names.
pub fn type_label(name: &str) -> &str {
    name.strip_prefix("app::").unwrap_or(name)
}

/// How long something took, as `12.3ms` or `1.25s`, and from a minute up as its two largest whole
/// units without a zero second unit, as `1m 5s`, `3m`, `2h 15m`, or `4d 6h`.
pub fn elapsed(duration: std::time::Duration) -> String {
    // Compare after rounding, so 999.96ms doesn't show as `1000.0ms` or 59.996s as `60.00s`...
    let milliseconds = (duration.as_secs_f64() * 10_000.0).round() / 10.0;
    if milliseconds < 1000.0 {
        return format!("{milliseconds:.1}ms");
    }
    let fractional_seconds = (duration.as_secs_f64() * 100.0).round() / 100.0;
    if fractional_seconds < 60.0 {
        return format!("{fractional_seconds:.2}s");
    }

    let seconds = duration.as_secs().max(60);
    let units = [
        (seconds / 86_400, "d"),
        (seconds / 3_600 % 24, "h"),
        (seconds / 60 % 60, "m"),
        (seconds % 60, "s"),
    ];
    let largest = units
        .iter()
        .position(|(count, _)| *count > 0)
        .expect("the duration is at least a minute");
    let (count, unit) = units[largest];
    match units[largest + 1] {
        (0, _) => format!("{count}{unit}"),
        (next, next_unit) => format!("{count}{unit} {next}{next_unit}"),
    }
}

/// The prompt and progress presentation, installed once for terminal consoles.
///
/// Questions start with `›`, which is sky while active, zinc once answered, amber while invalid,
/// and rose when cancelled. Answers and choices are indented two spaces, without rails, so prompts line up
/// with message continuations. Finished progress uses the message markers.
pub(crate) struct ConsoleTheme;

pub(crate) fn install() {
    static INSTALLED: std::sync::Once = std::sync::Once::new();
    INSTALLED.call_once(|| cliclack::set_theme(ConsoleTheme));
}

fn style(tone: Tone) -> console::Style {
    tone.style(Colors::stderr())
}

/// Uncolored text that keeps attributes such as dim and reverse while stderr shows colors.
/// `console::Style::new()` follows stdout instead, which loses them when only stdout is redirected.
pub(crate) fn plain() -> console::Style {
    console::Style::new().force_styling(Colors::stderr() != Colors::Plain)
}

/// An `indicatif` template style suffix, such as `.#7dd3fc`, or nothing for plain output.
fn template_style(tone: Tone) -> String {
    match Colors::stderr() {
        Colors::Plain => String::new(),
        colors => match tone.code(colors) {
            Code::Rgb([red, green, blue]) => format!(".#{red:02x}{green:02x}{blue:02x}"),
            Code::Indexed(index) | Code::Ansi(index) => format!(".{index}"),
        },
    }
}

/// Escape braces so indicatif prints the text as written instead of reading template fields.
pub(super) fn template_literal(text: &str) -> String {
    text.replace('{', "{{").replace('}', "}}")
}

fn indented(text: &str, style: &console::Style) -> String {
    let mut text = text.to_owned();
    if text.ends_with('\n') {
        text.push('\n');
    }
    text.lines().fold(String::new(), |mut output, line| {
        let _ = writeln!(output, "  {}", style.apply_to(line));
        output
    })
}

impl ConsoleTheme {
    fn marker(tone: Tone, marker: &str) -> String {
        style(tone).apply_to(marker).to_string()
    }

    fn status(status: Status) -> String {
        Self::marker(status.tone(), status.marker())
    }
}

impl cliclack::Theme for ConsoleTheme {
    fn bar_color(&self, state: &ThemeState) -> console::Style {
        style(match state {
            ThemeState::Active => Tone::Accent,
            ThemeState::Submit => Tone::Muted,
            ThemeState::Error(_) => Tone::Warning,
            ThemeState::Cancel => Tone::Error,
        })
    }

    fn state_symbol(&self, state: &ThemeState) -> String {
        self.bar_color(state).apply_to("›").to_string()
    }

    fn radio_symbol(&self, state: &ThemeState, selected: bool) -> String {
        match state {
            ThemeState::Active | ThemeState::Error(_) if selected => Self::marker(Tone::Accent, "●"),
            ThemeState::Active | ThemeState::Error(_) => Self::marker(Tone::Muted, "○"),
            _ => String::new(),
        }
    }

    fn checkbox_symbol(&self, state: &ThemeState, selected: bool, active: bool) -> String {
        match state {
            ThemeState::Active | ThemeState::Error(_) => match (selected, active) {
                (true, _) => Self::marker(Tone::Accent, "◼"),
                (false, true) => Self::marker(Tone::Accent, "◻"),
                (false, false) => Self::marker(Tone::Muted, "◻"),
            },
            _ => String::new(),
        }
    }

    fn warning_symbol(&self) -> String {
        Self::status(Status::Warning)
    }

    fn error_symbol(&self) -> String {
        Self::status(Status::Error)
    }

    fn active_symbol(&self) -> String {
        Self::status(Status::Success)
    }

    fn format_header(&self, state: &ThemeState, prompt: &str) -> String {
        self.format_log_with_spacing(prompt, &self.state_symbol(state), false)
    }

    fn format_footer_with_message(&self, state: &ThemeState, message: &str) -> String {
        match state {
            ThemeState::Active if !message.is_empty() => {
                format!("  {}\n", style(Tone::Muted).apply_to(message))
            }
            ThemeState::Error(error) if !error.is_empty() => {
                format!("  {} {error}\n", self.warning_symbol())
            }
            _ => String::new(),
        }
    }

    fn format_scroll_indicator(&self, _state: &ThemeState, has_above: bool, has_below: bool) -> String {
        if !has_above && !has_below {
            return String::new();
        }
        let arrow = |arrow, more| style(if more { Tone::Accent } else { Tone::Muted }).apply_to(arrow);
        format!("{}{}", arrow("↑", has_above), arrow("↓", has_below))
    }

    fn checkbox_style(&self, state: &ThemeState, selected: bool, active: bool) -> console::Style {
        match state {
            ThemeState::Cancel if selected => plain().dim().strikethrough(),
            ThemeState::Submit if selected => plain().dim(),
            _ if !active => plain().dim(),
            _ => plain(),
        }
    }

    fn input_style(&self, state: &ThemeState) -> console::Style {
        match state {
            ThemeState::Cancel => plain().dim().strikethrough(),
            ThemeState::Submit => plain().dim(),
            _ => plain(),
        }
    }

    fn placeholder_style(&self, state: &ThemeState) -> console::Style {
        match state {
            ThemeState::Cancel => plain().hidden(),
            _ => plain().dim(),
        }
    }

    fn cursor_with_style(&self, cursor: &cliclack::StringCursor, style: &console::Style) -> String {
        let (left, cursor, right) = cursor.split();
        format!(
            "{}{}{}",
            style.apply_to(left),
            plain().reverse().apply_to(cursor),
            style.apply_to(right)
        )
    }

    fn format_input(&self, state: &ThemeState, cursor: &cliclack::StringCursor) -> String {
        let input_style = self.input_style(state);
        match state {
            ThemeState::Active | ThemeState::Error(_) => {
                indented(&self.cursor_with_style(cursor, &input_style), &console::Style::new())
            }
            _ => indented(&cursor.to_string(), &input_style),
        }
    }

    fn format_placeholder(&self, state: &ThemeState, cursor: &cliclack::StringCursor) -> String {
        let placeholder_style = self.placeholder_style(state);
        match state {
            ThemeState::Active | ThemeState::Error(_) => indented(
                &self.cursor_with_style(cursor, &placeholder_style),
                &console::Style::new(),
            ),
            ThemeState::Cancel => String::new(),
            ThemeState::Submit => indented(&cursor.to_string(), &placeholder_style),
        }
    }

    fn format_select_item(&self, state: &ThemeState, selected: bool, label: &str, hint: &str) -> String {
        match state {
            ThemeState::Cancel | ThemeState::Submit if !selected => String::new(),
            _ => format!("  {}\n", self.radio_item(state, selected, label, hint).trim_end()),
        }
    }

    fn format_multiselect_item(
        &self,
        state: &ThemeState,
        selected: bool,
        active: bool,
        label: &str,
        hint: &str,
    ) -> String {
        match state {
            ThemeState::Cancel | ThemeState::Submit if !selected => String::new(),
            _ => format!(
                "  {}\n",
                self.checkbox_item(state, selected, active, label, hint).trim_end()
            ),
        }
    }

    fn format_autocomplete_item(&self, _state: &ThemeState, active: bool, label: &str) -> String {
        format!("  {}\n", self.simple_item(&ThemeState::Submit, active, label))
    }

    fn format_confirm(&self, state: &ThemeState, confirm: bool) -> String {
        let yes = self.radio_item(state, confirm, "Yes", "");
        let no = self.radio_item(state, !confirm, "No", "");
        let divider = match state {
            ThemeState::Active => style(Tone::Muted).apply_to(" / ").to_string(),
            _ => String::new(),
        };
        format!(
            "  {}\n",
            format!("{}{divider}{}", yes.trim_end(), no.trim_end()).trim_end()
        )
    }

    fn default_progress_template(&self) -> String {
        format!(
            "{{msg}}  {{bar:24{}/{}}}  {{pos}}/{{len}}",
            template_style(Tone::Accent),
            template_style(Tone::Muted).trim_start_matches('.'),
        )
    }

    fn progress_chars(&self) -> String {
        "━━".to_owned()
    }

    fn format_progress_message(&self, text: &str) -> String {
        text.replace('\n', "\n  ")
    }

    fn format_progress_start(&self, template: &str, grouped: bool, _last: bool) -> String {
        let indent = if grouped { "  " } else { "" };
        format!("{indent}{{spinner:{}}} {template}", template_style(Tone::Accent))
    }

    fn format_progress_with_state(&self, message: &str, grouped: bool, last: bool, state: &ThemeState) -> String {
        let marker = match state {
            ThemeState::Active => String::new(),
            ThemeState::Submit => format!("{} ", self.active_symbol()),
            ThemeState::Cancel if !grouped => format!("{} ", self.warning_symbol()),
            ThemeState::Error(_) if !grouped => format!("{} ", self.error_symbol()),
            ThemeState::Cancel | ThemeState::Error(_) => String::new(),
        };
        let indent = if grouped { "  " } else { "" };
        let hanging = if marker.is_empty() { "" } else { "  " };
        let message = message.replace('\n', &format!("\n{indent}{hanging}"));
        // Until its group ends, a finished child is redrawn with this line as its indicatif template...
        let message = match state {
            ThemeState::Active => template_literal(&message),
            _ => message,
        };
        let footer = if grouped && last {
            self.format_footer(state)
        } else {
            String::new()
        };
        let footer = footer.trim_end();
        match (message.is_empty(), footer.is_empty()) {
            (true, _) => footer.to_owned(),
            (false, true) => format!("{indent}{marker}{message}"),
            (false, false) => format!("{indent}{marker}{message}\n{footer}"),
        }
    }

    fn format_log_with_spacing(&self, text: &str, symbol: &str, _spacing: bool) -> String {
        text.lines()
            .enumerate()
            .map(|(index, line)| match index {
                0 => format!("{symbol} {line}\n"),
                _ => format!("  {line}\n"),
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn elapsed_shows_the_two_largest_units_from_a_minute_up() {
        use std::time::Duration;

        for (duration, expected) in [
            (Duration::from_micros(1_500), "1.5ms"),
            (Duration::from_millis(999), "999.0ms"),
            (Duration::from_millis(1_250), "1.25s"),
            (Duration::from_millis(59_990), "59.99s"),
            (Duration::from_micros(999_960), "1.00s"),
            (Duration::from_micros(59_996_000), "1m"),
            (Duration::from_secs(60), "1m"),
            (Duration::from_millis(65_900), "1m 5s"),
            (Duration::from_secs(180), "3m"),
            (Duration::from_secs(3_600 + 59), "1h"),
            (Duration::from_secs(2 * 3_600 + 15 * 60 + 30), "2h 15m"),
            (Duration::from_secs(4 * 86_400 + 6 * 3_600 + 59 * 60), "4d 6h"),
            (Duration::from_secs(3 * 86_400 + 5 * 60), "3d"),
        ] {
            assert_eq!(elapsed(duration), expected, "{duration:?}");
        }
    }

    #[test]
    fn prompt_styles_follow_the_detected_colors_rather_than_stdout() {
        let accent = Tone::Accent.style(Colors::Rgb).apply_to("›").to_string();
        assert_eq!(accent, "\x1b[38;2;116;212;255m›\x1b[0m");

        let plain = Tone::Accent.style(Colors::Plain).apply_to("›").to_string();
        assert_eq!(plain, "›");
    }

    #[test]
    fn a_finished_group_child_keeps_the_braces_in_its_message() {
        use cliclack::{Theme, ThemeState};

        let waiting = ConsoleTheme.format_progress_with_state("Saved {name}.", true, false, &ThemeState::Active);
        assert_eq!(waiting, "  Saved {{name}}.");

        let closed = ConsoleTheme.format_progress_with_state("Saved {name}.", true, false, &ThemeState::Cancel);
        assert_eq!(closed, "  Saved {name}.");
    }

    #[test]
    fn a_finish_message_indents_its_later_lines_under_the_first() {
        use cliclack::{Theme, ThemeState};

        let marked = ConsoleTheme.format_progress_with_state(
            "Deployed.\nhttps://example.com",
            false,
            false,
            &ThemeState::Submit,
        );
        assert!(marked.ends_with(" Deployed.\n  https://example.com"), "{marked:?}");

        let grouped =
            ConsoleTheme.format_progress_with_state("Deployed.\nhttps://example.com", true, false, &ThemeState::Submit);
        assert!(grouped.ends_with(" Deployed.\n    https://example.com"), "{grouped:?}");

        let unmarked =
            ConsoleTheme.format_progress_with_state("Stopped.\nTry again.", true, false, &ThemeState::Cancel);
        assert_eq!(unmarked, "  Stopped.\n  Try again.");
    }
}
