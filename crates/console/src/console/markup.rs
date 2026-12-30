use std::fmt::Write;

use super::color::{Code, Colors, palette};

/// Escape literal text for interpolation into [`Console::markup`](super::Console::markup).
///
/// Escapes backslashes and `<`, and removes terminal escape sequences and control characters
/// other than newlines and tabs, so untrusted text can't add styling.
///
/// ```no_run
/// # fn example(console: &mut laravel::console::Console, name: &str) {
/// use laravel::console::escape_markup;
///
/// console.markup(format!("<fg=sky-400>Hello, {}.</>", escape_markup(name)));
/// # }
/// ```
#[must_use]
pub fn escape_markup(text: impl AsRef<str>) -> String {
    let mut escaped = String::new();
    for character in clean(text.as_ref()).chars() {
        if matches!(character, '\\' | '<') {
            escaped.push('\\');
        }
        escaped.push(character);
    }
    escaped
}

#[derive(Clone, Copy)]
enum Color {
    Ansi(u8),
    Rgb([u8; 3]),
}

#[derive(Clone, Copy, Default)]
struct Style {
    foreground: Option<Color>,
    background: Option<Color>,
    /// The `options` attribute's SGR codes, each as the bit `1 << code`.
    options: u16,
}

pub(crate) fn render(text: &str, colors: Colors) -> String {
    let text = clean(text);
    let mut remaining = text.as_str();
    let mut output = String::new();
    let mut literal = String::new();
    let mut style = Style::default();
    let mut stack: Vec<Option<Style>> = Vec::new();

    while !remaining.is_empty() {
        if let Some(escaped) = remaining.strip_prefix('\\')
            && let Some(character @ ('\\' | '<')) = escaped.chars().next()
        {
            literal.push(character);
            remaining = &escaped[character.len_utf8()..];
            continue;
        }

        if remaining.starts_with('<') {
            let Some(end) = remaining.find('>') else {
                literal.push_str(remaining);
                break;
            };
            let tag = &remaining[1..end];
            style.write(&mut output, &literal, colors);
            literal.clear();

            if tag == "/" {
                match stack.pop().flatten() {
                    Some(outer) => style = outer,
                    None => literal.push_str("</>"),
                }
            } else if let Some(inner) = style.with_tag(tag) {
                stack.push(Some(style));
                style = inner;
            } else {
                stack.push(None);
                literal.push_str(&remaining[..=end]);
            }
            remaining = &remaining[end + 1..];
        } else {
            let Some(character) = remaining.chars().next() else {
                break;
            };
            literal.push(character);
            remaining = &remaining[character.len_utf8()..];
        }
    }
    style.write(&mut output, &literal, colors);
    output
}

pub fn clean(text: &str) -> String {
    console::strip_ansi_codes(text)
        .chars()
        .filter(|character| !character.is_control() || matches!(character, '\n' | '\t'))
        .collect()
}

impl Style {
    fn with_tag(mut self, tag: &str) -> Option<Self> {
        let mut seen = 0;
        for attribute in tag.split(';') {
            let (key, value) = attribute.split_once('=')?;
            let field = match key {
                "fg" => {
                    self.foreground = Some(Color::parse(value)?);
                    1
                }
                "bg" => {
                    self.background = Some(Color::parse(value)?);
                    2
                }
                "options" => {
                    for option in value.split(',') {
                        let code = match option {
                            "bold" => 1,
                            "underscore" => 4,
                            "blink" => 5,
                            "reverse" => 7,
                            "conceal" => 8,
                            _ => return None,
                        };
                        self.options |= 1 << code;
                    }
                    4
                }
                _ => return None,
            };
            if seen & field != 0 {
                return None;
            }
            seen |= field;
        }
        Some(self)
    }

    fn write(self, output: &mut String, text: &str, colors: Colors) {
        if text.is_empty() {
            return;
        }
        if matches!(colors, Colors::Plain)
            || (self.foreground.is_none() && self.background.is_none() && self.options == 0)
        {
            output.push_str(text);
            return;
        }

        for (color, background) in [(self.foreground, false), (self.background, true)] {
            if let Some(color) = color {
                output.push_str(&color.code(colors).sgr(background));
            }
        }
        for code in 1..=8 {
            if self.options & (1 << code) != 0 {
                let _ = write!(output, "\x1b[{code}m");
            }
        }
        output.push_str(text);
        output.push_str("\x1b[0m");
    }
}

impl Color {
    fn parse(value: &str) -> Option<Self> {
        let named = match value {
            "black" => Some(0),
            "red" => Some(1),
            "green" => Some(2),
            "yellow" => Some(3),
            "blue" => Some(4),
            "magenta" => Some(5),
            "cyan" => Some(6),
            "white" => Some(7),
            "gray" => Some(8),
            "bright-red" => Some(9),
            "bright-green" => Some(10),
            "bright-yellow" => Some(11),
            "bright-blue" => Some(12),
            "bright-magenta" => Some(13),
            "bright-cyan" => Some(14),
            "bright-white" => Some(15),
            _ => None,
        };
        if let Some(index) = named {
            return Some(Self::Ansi(index));
        }
        if let Some(hex) = value.strip_prefix('#') {
            let rgb = match hex.len() {
                3 => {
                    let mut rgb = [0; 3];
                    for (channel, byte) in rgb.iter_mut().zip(hex.bytes()) {
                        *channel = (byte as char).to_digit(16)? as u8 * 17;
                    }
                    rgb
                }
                6 => hex::decode(hex).ok()?.try_into().ok()?,
                _ => return None,
            };
            return Some(Self::Rgb(rgb));
        }
        palette::rgb(value).map(Self::Rgb)
    }

    fn code(self, colors: Colors) -> Code {
        match self {
            Self::Ansi(index) => Code::Ansi(index),
            Self::Rgb(rgb) => Code::rgb(rgb, colors),
        }
    }
}
