use std::future::pending;
use std::time::Duration;

use crate::tokio_process::Child;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio::time::{Instant, sleep_until};

use super::{FakeResult, Invocation, OnOutput, Output, OutputKind, ProcessResult, ProcessTimedOut};
use crate::{ErrorContext as _, Result};

#[cfg(unix)]
pub(super) use crate::console::Signal;
#[cfg(not(unix))]
pub(super) type Signal = std::convert::Infallible;

pub(super) enum Control {
    #[cfg_attr(not(unix), expect(dead_code, reason = "signals are Unix-only"))]
    Signal(Signal),
    Kill,
}

const DRAIN: Duration = Duration::from_millis(100);

pub(super) async fn drive(
    child: Child,
    invocation: Invocation,
    mut sink: Sink,
    mut controls: Option<mpsc::UnboundedReceiver<Control>>,
) -> Result<ProcessResult> {
    let Invocation {
        command,
        program,
        timeout,
        idle_timeout,
        input,
        ..
    } = invocation;
    let mut child = ProcessGroup(child);
    let started = Instant::now();
    let deadline = timeout.and_then(|timeout| started.checked_add(timeout));
    let mut idle_deadline = idle_timeout.and_then(|timeout| started.checked_add(timeout));
    let mut stdout = child.0.stdout.take();
    let mut stderr = child.0.stderr.take();
    let mut stdout_buffer = vec![0; 8192];
    let mut stderr_buffer = vec![0; 8192];

    let stdin = child.0.stdin.take();
    let write_input = async move {
        if let (Some(mut stdin), Some(input)) = (stdin, input) {
            // A process may exit without reading all its input, which isn't an error...
            let _ = stdin.write_all(&input).await;
        }
    };
    tokio::pin!(write_input);
    let mut writing = true;
    let mut status = None;

    while status.is_none() {
        tokio::select! {
            read = read(&mut stdout, &mut stdout_buffer), if stdout.is_some() => {
                let read = read.with_context(|| format!("failed to read the output of `{command}`"))?;
                if received(&mut sink, OutputKind::Stdout, &mut stdout, &stdout_buffer[..read]) {
                    idle_deadline = idle_timeout.and_then(|timeout| Instant::now().checked_add(timeout));
                }
            }
            read = read(&mut stderr, &mut stderr_buffer), if stderr.is_some() => {
                let read = read.with_context(|| format!("failed to read the error output of `{command}`"))?;
                if received(&mut sink, OutputKind::Stderr, &mut stderr, &stderr_buffer[..read]) {
                    idle_deadline = idle_timeout.and_then(|timeout| Instant::now().checked_add(timeout));
                }
            }
            () = &mut write_input, if writing => writing = false,
            exited = child.0.wait() => {
                status = Some(exited.with_context(|| format!("failed to wait for `{command}`"))?);
            }
            control = receive(&mut controls), if controls.is_some() => match control {
                Some(Control::Signal(signal)) => send(&child, signal),
                Some(Control::Kill) => child.kill(),
                None => controls = None,
            },
            () = sleep_until(deadline.unwrap_or(started)), if deadline.is_some() => {
                let timeout = timeout.unwrap_or_default();
                return Err(kill(child, sink, command, timeout, false).await.into());
            }
            () = sleep_until(idle_deadline.unwrap_or(started)), if idle_deadline.is_some() => {
                let timeout = idle_timeout.unwrap_or_default();
                return Err(kill(child, sink, command, timeout, true).await.into());
            }
        }
    }
    // The process has been reaped, so later signals fail rather than go nowhere...
    drop(controls);

    let drained = Instant::now() + DRAIN;
    while (stdout.is_some() || stderr.is_some()) && Instant::now() < drained {
        tokio::select! {
            biased;
            read = read(&mut stdout, &mut stdout_buffer), if stdout.is_some() => {
                let read = read.with_context(|| format!("failed to read the output of `{command}`"))?;
                received(&mut sink, OutputKind::Stdout, &mut stdout, &stdout_buffer[..read]);
            }
            read = read(&mut stderr, &mut stderr_buffer), if stderr.is_some() => {
                let read = read.with_context(|| format!("failed to read the error output of `{command}`"))?;
                received(&mut sink, OutputKind::Stderr, &mut stderr, &stderr_buffer[..read]);
            }
            () = sleep_until(drained) => {}
        }
    }
    sink.finish(OutputKind::Stdout);
    sink.finish(OutputKind::Stderr);

    // Arguments may hold secrets, so the log names only the program...
    let exit_code = status.and_then(|status| status.code());
    let program = program.to_string_lossy();
    tracing::debug!(program = &*program, exit_code, elapsed = ?started.elapsed(), "Process finished");

    Ok(sink.into_result(command, exit_code))
}

fn received<T>(sink: &mut Sink, kind: OutputKind, pipe: &mut Option<T>, bytes: &[u8]) -> bool {
    if bytes.is_empty() {
        *pipe = None;
        sink.finish(kind);
        return false;
    }

    sink.push(kind, bytes);
    true
}

async fn kill(
    mut child: ProcessGroup,
    mut sink: Sink,
    command: String,
    timeout: Duration,
    idle: bool,
) -> ProcessTimedOut {
    child.kill();
    let _ = child.0.wait().await;
    sink.finish(OutputKind::Stdout);
    sink.finish(OutputKind::Stderr);

    ProcessTimedOut {
        result: Box::new(sink.into_result(command, None)),
        timeout,
        idle,
    }
}

async fn read(pipe: &mut Option<impl AsyncRead + Unpin>, buffer: &mut [u8]) -> std::io::Result<usize> {
    match pipe {
        Some(pipe) => pipe.read(buffer).await,
        None => pending().await,
    }
}

async fn receive(controls: &mut Option<mpsc::UnboundedReceiver<Control>>) -> Option<Control> {
    match controls {
        Some(controls) => controls.recv().await,
        None => pending().await,
    }
}

/// A process leading its own process group, so signals reach everything it started.
///
/// Dropping it while the process runs kills the whole group. Once the process has exited and
/// been reaped, programs it left running in the background are left alone.
struct ProcessGroup(Child);

impl ProcessGroup {
    fn kill(&mut self) {
        #[cfg(unix)]
        self.signal(libc::SIGKILL);
        // Killing fails only when the process has already exited, which is fine...
        let _ = self.0.start_kill();
    }

    /// Signal the group unless the process has been reaped. A reaped process's ID may name another group.
    #[cfg(unix)]
    fn signal(&self, signal: i32) {
        if let Some(id) = self.0.id().and_then(|id| i32::try_from(id).ok()) {
            // SAFETY: `killpg` takes plain integers, and the ID is our unreaped child's, which leads its group...
            unsafe {
                libc::killpg(id, signal);
            }
        }
    }
}

#[cfg(unix)]
impl Drop for ProcessGroup {
    fn drop(&mut self) {
        self.signal(libc::SIGKILL);
    }
}

#[cfg(unix)]
fn send(child: &ProcessGroup, signal: Signal) {
    child.signal(signal.number());
}

#[cfg(not(unix))]
fn send(_: &ProcessGroup, signal: Signal) {
    match signal {}
}

pub(super) struct Sink {
    quietly: bool,
    on_output: Option<OnOutput>,
    chunks: Option<mpsc::UnboundedSender<Output>>,
    output: Vec<u8>,
    error_output: Vec<u8>,
    pending: [Vec<u8>; 2],
}

impl Sink {
    pub(super) fn new(
        quietly: bool,
        on_output: Option<OnOutput>,
        chunks: Option<mpsc::UnboundedSender<Output>>,
    ) -> Self {
        Self {
            quietly,
            on_output,
            chunks,
            output: Vec::new(),
            error_output: Vec::new(),
            pending: [Vec::new(), Vec::new()],
        }
    }

    fn push(&mut self, kind: OutputKind, bytes: &[u8]) {
        if !self.quietly {
            match kind {
                OutputKind::Stdout => self.output.extend_from_slice(bytes),
                OutputKind::Stderr => self.error_output.extend_from_slice(bytes),
            }
        }
        if self.on_output.is_none() && self.chunks.is_none() {
            return;
        }

        let pending = &mut self.pending[kind as usize];
        pending.extend_from_slice(bytes);
        let complete = pending.len() - incomplete_character(pending);
        if complete > 0 {
            let chunk: Vec<u8> = pending.drain(..complete).collect();
            self.emit(Output::new(kind, chunk));
        }
    }

    fn finish(&mut self, kind: OutputKind) {
        let rest = std::mem::take(&mut self.pending[kind as usize]);
        if !rest.is_empty() {
            self.emit(Output::new(kind, rest));
        }
    }

    fn emit(&mut self, output: Output) {
        if let Some(on_output) = &mut self.on_output {
            on_output(&output);
        }
        if let Some(chunks) = &self.chunks
            && chunks.send(output).is_err()
        {
            self.chunks = None;
        }
    }

    pub(super) fn replay(mut self, process: &Invocation, faked: &FakeResult) -> Result<ProcessResult> {
        for (kind, output) in [
            (OutputKind::Stdout, &faked.output),
            (OutputKind::Stderr, &faked.error_output),
        ] {
            for line in output.split_inclusive(|byte| *byte == b'\n') {
                self.push(kind, line);
            }
            self.finish(kind);
        }

        if !faked.times_out() {
            return Ok(self.into_result(process.command.clone(), Some(faked.exit_code)));
        }
        let idle = process.timeout.is_none() && process.idle_timeout.is_some();

        Err(ProcessTimedOut {
            result: Box::new(self.into_result(process.command.clone(), None)),
            timeout: process.timeout.or(process.idle_timeout).unwrap_or_default(),
            idle,
        }
        .into())
    }

    fn into_result(self, command: String, exit_code: Option<i32>) -> ProcessResult {
        ProcessResult {
            command,
            exit_code,
            output: self.output,
            error_output: self.error_output,
        }
    }
}

fn incomplete_character(bytes: &[u8]) -> usize {
    for back in 1..=bytes.len().min(3) {
        let byte = bytes[bytes.len() - back];
        if byte & 0b1100_0000 != 0b1000_0000 {
            let width = match byte {
                0xC0..=0xDF => 2,
                0xE0..=0xEF => 3,
                0xF0..=0xF7 => 4,
                _ => 1,
            };
            return if width > back { back } else { 0 };
        }
    }

    0
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;

    fn collecting() -> (Sink, Arc<Mutex<Vec<Output>>>) {
        let chunks = Arc::new(Mutex::new(Vec::new()));
        let collected = Arc::clone(&chunks);
        let sink = Sink::new(
            false,
            Some(Box::new(move |output: &Output| {
                collected.lock().unwrap().push(output.clone())
            })),
            None,
        );

        (sink, chunks)
    }

    fn chunk(kind: OutputKind, text: &str) -> Output {
        Output::new(kind, text)
    }

    #[test]
    fn chunks_are_passed_on_as_they_were_read() {
        let (mut sink, chunks) = collecting();

        sink.push(OutputKind::Stdout, b"first li");
        sink.push(OutputKind::Stderr, b"warning\r\n");
        sink.push(OutputKind::Stdout, b"ne\nsecond\n\rprogress");
        sink.finish(OutputKind::Stdout);
        sink.finish(OutputKind::Stderr);

        assert_eq!(
            *chunks.lock().unwrap(),
            [
                chunk(OutputKind::Stdout, "first li"),
                chunk(OutputKind::Stderr, "warning\r\n"),
                chunk(OutputKind::Stdout, "ne\nsecond\n\rprogress"),
            ]
        );
        let result = sink.into_result("example".into(), Some(0));
        assert_eq!(result.output(), "first line\nsecond\n\rprogress");
    }

    #[test]
    fn chunks_never_split_a_character() {
        let (mut sink, chunks) = collecting();
        let text = "café ✓ 🎉".as_bytes();

        for byte in text {
            sink.push(OutputKind::Stdout, &[*byte]);
        }
        sink.push(OutputKind::Stderr, &[0xE2, 0x9C]);
        sink.finish(OutputKind::Stdout);
        sink.finish(OutputKind::Stderr);

        let chunks = chunks.lock().unwrap();
        let stdout: String = chunks
            .iter()
            .filter(|output| output.kind() == OutputKind::Stdout)
            .map(|output| {
                assert!(std::str::from_utf8(output.bytes()).is_ok());
                output.text().into_owned()
            })
            .collect();
        assert_eq!(stdout, "café ✓ 🎉");
        assert_eq!(chunks.last().unwrap().bytes(), [0xE2, 0x9C]);
    }

    #[test]
    fn fakes_replay_one_line_per_chunk() {
        let (sink, chunks) = collecting();
        let faked = super::super::result().output("one\ntwo\nthree").error_output("oops\n");

        let invocation = super::super::Process::new(["example"]).invocation;

        let result = sink.replay(&invocation, &faked).unwrap();

        assert_eq!(
            *chunks.lock().unwrap(),
            [
                chunk(OutputKind::Stdout, "one\n"),
                chunk(OutputKind::Stdout, "two\n"),
                chunk(OutputKind::Stdout, "three"),
                chunk(OutputKind::Stderr, "oops\n"),
            ]
        );
        assert_eq!(result.output(), "one\ntwo\nthree");
    }
}
