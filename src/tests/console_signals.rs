//! Tests of `console::signals` that need an application.

use std::ffi::OsString;
use std::io;
use std::os::unix::process::ExitStatusExt;
use std::process::{Command as Process, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::Application;
use crate::config::Env;
use crate::console::signals::{Listener, Signal};
use crate::console::{Console, ConsoleInternals as _, clap};
use crate::container::Inject;

#[derive(Default)]
struct Events {
    seen: Mutex<Vec<Signal>>,
    ready: tokio::sync::Notify,
}

#[derive(clap::Parser)]
#[command(name = "signals")]
struct SignalCommand {
    #[arg(long)]
    wait: bool,
    #[arg(long)]
    fail: bool,
}

#[crate::console::command]
impl SignalCommand {
    async fn handle(self, events: Inject<Events>, console: &mut Console) -> crate::Result<()> {
        let observed = events.clone();
        console.trap(
            [Signal::Hangup, Signal::Unix(signal_hook::consts::SIGUSR1)],
            move |signal| {
                assert_eq!(crate::config().app.name, "Signal child");
                assert!(crate::console::commands().find_subcommand("signals").is_some());
                observed.seen.lock().unwrap().push(signal);
                observed.ready.notify_one();
            },
        )?;
        if self.fail {
            return Err(io::Error::other("command failed").into());
        }
        if self.wait {
            events.ready.notify_one();
            std::future::pending::<()>().await;
        }
        signal_hook::low_level::raise(signal_hook::consts::SIGHUP)?;
        signal_hook::low_level::raise(signal_hook::consts::SIGUSR1)?;
        while events.seen.lock().unwrap().len() < 2 {
            events.ready.notified().await;
        }
        Ok(())
    }
}

fn app() -> Application {
    Application::configure()
        .replace_env(Env::default())
        .with_config(|config, _| config.app.name = "Signal child".into())
        .with_services(|services| {
            services.instance(Events::default());
        })
        .with_commands(|commands, _| {
            commands.add::<SignalCommand>();
        })
        .create()
}

// Real signals are confined to child processes, never the test runner...
#[test]
fn os_signal_child() {
    let Ok(case) = std::env::var("LARAVEL_SIGNAL_CHILD") else {
        return;
    };
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let app = app();
        if case == "cancelled" {
            let events = app.resolve::<Events>().await;
            let task = tokio::spawn(async move {
                app.run_command(
                    "child".into(),
                    vec!["signals".into(), "--wait".into()],
                    &mut Console::terminal(),
                )
                .await
            });
            events.ready.notified().await;
            task.abort();
            assert!(task.await.unwrap_err().is_cancelled());
        } else {
            let existing = if case == "shared" {
                Some(Listener::new(Signal::User1).unwrap())
            } else {
                None
            };
            let mut arguments = vec![OsString::from("signals")];
            if case == "failed" {
                arguments.push("--fail".into());
            }
            let code = app
                .run_command("child".into(), arguments, &mut Console::terminal())
                .await;
            assert_eq!(code, u8::from(case == "failed"));
            if case != "failed" {
                let events = app.resolve::<Events>().await;
                let seen = events.seen.lock().unwrap();
                assert!(seen.contains(&Signal::Hangup));
                assert!(seen.contains(&Signal::User1));
            }
            if case == "shared" {
                signal_hook::low_level::raise(signal_hook::consts::SIGUSR1).unwrap();
                let (signal, _listener) = existing.unwrap().receive().await.unwrap();
                assert_eq!(signal, Signal::User1);
            }
        }
    });
    drop(runtime);
    if case != "handled" && case != "shared" {
        signal_hook::low_level::raise(signal_hook::consts::SIGUSR1).unwrap();
        panic!("An untrapped signal must retain its default action");
    }
}

#[test]
fn real_signals_dispatch_and_untrapped_signals_keep_their_default_action() {
    for case in ["handled", "shared", "finished", "failed", "cancelled"] {
        let mut child = Process::new(std::env::current_exe().unwrap())
            .args(["--exact", "tests::console_signals::os_signal_child", "--nocapture"])
            .env("LARAVEL_SIGNAL_CHILD", case)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while child.try_wait().unwrap().is_none() {
            if Instant::now() >= deadline {
                child.kill().unwrap();
                let output = child.wait_with_output().unwrap();
                panic!("Signal child {case} timed out: {output:?}");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let output = child.wait_with_output().unwrap();
        if case == "handled" || case == "shared" {
            assert!(output.status.success(), "{case}: {output:?}");
        } else {
            assert_eq!(
                output.status.signal(),
                Some(signal_hook::consts::SIGUSR1),
                "{case}: {output:?}"
            );
        }
    }
}
