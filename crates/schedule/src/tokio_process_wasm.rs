//! `tokio::process` on wasm32 (Cloudflare Workers), where no process can start: the same types,
//! and `spawn` / `status` fail with `Unsupported`. Built on `std::process::Command`, which compiles
//! on wasm32 and refuses to run there.

use std::ffi::OsStr;
use std::io;
use std::path::Path;
use std::process::{ExitStatus, Stdio};

fn unsupported() -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, "processes can't run on Cloudflare Workers")
}

pub struct Command(std::process::Command);

impl Command {
    pub fn new<S: AsRef<OsStr>>(program: S) -> Self {
        Self(std::process::Command::new(program))
    }
    pub fn arg<S: AsRef<OsStr>>(&mut self, arg: S) -> &mut Self {
        self.0.arg(arg);
        self
    }
    pub fn args<I: IntoIterator<Item = S>, S: AsRef<OsStr>>(&mut self, args: I) -> &mut Self {
        self.0.args(args);
        self
    }
    pub fn current_dir<P: AsRef<Path>>(&mut self, dir: P) -> &mut Self {
        self.0.current_dir(dir);
        self
    }
    pub fn env<K: AsRef<OsStr>, V: AsRef<OsStr>>(&mut self, key: K, value: V) -> &mut Self {
        self.0.env(key, value);
        self
    }
    pub fn envs<I, K, V>(&mut self, vars: I) -> &mut Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<OsStr>,
        V: AsRef<OsStr>,
    {
        self.0.envs(vars);
        self
    }
    pub fn env_remove<K: AsRef<OsStr>>(&mut self, key: K) -> &mut Self {
        self.0.env_remove(key);
        self
    }
    pub fn env_clear(&mut self) -> &mut Self {
        self.0.env_clear();
        self
    }
    pub fn stdin<T: Into<Stdio>>(&mut self, cfg: T) -> &mut Self {
        self.0.stdin(cfg);
        self
    }
    pub fn stdout<T: Into<Stdio>>(&mut self, cfg: T) -> &mut Self {
        self.0.stdout(cfg);
        self
    }
    pub fn stderr<T: Into<Stdio>>(&mut self, cfg: T) -> &mut Self {
        self.0.stderr(cfg);
        self
    }
    pub fn kill_on_drop(&mut self, _: bool) -> &mut Self {
        self
    }
    pub fn spawn(&mut self) -> io::Result<Child> {
        Err(unsupported())
    }
    pub async fn status(&mut self) -> io::Result<ExitStatus> {
        Err(unsupported())
    }
}

/// Never constructed: `Command::spawn` always fails.
pub struct Child {
    pub stdin: Option<tokio::io::Sink>,
    pub stdout: Option<tokio::io::Empty>,
    pub stderr: Option<tokio::io::Empty>,
}

impl Child {
    pub fn id(&self) -> Option<u32> {
        None
    }
    pub fn start_kill(&mut self) -> io::Result<()> {
        Err(unsupported())
    }
    pub async fn wait(&mut self) -> io::Result<ExitStatus> {
        Err(unsupported())
    }
}
