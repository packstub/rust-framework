use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use cliclack::Theme;

use crate::console::theme::{self, ConsoleTheme, template_literal};

/// A handle for changing the label and hint of the bar that
/// [`Console::progress_each`](super::Console::progress_each) advances.
///
/// `progress_each` passes a handle to each callback by value, so the callback can move it into an
/// async block. The bar advances and ends on its own, and changes made after it ends do nothing.
///
/// ```no_run
/// # async fn example(console: &mut laravel::console::Console) -> laravel::Result<()> {
/// let tables = ["users", "orders"];
///
/// console
///     .progress_each("Importing records", tables, |table, mut progress| async move {
///         progress.message(format!("Importing {table}")).hint("Reading rows...");
///         // Import the table here...
///         Ok(())
///     })
///     .await?;
/// # Ok(()) }
/// ```
pub struct ProgressUpdate {
    state: Arc<State>,
}

struct State {
    display: Option<cliclack::ProgressBar>,
    length: Option<u64>,
    position: AtomicU64,
    presentation: Mutex<Presentation>,
}

struct Presentation {
    message: String,
    hint: String,
    active: bool,
}

impl ProgressUpdate {
    pub(super) fn new(display: Option<cliclack::ProgressBar>, length: Option<u64>, message: String) -> Self {
        Self {
            state: Arc::new(State {
                display,
                length,
                position: AtomicU64::new(0),
                presentation: Mutex::new(Presentation {
                    message,
                    hint: String::new(),
                    active: true,
                }),
            }),
        }
    }

    pub(super) fn copy(&self) -> Self {
        Self {
            state: Arc::clone(&self.state),
        }
    }

    /// Change the label shown next to the bar.
    ///
    /// Plain output still writes only the start and finish lines.
    pub fn message(&mut self, message: impl Into<String>) -> &mut Self {
        self.update(Some(message.into()), None);
        self
    }

    /// Show a muted hint below the bar. An empty string clears it.
    ///
    /// See [`ProgressUpdate`] for an example.
    pub fn hint(&mut self, hint: impl Into<String>) -> &mut Self {
        self.update(None, Some(hint.into()));
        self
    }

    /// The number of items that have finished. The count doesn't include the item that the
    /// current callback is processing.
    #[must_use]
    pub fn position(&self) -> u64 {
        self.state.position.load(Ordering::Relaxed)
    }

    /// The total number of items. This is always `Some`, because `progress_each` requires an
    /// iterator that knows its exact length.
    #[must_use]
    pub fn length(&self) -> Option<u64> {
        self.state.length
    }

    fn update(&self, message: Option<String>, hint: Option<String>) {
        // Restart the display under the lock, so it can't restart after `close` finished it...
        let mut presentation = self.presentation();
        if !presentation.active {
            return;
        }
        if let Some(message) = message {
            presentation.message = message;
        }
        if let Some(hint) = hint {
            presentation.hint = hint;
        }

        if let Some(display) = &self.state.display {
            display
                .clone()
                .with_template(&self.template(&presentation.hint))
                .start(&presentation.message);
        }
    }

    fn template(&self, hint: &str) -> String {
        let mut template = match self.state.length {
            Some(_) => ConsoleTheme.default_progress_template(),
            None => ConsoleTheme.default_spinner_template(),
        };

        if !hint.is_empty() {
            let hint = theme::plain().dim().apply_to(hint).to_string();
            let hint = template_literal(&hint);
            for line in hint.lines() {
                template.push_str("\n  ");
                template.push_str(line);
            }
        }

        template
    }

    fn presentation(&self) -> MutexGuard<'_, Presentation> {
        self.state.presentation.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn advance(&self, amount: u64) {
        if let Some(length) = self.state.length {
            let position = self.position().saturating_add(amount).min(length);
            self.state.position.store(position, Ordering::Relaxed);
            if let Some(display) = &self.state.display {
                display.set_position(position);
            }
        }
    }

    pub(super) fn current_message(&self) -> String {
        self.presentation().message.clone()
    }

    /// End updates, returning whether they were still active.
    pub(super) fn close(&self) -> bool {
        std::mem::replace(&mut self.presentation().active, false)
    }

    pub(super) fn display(&self) -> Option<&cliclack::ProgressBar> {
        self.state.display.as_ref()
    }
}

impl std::fmt::Debug for ProgressUpdate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (message, hint) = {
            let presentation = self.presentation();
            (presentation.message.clone(), presentation.hint.clone())
        };

        f.debug_struct("ProgressUpdate")
            .field("message", &message)
            .field("hint", &hint)
            .field("position", &self.position())
            .field("length", &self.length())
            .finish_non_exhaustive()
    }
}
