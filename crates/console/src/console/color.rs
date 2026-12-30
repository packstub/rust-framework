//! Terminal color support: what each stream can show, and how a color reaches it.

use std::io::IsTerminal;

pub(super) mod palette;

/// The colors a stream can show. Captured, redirected, `NO_COLOR`, and `TERM=dumb` output is plain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Colors {
    Plain,
    Ansi,
    Indexed,
    Rgb,
}

/// How a terminal receives one color: as 24-bit RGB, a 256-color index, or one of the 16 ANSI colors.
#[derive(Clone, Copy)]
pub(crate) enum Code {
    Rgb([u8; 3]),
    Indexed(u8),
    Ansi(u8),
}

impl Code {
    /// An RGB color as the given color support receives it.
    pub(crate) fn rgb(rgb: [u8; 3], colors: Colors) -> Self {
        match colors {
            Colors::Rgb => Self::Rgb(rgb),
            Colors::Indexed => Self::Indexed(nearest(rgb, 16..=255)),
            Colors::Ansi | Colors::Plain => Self::Ansi(nearest(rgb, 0..=15)),
        }
    }

    /// A Tailwind shade, such as `emerald-400`, as the given color support receives it.
    pub(crate) fn shade(name: &str, colors: Colors) -> Self {
        Self::rgb(palette::rgb(name).expect("the shade is in the palette"), colors)
    }

    /// The escape sequence that selects this color for the text or its background.
    pub(crate) fn sgr(self, background: bool) -> String {
        let layer = if background { 48 } else { 38 };
        match self {
            Self::Rgb([red, green, blue]) => format!("\x1b[{layer};2;{red};{green};{blue}m"),
            Self::Indexed(index) => format!("\x1b[{layer};5;{index}m"),
            Self::Ansi(index) => {
                let code = if index < 8 { 30 + index } else { 90 + index - 8 } + if background { 10 } else { 0 };
                format!("\x1b[{code}m")
            }
        }
    }
}

impl Colors {
    /// The colors the process's stdout supports.
    pub(crate) fn stdout() -> Self {
        Self::detect(&console::Term::stdout(), std::io::stdout().is_terminal())
    }

    /// The colors the process's stderr supports.
    pub(crate) fn stderr() -> Self {
        Self::detect(&console::Term::stderr(), std::io::stderr().is_terminal())
    }

    /// The colors a stream supports. Captured, redirected, `NO_COLOR`, and `TERM=dumb` output is plain.
    pub fn detect(terminal: &console::Term, styled: bool) -> Self {
        if !styled || std::env::var_os("NO_COLOR").is_some_and(|value| !value.is_empty()) {
            return Self::Plain;
        }

        let term = std::env::var_os("TERM");
        if term.as_deref() == Some(std::ffi::OsStr::new("dumb")) {
            Self::Plain
        } else if terminal.features().true_colors_supported() {
            Self::Rgb
        } else if term
            .and_then(|value| value.into_string().ok())
            .is_some_and(|term| term.contains("256color"))
        {
            Self::Indexed
        } else {
            Self::Ansi
        }
    }
}

fn nearest(rgb: [u8; 3], range: std::ops::RangeInclusive<u8>) -> u8 {
    range
        .min_by_key(|index| {
            xterm_rgb(*index)
                .into_iter()
                .zip(rgb)
                .map(|(left, right)| (i32::from(left) - i32::from(right)).pow(2))
                .sum::<i32>()
        })
        .expect("the palette range isn't empty")
}

fn xterm_rgb(index: u8) -> [u8; 3] {
    const ANSI: [[u8; 3]; 16] = [
        [0, 0, 0],
        [128, 0, 0],
        [0, 128, 0],
        [128, 128, 0],
        [0, 0, 128],
        [128, 0, 128],
        [0, 128, 128],
        [192, 192, 192],
        [128, 128, 128],
        [255, 0, 0],
        [0, 255, 0],
        [255, 255, 0],
        [0, 0, 255],
        [255, 0, 255],
        [0, 255, 255],
        [255, 255, 255],
    ];
    match index {
        0..=15 => ANSI[index as usize],
        16..=231 => {
            let index = index - 16;
            let levels = [0, 95, 135, 175, 215, 255];
            [
                levels[(index / 36) as usize],
                levels[(index / 6 % 6) as usize],
                levels[(index % 6) as usize],
            ]
        }
        _ => [8 + (index - 232) * 10; 3],
    }
}
