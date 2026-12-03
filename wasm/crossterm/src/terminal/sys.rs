//! This module provides platform related functions.

#[cfg(unix)]
#[cfg(feature = "events")]
pub use self::unix::supports_keyboard_enhancement;
#[cfg(unix)]
pub(crate) use self::unix::{
    disable_raw_mode, enable_raw_mode, is_raw_mode_enabled, size, window_size,
};
#[cfg(windows)]
#[cfg(feature = "events")]
pub use self::windows::supports_keyboard_enhancement;
#[cfg(all(windows, test))]
pub(crate) use self::windows::temp_screen_buffer;
#[cfg(windows)]
pub(crate) use self::windows::{
    clear, disable_raw_mode, enable_raw_mode, is_raw_mode_enabled, scroll_down, scroll_up,
    set_size, set_window_title, size, window_size,
};

#[cfg(windows)]
mod windows;

#[cfg(unix)]
pub mod file_descriptor;
#[cfg(unix)]
mod unix;

// wasm32 (Cloudflare Workers) has no terminal: report one that is never there.
#[cfg(not(any(unix, windows)))]
mod none {
    use std::io;

    fn no_terminal<T>() -> io::Result<T> {
        Err(io::Error::new(io::ErrorKind::Unsupported, "no terminal on this platform"))
    }

    pub(crate) fn is_raw_mode_enabled() -> bool {
        false
    }
    pub(crate) fn enable_raw_mode() -> io::Result<()> {
        no_terminal()
    }
    pub(crate) fn disable_raw_mode() -> io::Result<()> {
        no_terminal()
    }
    pub(crate) fn size() -> io::Result<(u16, u16)> {
        no_terminal()
    }
    pub(crate) fn window_size() -> io::Result<crate::terminal::WindowSize> {
        no_terminal()
    }
}

#[cfg(not(any(unix, windows)))]
pub(crate) use none::{disable_raw_mode, enable_raw_mode, is_raw_mode_enabled, size, window_size};
