use std::fmt;
use std::future::IntoFuture;
use std::io::{self, Write};
use std::sync::Arc;

use cliclack::{StringCursor, Theme, ThemeState};
use console::{Key, Term};
use futures_util::future::BoxFuture;

use super::menu::{Menu, menu_height};
use super::{Answer, ExpectedKind, Input, PromptError, PromptState, Validation};
use crate::console::Console;
use crate::console::theme::ConsoleTheme;
use crate::error::{Error, Result};

type Options<T> = Arc<dyn Fn(String) -> BoxFuture<'static, Result<Vec<super::Choice<T>>>> + Send + Sync>;

/// A menu whose options come from a search that runs as the user types, from
/// [`Console::search`](super::Console::search).
///
/// Set its options, then await it for the picked value or a [`PromptError`](super::PromptError).
///
/// Typing changes the search, the Up and Down keys move through the results, and Enter picks the
/// highlighted one. Tests answer it with `expects_search`, which runs the search and picks a
/// value from its results.
#[must_use = "a prompt does nothing unless awaited"]
pub struct SearchPrompt<'a, T> {
    state: PromptState<'a, T>,
    input: Search<T>,
}

impl<T> fmt::Debug for SearchPrompt<'_, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.state.fmt_debug(f, "SearchPrompt", ExpectedKind::Search)
    }
}

impl<'a, T: Clone + Eq + Send + 'static> SearchPrompt<'a, T> {
    pub(super) fn new<F, Fut, I, S>(console: &'a mut Console, question: String, options: F) -> Self
    where
        F: Fn(String) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<I>> + Send + 'static,
        I: IntoIterator<Item = S>,
        S: Into<super::Choice<T>>,
    {
        let options = Arc::new(move |query| {
            let options = options(query);
            Box::pin(async move { Ok(options.await?.into_iter().map(Into::into).collect()) }) as BoxFuture<'static, _>
        });

        Self {
            state: PromptState::new(console, question),
            input: Search {
                options,
                placeholder: None,
            },
        }
    }

    /// Show a hint in the search input while it's empty.
    #[must_use = "use the returned builder"]
    pub fn placeholder(mut self, placeholder: impl Into<String>) -> Self {
        self.input.placeholder = Some(placeholder.into());
        self
    }

    /// Check the picked value with a validator that returns an error message for a bad one.
    ///
    /// On a terminal, the prompt shows the message and keeps the prompt open. An invalid scripted
    /// answer fails the test with [`PromptError::InvalidAnswer`](super::PromptError::InvalidAnswer).
    ///
    /// ```no_run
    /// # async fn example(console: &mut laravel::console::Console) -> laravel::Result<()> {
    /// use laravel::console::Choice;
    ///
    /// let user_id = console
    ///     .search("Which user?", |query: String| async move {
    ///         Ok([(1u64, "Taylor"), (2, "Jess")]
    ///             .into_iter()
    ///             .filter(move |(_, name)| name.to_lowercase().contains(&query.to_lowercase()))
    ///             .map(|(id, name)| Choice::new(id, name)))
    ///     })
    ///     .validate(|&id| if id == 1 { Err("That user is protected.") } else { Ok(()) })
    ///     .await?;
    /// # Ok(()) }
    /// ```
    #[must_use = "use the returned builder"]
    pub fn validate<F, E>(mut self, validator: F) -> Self
    where
        F: Fn(&T) -> std::result::Result<(), E> + Send + Sync + 'static,
        E: ToString,
    {
        self.state.set_validator(validator);
        self
    }
}

impl<'a, T: Clone + Eq + Send + 'static> IntoFuture for SearchPrompt<'a, T> {
    type Output = std::result::Result<T, PromptError>;
    type IntoFuture = BoxFuture<'a, Self::Output>;

    fn into_future(self) -> Self::IntoFuture {
        self.state.run(self.input)
    }
}

struct Search<T> {
    options: Options<T>,
    placeholder: Option<String>,
}

fn failed(question: &str, error: Error) -> PromptError {
    PromptError::Search {
        question: question.to_owned(),
        source: error.into(),
    }
}

impl<T: Clone + Eq + Send + 'static> Input<T> for Search<T> {
    fn kind(&self) -> ExpectedKind {
        ExpectedKind::Search
    }

    fn validates_inline(&self) -> bool {
        true
    }

    fn decode(&self, _question: &str, _answer: Answer) -> std::result::Result<T, PromptError> {
        unreachable!("a search resolves its scripted answer after running the search")
    }

    fn resolve(&self, question: &str, answer: Answer) -> BoxFuture<'static, std::result::Result<T, PromptError>> {
        let Answer::Search { query, answer } = answer else {
            unreachable!("the prompt checks answer types")
        };
        let options = Arc::clone(&self.options);
        let question = question.to_owned();

        Box::pin(async move {
            let results = options(query.clone()).await.map_err(|error| failed(&question, error))?;
            Menu::new(results)
                .decode(&question, &answer)
                .map_err(|error| match error {
                    PromptError::InvalidChoice { question, reason } if reason.ends_with("isn't an option") => {
                        PromptError::InvalidChoice {
                            question,
                            reason: format!("{reason} in the results for {query:?}"),
                        }
                    }
                    error => error,
                })
        })
    }

    fn interact(
        &self,
        question: &str,
        _default: Option<&T>,
        validation: &Validation<T>,
    ) -> std::result::Result<T, PromptError> {
        let runtime = tokio::runtime::Handle::current();
        let search = |query: String| {
            runtime
                .block_on((self.options)(query))
                .map_err(|error| failed(question, error))
        };
        let mut placeholder = StringCursor::default();
        placeholder.extend(self.placeholder.as_deref().unwrap_or_default());

        let mut term = Term::stderr();
        let mut list = List {
            input: StringCursor::default(),
            results: search(String::new())?,
            selected: 0,
            start: 0,
            height: menu_height(),
        };
        let mut state = ThemeState::Active;
        let mut previous = String::new();
        term.hide_cursor()?;

        loop {
            let frame = list.render(question, &state, &placeholder);
            redraw(&mut term, &previous, &frame)?;
            previous = frame;

            match state {
                ThemeState::Submit => return Ok(list.results.swap_remove(list.selected).value),
                ThemeState::Cancel => return Err(PromptError::Cancelled),
                _ => state = ThemeState::Active,
            }

            match next_action(&mut || term.read_key_raw())? {
                Action::Cancel => state = ThemeState::Cancel,
                Action::Submit => match list.selected_value() {
                    None => state = ThemeState::Error("No results.".to_owned()),
                    Some(value) => match validation.check(self, value) {
                        Ok(()) => state = ThemeState::Submit,
                        Err(message) => state = ThemeState::Error(message),
                    },
                },
                Action::Up => list.select(list.selected.saturating_sub(1)),
                Action::Down => list.select(list.selected + 1),
                action => {
                    if list.edit(action) {
                        list.results = match search(list.input.to_string()) {
                            Ok(results) => results,
                            Err(error) => {
                                // End the prompt's frame without keeping stale results from the previous query...
                                list.results.clear();
                                redraw(
                                    &mut term,
                                    &previous,
                                    &list.render(question, &ThemeState::Cancel, &placeholder),
                                )?;
                                return Err(error);
                            }
                        };
                        list.select(0);
                    }
                }
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    Cancel,
    Submit,
    Up,
    Down,
    Insert(char),
    Backspace,
    Delete,
    DeleteWordLeft,
    MoveLeft,
    MoveRight,
    MoveWordLeft,
    MoveWordRight,
    Home,
    End,
    Ignore,
}

/// Read one key and translate it into a prompt action, draining any trailing CSI bytes
/// that `console` leaves buffered on multi-byte sequences such as `Ctrl+Left` or `F5`.
fn next_action(read: &mut impl FnMut() -> io::Result<Key>) -> io::Result<Action> {
    match read() {
        Ok(Key::Escape | Key::CtrlC) => Ok(Action::Cancel),
        Ok(Key::Enter) => Ok(Action::Submit),
        Ok(Key::ArrowUp | Key::Char('\x10')) => Ok(Action::Up),
        Ok(Key::ArrowDown | Key::Char('\x0e')) => Ok(Action::Down),
        Ok(Key::Char('\x01') | Key::Home) => Ok(Action::Home),
        Ok(Key::Char('\x05') | Key::End) => Ok(Action::End),
        Ok(Key::Char('\x17')) => Ok(Action::DeleteWordLeft),
        Ok(Key::Char(character)) if !character.is_control() => Ok(Action::Insert(character)),
        Ok(Key::Backspace) => Ok(Action::Backspace),
        Ok(Key::Del) => Ok(Action::Delete),
        Ok(Key::ArrowLeft) => Ok(Action::MoveLeft),
        Ok(Key::ArrowRight) => Ok(Action::MoveRight),
        Ok(Key::UnknownEscSeq(chars)) => unknown_escape(&chars, read),
        Ok(_) => Ok(Action::Ignore),
        Err(error) if error.kind() == io::ErrorKind::Interrupted => Ok(Action::Cancel),
        Err(error) => Err(error),
    }
}

fn unknown_escape(chars: &[char], read: &mut impl FnMut() -> io::Result<Key>) -> io::Result<Action> {
    match chars {
        ['\x7f'] => Ok(Action::DeleteWordLeft),
        ['b'] => Ok(Action::MoveWordLeft),
        ['f'] => Ok(Action::MoveWordRight),
        // `console` stops after 4 bytes (`\x1b`, `[`, c2, c3); drain through the CSI final byte...
        ['[', _, last] if (' '..='?').contains(last) => {
            let mut tail = Vec::new();
            for _ in 0..16 {
                match read() {
                    Ok(Key::Char(character)) => {
                        tail.push(character);
                        if ('@'..='~').contains(&character) {
                            break;
                        }
                    }
                    Ok(Key::CtrlC) => return Ok(Action::Cancel),
                    Ok(_) => break,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => return Ok(Action::Cancel),
                    Err(error) => return Err(error),
                }
            }
            Ok(match (chars, tail.as_slice()) {
                (['[', '1', ';'], ['3' | '5', 'D']) => Action::MoveWordLeft,
                (['[', '1', ';'], ['3' | '5', 'C']) => Action::MoveWordRight,
                _ => Action::Ignore,
            })
        }
        _ => Ok(Action::Ignore),
    }
}

/// The search input and the visible part of its results.
struct List<T> {
    input: StringCursor,
    results: Vec<super::Choice<T>>,
    selected: usize,
    start: usize,
    height: usize,
}

impl<T> List<T> {
    fn selected_value(&self) -> Option<&T> {
        self.results.get(self.selected).map(|choice| &choice.value)
    }

    /// Highlight a result and scroll it into view.
    fn select(&mut self, index: usize) {
        self.selected = index.min(self.results.len().saturating_sub(1));
        self.start = self
            .start
            .min(self.selected)
            .max((self.selected + 1).saturating_sub(self.height));
    }

    /// Apply an editing action to the input, and return whether the search changed.
    fn edit(&mut self, action: Action) -> bool {
        let before = self.input.to_string();
        match action {
            Action::Insert(character) => self.input.insert(character),
            Action::Backspace => self.input.delete_left(),
            Action::Delete => self.input.delete_right(),
            Action::DeleteWordLeft => self.input.delete_word_to_the_left(),
            Action::MoveLeft => self.input.move_left(),
            Action::MoveRight => self.input.move_right(),
            Action::MoveWordLeft => self.input.move_left_by_word(),
            Action::MoveWordRight => self.input.move_right_by_word(),
            Action::Home => self.input.move_home(),
            Action::End => self.input.move_end(),
            Action::Cancel | Action::Submit | Action::Up | Action::Down | Action::Ignore => {}
        }
        self.input.to_string() != before
    }

    fn render(&self, question: &str, state: &ThemeState, placeholder: &StringCursor) -> String {
        let theme = ConsoleTheme;
        let finished = matches!(state, ThemeState::Submit | ThemeState::Cancel);

        let mut frame = theme.format_header(state, question);
        if !finished {
            frame += &if self.input.is_empty() {
                theme.format_placeholder(state, placeholder)
            } else {
                theme.format_input(state, &self.input)
            };
        }
        for (index, result) in self.results.iter().enumerate().skip(self.start).take(self.height) {
            frame += &theme.format_select_item(state, index == self.selected, &result.label, &result.hint);
        }
        let message = if self.results.is_empty() {
            "No results.".to_owned()
        } else {
            let has_below = self.start + self.height < self.results.len();
            theme.format_scroll_indicator(state, self.start > 0, has_below)
        };
        frame + &theme.format_footer_with_message(state, &message)
    }
}

fn wrapped_rows(frame: &str, width: usize) -> usize {
    let width = width.max(1);
    frame
        .lines()
        .map(|line| console::measure_text_width(line).max(1).div_ceil(width))
        .sum()
}

/// Replace the previous frame with the next one, counting the rows that long lines wrap onto.
fn redraw(term: &mut Term, previous: &str, frame: &str) -> io::Result<()> {
    if previous == frame {
        return Ok(());
    }
    term.clear_last_lines(wrapped_rows(previous, usize::from(term.size().1)))?;
    term.write_all(frame.as_bytes())?;
    term.flush()
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use super::*;
    use crate::console::Choice;

    fn choices(count: usize) -> Vec<Choice<usize>> {
        (0..count)
            .map(|index| Choice::new(index, format!("Item {index}")))
            .collect()
    }

    fn drain_keys(keys: impl IntoIterator<Item = Key>) -> Vec<Action> {
        let mut queue: VecDeque<Key> = keys.into_iter().collect();
        let mut actions = Vec::new();
        while !queue.is_empty() {
            actions.push(next_action(&mut || Ok(queue.pop_front().expect("key queued"))).unwrap());
        }
        actions
    }

    #[test]
    fn multi_byte_csi_sequences_are_drained_without_leaking_characters() {
        assert_eq!(
            drain_keys([
                Key::UnknownEscSeq(vec!['[', '1', ';']),
                Key::Char('5'),
                Key::Char('D'),
                Key::UnknownEscSeq(vec!['[', '1', ';']),
                Key::Char('3'),
                Key::Char('C'),
                Key::UnknownEscSeq(vec!['[', '1', ';']),
                Key::Char('2'),
                Key::Char('A'),
                Key::UnknownEscSeq(vec!['[', '1', '5']),
                Key::Char('~'),
                Key::Char('a'),
            ]),
            vec![
                Action::MoveWordLeft,
                Action::MoveWordRight,
                Action::Ignore,
                Action::Ignore,
                Action::Insert('a'),
            ]
        );
    }

    #[test]
    fn incomplete_short_escape_sequences_do_not_consume_the_following_key() {
        assert_eq!(
            drain_keys([
                Key::UnknownEscSeq(vec!['[']),
                Key::Char('x'),
                Key::UnknownEscSeq(vec!['\x7f']),
                Key::UnknownEscSeq(vec!['b']),
                Key::UnknownEscSeq(vec!['f']),
                Key::Char('\x17'),
                Key::Char('\x10'),
                Key::Char('\x0e'),
            ]),
            vec![
                Action::Ignore,
                Action::Insert('x'),
                Action::DeleteWordLeft,
                Action::MoveWordLeft,
                Action::MoveWordRight,
                Action::DeleteWordLeft,
                Action::Up,
                Action::Down,
            ]
        );
    }

    #[test]
    fn list_scrolling_keeps_the_highlighted_result_in_view() {
        let mut list = List {
            input: StringCursor::default(),
            results: choices(6),
            selected: 0,
            start: 0,
            height: 3,
        };

        list.select(2);
        assert_eq!((list.selected, list.start), (2, 0));

        list.select(3);
        assert_eq!((list.selected, list.start), (3, 1));

        list.select(99);
        assert_eq!((list.selected, list.start), (5, 3));

        list.select(2);
        assert_eq!((list.selected, list.start), (2, 2));

        list.select(0);
        assert_eq!((list.selected, list.start), (0, 0));

        list.results.clear();
        list.select(1);
        assert_eq!((list.selected, list.start), (0, 0));
        assert_eq!(list.selected_value(), None);
    }

    #[test]
    fn editing_only_reports_changes_when_the_query_text_changes() {
        let mut list = List::<usize> {
            input: StringCursor::default(),
            results: Vec::new(),
            selected: 0,
            start: 0,
            height: 5,
        };

        assert!(!list.edit(Action::Backspace));
        assert!(!list.edit(Action::MoveLeft));
        for character in "taylor otwell".chars() {
            assert!(list.edit(Action::Insert(character)));
        }
        assert!(!list.edit(Action::MoveWordLeft));
        assert!(!list.edit(Action::MoveWordRight));
        assert!(list.edit(Action::DeleteWordLeft));
        assert_eq!(list.input.to_string(), "taylor ");
    }

    #[test]
    fn rendering_shows_placeholder_inline_validation_errors_and_clean_finished_frames() {
        let mut placeholder = StringCursor::default();
        placeholder.extend("Search by name");
        let mut list = List {
            input: StringCursor::default(),
            results: vec![Choice::new(1u64, "Taylor").hint("Admin"), Choice::new(2u64, "Jess")],
            selected: 0,
            start: 0,
            height: 5,
        };

        let active = console::strip_ansi_codes(&list.render("User?", &ThemeState::Active, &placeholder)).into_owned();
        assert!(active.contains("› User?\n"), "{active:?}");
        assert!(active.contains("  Search by name\n"), "{active:?}");
        assert!(active.contains("  ● Taylor (Admin)\n"), "{active:?}");
        assert!(active.contains("  ○ Jess\n"), "{active:?}");

        let error = console::strip_ansi_codes(&list.render(
            "User?",
            &ThemeState::Error("That user is protected.".to_owned()),
            &placeholder,
        ))
        .into_owned();
        assert!(error.contains("  ● Taylor (Admin)\n"), "{error:?}");
        assert!(error.contains("  ○ Jess\n"), "{error:?}");
        assert!(error.contains("  ▲ That user is protected.\n"), "{error:?}");

        let submitted =
            console::strip_ansi_codes(&list.render("User?", &ThemeState::Submit, &placeholder)).into_owned();
        assert_eq!(submitted, "› User?\n  Taylor\n");

        list.results.clear();
        let empty = console::strip_ansi_codes(&list.render("User?", &ThemeState::Active, &placeholder)).into_owned();
        assert!(empty.contains("  No results.\n"), "{empty:?}");

        let cancelled =
            console::strip_ansi_codes(&list.render("User?", &ThemeState::Cancel, &placeholder)).into_owned();
        assert_eq!(cancelled, "› User?\n");
    }

    #[test]
    fn wrapped_rows_counts_ansi_free_wrapped_and_blank_lines() {
        assert_eq!(wrapped_rows("", 80), 0);
        assert_eq!(wrapped_rows("› User?\n\n  Taylor\n", 80), 3);
        assert_eq!(wrapped_rows("\x1b[32m1234567890\x1b[0m\n", 10), 1);
        assert_eq!(wrapped_rows("\x1b[32m12345678901\x1b[0m\n", 10), 2);
        assert_eq!(wrapped_rows("hello\n", 0), 5);
    }
}
