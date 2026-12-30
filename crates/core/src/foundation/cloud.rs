//! Laravel Cloud's socket, which receives log lines and events as JSON, one per line.

use std::io::{self, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

/// A connection to Laravel Cloud's socket, such as `unix:///tmp/cloud-init.sock` or
/// `tcp://127.0.0.1:9000`, opened on the first write and again after a write fails.
///
/// A line that can't be written is dropped, so Laravel Cloud being unreachable never fails the
/// work that wrote it. The first line dropped after a working write says so on standard error.
#[derive(Debug)]
pub struct Socket {
    address: String,
    state: Mutex<State>,
}

#[derive(Debug, Default)]
struct State {
    stream: Option<Stream>,
    dropping: bool,
}

#[derive(Debug)]
pub enum Stream {
    Tcp(TcpStream),
    #[cfg(unix)]
    Unix(std::os::unix::net::UnixStream),
}

const TIMEOUT: Duration = Duration::from_secs(2);

impl Socket {
    pub fn new(address: impl Into<String>) -> Self {
        Self {
            address: address.into(),
            state: Mutex::default(),
        }
    }

    /// Writes `line`, which ends with a newline. If a cached connection has closed, reconnects and
    /// retries once before dropping the line.
    ///
    /// # Errors
    ///
    /// Fails when the socket can't be reached or written, and drops the line.
    pub fn send(&self, line: &[u8]) -> io::Result<()> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let written = if let Some(stream) = state.stream.as_mut()
            && stream.write_all(line).is_ok()
        {
            Ok(())
        } else {
            state.stream = None;
            self.connect().and_then(|mut stream| {
                stream.write_all(line)?;
                state.stream = Some(stream);
                Ok(())
            })
        };

        match written {
            Ok(()) => state.dropping = false,
            Err(ref error) => {
                if !std::mem::replace(&mut state.dropping, true) {
                    // Not a `tracing` event, since this socket may be where those go...
                    eprintln!(
                        "Laravel Cloud: EVENTS_DROPPED `{}` can't be written: {error}",
                        self.address
                    );
                }
            }
        }

        written
    }

    /// Connects a new stream to the socket.
    pub fn connect(&self) -> io::Result<Stream> {
        if let Some(address) = self.address.strip_prefix("tcp://") {
            let mut error = io::Error::new(io::ErrorKind::NotFound, format!("`{address}` has no address"));
            for address in address.to_socket_addrs()? {
                match TcpStream::connect_timeout(&address, TIMEOUT) {
                    Ok(stream) => {
                        stream.set_write_timeout(Some(TIMEOUT))?;
                        return Ok(Stream::Tcp(stream));
                    }
                    Err(failed) => error = failed,
                }
            }
            return Err(error);
        }
        let path = self.address.strip_prefix("unix://").unwrap_or(&self.address);

        #[cfg(unix)]
        {
            let stream = std::os::unix::net::UnixStream::connect(path)?;
            stream.set_write_timeout(Some(TIMEOUT))?;
            Ok(Stream::Unix(stream))
        }
        #[cfg(not(unix))]
        Err(io::Error::other(format!("`{path}` is a Unix socket")))
    }
}

impl Stream {
    /// The stream as a child process's standard output or error, which then writes to Laravel
    /// Cloud directly.
    ///
    /// # Errors
    ///
    /// Fails when the stream can't be duplicated.
    pub fn into_stdio(self) -> io::Result<std::process::Stdio> {
        #[cfg(unix)]
        {
            use std::os::fd::OwnedFd;

            Ok(match self {
                Self::Tcp(stream) => OwnedFd::from(stream).into(),
                Self::Unix(stream) => OwnedFd::from(stream).into(),
            })
        }
        #[cfg(not(unix))]
        {
            drop(self);
            Err(io::Error::other(
                "a child process can only write to Laravel Cloud on Unix",
            ))
        }
    }

    /// Clones the stream, so a child process's output and error can both write to it.
    ///
    /// # Errors
    ///
    /// Fails when the stream can't be duplicated.
    pub fn try_clone(&self) -> io::Result<Self> {
        Ok(match self {
            Self::Tcp(stream) => Self::Tcp(stream.try_clone()?),
            #[cfg(unix)]
            Self::Unix(stream) => Self::Unix(stream.try_clone()?),
        })
    }
}

impl Write for Stream {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        match self {
            Self::Tcp(stream) => stream.write(bytes),
            #[cfg(unix)]
            Self::Unix(stream) => stream.write(bytes),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Writes log lines to the socket, so the logger's writer thread can own it. A line that can't be
/// written is dropped rather than failing the writer.
impl Write for Socket {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let _ = self.send(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::io::{BufRead, BufReader};
    use std::net::Shutdown;
    use std::os::unix::net::UnixListener;

    use super::*;

    #[test]
    fn lines_reach_the_socket_and_a_restarted_socket_receives_the_next_line() {
        // macOS `std::env::temp_dir()` paths are long enough to exceed `SUN_LEN` (104 bytes) with a UUID...
        let path = std::path::PathBuf::from(format!("/tmp/laravel-cloud-{}.sock", crate::str::uuid7()));
        let socket = Socket::new(format!("unix://{}", path.display()));

        assert!(socket.send(b"dropped\n").is_err(), "nothing listens yet");

        let listener = UnixListener::bind(&path).unwrap();
        listener.set_nonblocking(true).unwrap();

        for line in ["{\"first\":1}\n", "{\"second\":2}\n"] {
            socket.send(line.as_bytes()).unwrap();

            // The synchronous send has already connected and written the whole line...
            let (peer, _) = listener.accept().expect("each send opens a new connection");
            peer.set_nonblocking(true).unwrap();
            let mut received = String::new();
            BufReader::new(&peer).read_line(&mut received).unwrap();
            assert_eq!(received, line);

            // Closing this descriptor alone won't disconnect a peer inherited by a child process...
            peer.shutdown(Shutdown::Both).unwrap();
        }

        drop(listener);
        let _ = std::fs::remove_file(&path);
        assert!(socket.send(b"{\"dropped\":3}\n").is_err());
    }
}
