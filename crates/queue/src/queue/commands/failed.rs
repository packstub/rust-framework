use crate::console::ConsoleInternals as _;

use comfy_table::Cell;
use serde_json::Value;

use crate::Result;
use crate::console::markup::clean;
use crate::console::{Commands, Console, clap};
use crate::container::Inject;
use crate::queue::QueueManager;
use crate::queue::database::FailedJob;
#[cfg(feature = "sqs")]
use crate::queue::retry::requeue;
use crate::queue::retry::{not_kept, retry_job};

pub(super) fn register(commands: &mut Commands) {
    commands
        .add::<ListFailed>()
        .add::<Retry>()
        .add::<Forget>()
        .add::<Flush>();
}

/// List failed queue jobs.
#[derive(clap::Parser)]
#[command(name = "queue:failed")]
struct ListFailed;

#[crate::console::command]
impl ListFailed {
    async fn handle(self, manager: Inject<QueueManager>, console: &mut Console) -> Result<()> {
        let Some(failed) = manager.failed()? else {
            console.warn(NOT_KEPT);
            return Ok(());
        };
        let jobs = failed.all().await?;
        if jobs.is_empty() {
            console.info("No failed jobs found.");
            return Ok(());
        }

        console.listing(
            vec!["ID", "Queue", "Job", "Failed at"],
            jobs.iter().map(|job| {
                vec![
                    Cell::new(job.id),
                    Cell::new(format!("{}:{}", job.connection, job.queue)),
                    Cell::new(job_name(job)),
                    Cell::new(failed_at(job)),
                ]
            }),
        );
        Ok(())
    }
}

/// Retry failed queue jobs.
#[derive(clap::Parser)]
#[command(name = "queue:retry")]
struct Retry {
    /// The failed jobs' IDs, `all`, or a Laravel Cloud URL for failed jobs it kept.
    #[arg(required = true)]
    ids: Vec<String>,
}

#[crate::console::command]
impl Retry {
    async fn handle(self, manager: Inject<QueueManager>, console: &mut Console) -> Result<u8> {
        #[cfg(feature = "sqs")]
        let (urls, ids): (Vec<String>, Vec<String>) = self.ids.into_iter().partition(|id| id.starts_with("https://"));
        #[cfg(not(feature = "sqs"))]
        let ids = self.ids;
        let mut failing = false;
        #[cfg(feature = "sqs")]
        for url in &urls {
            failing |= !retry_from_cloud(&manager, url, console).await;
        }
        #[cfg(feature = "sqs")]
        if ids.is_empty() && !urls.is_empty() {
            return Ok(u8::from(failing));
        }

        let Some(failed) = manager.failed()? else {
            return Err(not_kept());
        };
        let jobs: Vec<_> = if ids.iter().any(|id| id == "all") {
            let jobs = failed.all().await?;
            if jobs.is_empty() {
                console.info("No failed jobs found.");
            }
            jobs.into_iter().rev().map(Ok).collect()
        } else {
            let mut jobs = Vec::new();
            for id in &ids {
                jobs.push(match id.parse() {
                    Ok(parsed) => failed.find(parsed).await?.ok_or_else(|| id.clone()),
                    Err(_) => Err(id.clone()),
                });
            }
            jobs
        };

        for job in jobs {
            let job = match job {
                Ok(job) => job,
                Err(id) => {
                    console.error(format!("no failed job has the ID `{id}`"));
                    failing = true;
                    continue;
                }
            };
            failing |= !report_retry(job.id, &retry_job(&manager, &failed, &job).await, console);
        }

        Ok(u8::from(failing))
    }
}

#[cfg(feature = "sqs")]
async fn retry_from_cloud(manager: &QueueManager, url: &str, console: &mut Console) -> bool {
    use crate::queue::cloud::{Events, dashboard};

    let Some(cloud) = manager.cloud() else {
        console.error(format!("no failed job has the ID `{url}`"));
        return false;
    };
    let jobs = match dashboard::jobs(url).await {
        Ok(jobs) => jobs,
        Err(error) => {
            console.error(clean(&error.to_string()));
            return false;
        }
    };
    if jobs.is_empty() {
        console.error(format!("no failed jobs were found at `{url}`"));
        return false;
    }

    let events = Events::new(&cloud.events);
    let mut retried = true;
    for job in jobs {
        let requeued = requeue(manager, &job.connection, &job.queue, &job.payload).await;
        if requeued.is_ok() {
            events.retried(&job).await;
        }
        retried &= report_retry(&job.id, &requeued, console);
    }

    retried
}

fn report_retry(id: impl std::fmt::Display, retried: &Result<()>, console: &mut Console) -> bool {
    match retried {
        Ok(()) => console.success(format!("Failed job `{id}` retried.")),
        Err(error) => console.error(format!(
            "failed job `{id}` couldn't be retried: {}",
            clean(&error.to_string())
        )),
    }

    retried.is_ok()
}

/// Delete a failed queue job.
#[derive(clap::Parser)]
#[command(name = "queue:forget")]
struct Forget {
    /// The failed job's ID.
    id: String,
}

#[crate::console::command]
impl Forget {
    async fn handle(self, manager: Inject<QueueManager>, console: &mut Console) -> Result<u8> {
        let Some(failed) = manager.failed()? else {
            return Err(not_kept());
        };
        let forgotten = match self.id.parse() {
            Ok(id) => failed.forget(id).await?,
            Err(_) => false,
        };
        if !forgotten {
            console.error(format!("no failed job has the ID `{}`", self.id));
            return Ok(1);
        }

        console.success(format!("Failed job `{}` deleted.", self.id));
        Ok(0)
    }
}

/// Delete failed queue jobs.
#[derive(clap::Parser)]
#[command(name = "queue:flush")]
struct Flush {
    /// Only delete jobs that failed more than this many hours ago.
    #[arg(long, value_name = "HOURS")]
    hours: Option<u32>,
}

#[crate::console::command]
impl Flush {
    async fn handle(self, manager: Inject<QueueManager>, console: &mut Console) -> Result<()> {
        let Some(failed) = manager.failed()? else {
            console.warn(NOT_KEPT);
            return Ok(());
        };
        let deleted = failed.flush(self.hours.map(super::hours_ago)).await?;

        match deleted {
            0 => console.info("No failed jobs found."),
            1 => console.success("1 failed job deleted."),
            deleted => console.success(format!("{deleted} failed jobs deleted.")),
        }
        Ok(())
    }
}

const NOT_KEPT: &str = "Failed jobs aren't kept. `config.queue.failed` is `FailedJobs::Discard`.";

fn job_name(job: &FailedJob) -> String {
    serde_json::from_str::<Value>(&job.payload)
        .ok()
        .and_then(|payload| {
            let name = payload.get("display_name").or_else(|| payload.get("job"))?;
            Some(crate::console::theme::type_label(name.as_str()?).to_owned())
        })
        .unwrap_or_default()
}

fn failed_at(job: &FailedJob) -> String {
    job.failed_at
        .to_zoned_datetime(crate::now().time_zone().clone())
        .strftime("%Y-%m-%d %H:%M:%S")
        .to_string()
}
