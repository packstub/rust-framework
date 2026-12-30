use crate::console::ConsoleInternals as _;

use super::{Log, front, serve};
use crate::console::{Commands, Console, clap, trap_stop};

pub fn register(commands: &mut Commands) {
    commands.add::<Start>();
}

/// Start the Reverb server.
#[derive(clap::Parser)]
#[command(name = "reverb:start")]
struct Start {
    /// The address to listen on, instead of the Reverb configuration's.
    #[arg(long, value_name = "ADDRESS")]
    host: Option<String>,
    /// The port to listen on, instead of the Reverb configuration's.
    #[arg(long, value_name = "PORT")]
    port: Option<u16>,
    /// A path to prefix every route with, instead of the Reverb configuration's.
    #[arg(long, value_name = "PATH")]
    path: Option<String>,
    /// Show each connection, subscription, and message.
    #[arg(long)]
    debug: bool,
}

#[crate::console::command(long_running)]
impl Start {
    async fn handle(self, console: &mut Console) -> crate::Result<u8> {
        use crate::ErrorContext as _;

        if console.is_captured() {
            console.error("the `reverb:start` command requires the application's binary");
            return Ok(1);
        }

        let mut settings = crate::config().reverb.clone();
        settings.host = self.host.unwrap_or(settings.host);
        settings.port = self.port.unwrap_or(settings.port);
        settings.path = self.path.unwrap_or(settings.path);
        if settings.apps.is_empty() {
            console.error(
                "no Reverb application is configured; set `REVERB_APP_ID`, `REVERB_APP_KEY`, and `REVERB_APP_SECRET`",
            );
            return Ok(1);
        }
        if settings
            .apps
            .iter()
            .any(|app| app.id.is_empty() || app.key.is_empty() || app.secret.is_empty())
        {
            console.error("each Reverb application needs an ID, a key, and a secret");
            return Ok(1);
        }

        let front = front();
        let tls = settings
            .tls
            .as_ref()
            .map(|tls| super::tls::config(tls, &crate::config().app.base_path))
            .transpose()?;
        #[cfg(unix)]
        raise_open_file_limit();
        let mut stop = trap_stop(console)?;
        let address = (settings.host.as_str(), settings.port);
        let listener = tokio::net::TcpListener::bind(address)
            .await
            .with_context(|| format!("failed to listen on `{}:{}`", settings.host, settings.port))?;
        let local = listener.local_addr()?;
        let (log, mut activities) = if self.debug {
            let (log, activities) = Log::new();
            (log, Some(activities))
        } else {
            (Log::default(), None)
        };
        let path = match settings.path.trim_matches('/') {
            "" => String::new(),
            path => format!("/{path}"),
        };

        let scheme = if tls.is_some() { "wss" } else { "ws" };
        console.info(format!(
            "Reverb running at `{scheme}://{local}{path}`. Press Ctrl+C to stop."
        ));

        let server = serve(listener, &settings, &front, tls, log, async move {
            let _ = stop.wait_for(|stopped| *stopped).await;
        });
        let mut server = std::pin::pin!(server);
        loop {
            tokio::select! {
                result = &mut server => {
                    result?;
                    break;
                }
                Some(activity) = async { activities.as_mut()?.recv().await } => {
                    if activity.is_failure() {
                        console.warn(activity.to_string());
                    } else {
                        console.info(activity.to_string());
                    }
                }
            }
        }

        Ok(0)
    }
}

/// Raises the process's limit on open files as far as the system allows, since every connection
/// holds one. Systems often start processes with a limit of 1024 or fewer.
#[cfg(unix)]
fn raise_open_file_limit() {
    // SAFETY: both calls only read and write the limit on this stack...
    unsafe {
        let mut limit: libc::rlimit = std::mem::zeroed();
        if libc::getrlimit(libc::RLIMIT_NOFILE, &raw mut limit) != 0 {
            return;
        }
        // macOS refuses a limit above `OPEN_MAX`, whatever the hard limit...
        let most = if cfg!(target_os = "macos") {
            limit.rlim_max.min(10_240)
        } else {
            limit.rlim_max
        };
        if limit.rlim_cur < most {
            limit.rlim_cur = most;
            libc::setrlimit(libc::RLIMIT_NOFILE, &raw const limit);
        }
    }
}
