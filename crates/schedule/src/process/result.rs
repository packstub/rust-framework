use std::borrow::Cow;
use std::error::Error as StdError;
use std::fmt;
use std::time::Duration;

use crate::time::ExactDuration;

const MESSAGE_OUTPUT_LIMIT: usize = 2_000;

/// What a finished process wrote, and how it exited.
///
/// ```no_run
/// # async fn example() -> laravel::Result<()> {
/// let result = laravel::process::run(["ls", "-la"]).await?;
///
/// if result.successful() && result.see_in_output("Cargo.toml") {
///     // ...
/// }
/// # Ok(())
/// # }
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcessResult {
    pub(super) command: String,
    pub(super) exit_code: Option<i32>,
    pub(super) output: Vec<u8>,
    pub(super) error_output: Vec<u8>,
}

impl ProcessResult {
    /// The command line that ran.
    pub fn command(&self) -> &str {
        &self.command
    }

    /// Whether the process exited with code `0`.
    pub fn successful(&self) -> bool {
        self.exit_code == Some(0)
    }

    /// Whether the process exited with a nonzero code or was killed.
    pub fn failed(&self) -> bool {
        !self.successful()
    }

    /// The exit code, or `None` if a signal killed the process or the process timed out.
    pub fn exit_code(&self) -> Option<i32> {
        self.exit_code
    }

    /// Standard output as text, with invalid UTF-8 replaced.
    ///
    /// The text is empty for a [quiet](super::Process::quietly) process.
    pub fn output(&self) -> Cow<'_, str> {
        String::from_utf8_lossy(&self.output)
    }

    /// Standard output, as bytes.
    pub fn output_bytes(&self) -> &[u8] {
        &self.output
    }

    /// Standard error as text, with invalid UTF-8 replaced.
    ///
    /// The text is empty for a [quiet](super::Process::quietly) process.
    pub fn error_output(&self) -> Cow<'_, str> {
        String::from_utf8_lossy(&self.error_output)
    }

    /// Standard error, as bytes.
    pub fn error_output_bytes(&self) -> &[u8] {
        &self.error_output
    }

    /// Whether standard output contains `text`.
    pub fn see_in_output(&self, text: &str) -> bool {
        self.output().contains(text)
    }

    /// Whether standard error contains `text`.
    pub fn see_in_error_output(&self, text: &str) -> bool {
        self.error_output().contains(text)
    }

    /// Return the result if the process succeeded, or a [`ProcessFailed`] error if it didn't.
    ///
    /// ```no_run
    /// # async fn example() -> laravel::Result<()> {
    /// let result = laravel::process::run(["git", "pull"]).await?.ensure_successful()?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// Returns [`ProcessFailed`] if the process exited with a nonzero code or was killed.
    #[doc(alias = "throw")]
    pub fn ensure_successful(self) -> Result<Self, ProcessFailed> {
        if self.successful() {
            Ok(self)
        } else {
            Err(ProcessFailed { result: Box::new(self) })
        }
    }
}

/// The error from [`ProcessResult::ensure_successful`] when a process exited with a nonzero code
/// or was killed by a signal.
///
/// The error's message names the command and the exit code or signal, followed by the last 2,000 bytes
/// of standard output and of standard error.
#[derive(Clone, PartialEq, Eq)]
pub struct ProcessFailed {
    result: Box<ProcessResult>,
}

impl ProcessFailed {
    /// The failed process's result.
    pub fn result(&self) -> &ProcessResult {
        &self.result
    }

    /// The failed process's result, owned.
    pub fn into_result(self) -> ProcessResult {
        *self.result
    }
}

impl fmt::Display for ProcessFailed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.result.exit_code {
            Some(code) => write!(f, "the command `{}` failed with exit code {code}", self.result.command)?,
            None => write!(f, "the command `{}` was killed by a signal", self.result.command)?,
        }

        write_output(f, &self.result)
    }
}

impl fmt::Debug for ProcessFailed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProcessFailed")
            .field("command", &self.result.command)
            .field("exit_code", &self.result.exit_code)
            .finish_non_exhaustive()
    }
}

impl StdError for ProcessFailed {}

/// The error when Laravel kills a process that ran past its [timeout](super::Process::timeout) or
/// [idle timeout](super::Process::idle_timeout).
///
/// [`Process::run`](super::Process::run) and [`RunningProcess::wait`](super::RunningProcess::wait)
/// return this error inside a [`laravel::Error`](crate::Error), so read it with
/// [`downcast_ref`](crate::Error::downcast_ref). The error's message names the command and the
/// limit, followed by the end of the output, in the same format as [`ProcessFailed`].
///
/// ```no_run
/// use laravel::process::{Process, ProcessTimedOut};
/// use laravel::time::ToSpan;
///
/// # async fn example() -> laravel::Result<()> {
/// if let Err(error) = Process::new(["bash", "import.sh"]).idle_timeout(30.seconds()).run().await
///     && let Some(timed_out) = error.downcast_ref::<ProcessTimedOut>()
/// {
///     eprintln!("{}", timed_out.result().output());
/// }
/// # Ok(())
/// # }
/// ```
#[derive(Clone, PartialEq, Eq)]
pub struct ProcessTimedOut {
    pub(super) result: Box<ProcessResult>,
    pub(super) timeout: Duration,
    pub(super) idle: bool,
}

impl ProcessTimedOut {
    /// The result of the process, with the output it wrote before Laravel killed it.
    ///
    /// The result's exit code is `None`.
    pub fn result(&self) -> &ProcessResult {
        &self.result
    }

    /// The timeout the process exceeded.
    pub fn timeout(&self) -> ExactDuration {
        self.timeout.into()
    }

    /// Whether the process exceeded the idle timeout by going too long without output.
    pub fn is_idle(&self) -> bool {
        self.idle
    }
}

impl fmt::Display for ProcessTimedOut {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.idle {
            write!(
                f,
                "the command `{}` produced no output for {} and was killed",
                self.result.command,
                self.timeout()
            )?;
        } else {
            write!(
                f,
                "the command `{}` exceeded its timeout of {} and was killed",
                self.result.command,
                self.timeout()
            )?;
        }

        write_output(f, &self.result)
    }
}

impl fmt::Debug for ProcessTimedOut {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProcessTimedOut")
            .field("command", &self.result.command)
            .field("timeout", &self.timeout)
            .field("idle", &self.idle)
            .finish_non_exhaustive()
    }
}

impl StdError for ProcessTimedOut {}

fn write_output(f: &mut fmt::Formatter<'_>, result: &ProcessResult) -> fmt::Result {
    for (title, output) in [("Output", result.output()), ("Error output", result.error_output())] {
        let output = output.trim_end();
        if !output.is_empty() {
            write!(f, "\n\n{title}:\n{}", tail(output))?;
        }
    }

    Ok(())
}

fn tail(text: &str) -> Cow<'_, str> {
    if text.len() <= MESSAGE_OUTPUT_LIMIT {
        return Cow::Borrowed(text);
    }

    let start = text.ceil_char_boundary(text.len() - MESSAGE_OUTPUT_LIMIT);
    Cow::Owned(format!("…{}", &text[start..]))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn result(exit_code: Option<i32>, output: &str, error_output: &str) -> ProcessResult {
        ProcessResult {
            command: "bash import.sh".into(),
            exit_code,
            output: output.into(),
            error_output: error_output.into(),
        }
    }

    #[test]
    fn failures_name_the_command_exit_code_and_output() {
        let failed = result(Some(2), "Importing...\n", "No such file\n")
            .ensure_successful()
            .unwrap_err();

        assert_eq!(
            failed.to_string(),
            "the command `bash import.sh` failed with exit code 2\n\nOutput:\nImporting...\n\nError output:\nNo such file"
        );
        assert_eq!(failed.result().exit_code(), Some(2));
    }

    #[test]
    fn failures_show_only_the_end_of_long_output() {
        let suffix = "b".repeat(MESSAGE_OUTPUT_LIMIT - 1);
        let output = format!("é{suffix}");
        let message = result(Some(1), &output, "")
            .ensure_successful()
            .unwrap_err()
            .to_string();

        assert!(message.ends_with(&format!("\n\nOutput:\n…{suffix}")));
    }

    #[test]
    fn killed_processes_are_failures() {
        let killed = result(None, "", "");

        assert!(killed.failed());
        assert_eq!(
            killed.ensure_successful().unwrap_err().to_string(),
            "the command `bash import.sh` was killed by a signal"
        );
    }
}
