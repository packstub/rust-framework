use std::time::Duration;

use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use crate::Application;
use crate::cache;
use crate::config::Env;

fn app() -> Application {
    Application::configure().replace_env(Env::default()).create()
}

async fn hold_lock(lock: cache::Lock, wait: Option<Duration>) -> JoinHandle<()> {
    let (entered, acquired) = oneshot::channel();
    let holder = crate::task::spawn(async move {
        let hold = || async move {
            entered.send(()).unwrap();
            std::future::pending::<crate::Result<()>>().await
        };
        match wait {
            Some(wait) => lock.block(wait).get(hold).await.unwrap(),
            None => lock.get(hold).await.unwrap().unwrap(),
        }
    });

    tokio::time::timeout(Duration::from_secs(5), acquired)
        .await
        .expect("timed out waiting for the lock")
        .expect("the callback acquired the lock");

    holder
}

#[rstest::rstest]
#[case::get(None)]
#[case::block_get(Some(Duration::from_secs(5)))]
#[tokio::test]
async fn a_dropped_get_releases_its_lock_during_graceful_shutdown(#[case] wait: Option<Duration>) {
    let app = app();

    app.scope(async || {
        let lock = cache::lock("reports", Duration::from_secs(60)).unwrap();
        let holder = hold_lock(lock.clone(), wait).await;
        assert!(lock.is_locked().await.unwrap());

        app.begin_shutdown();
        holder.abort();
        let _ = holder.await;

        tokio::time::timeout(Duration::from_secs(5), app.background_finished())
            .await
            .expect("graceful shutdown waits for the dropped lock's release task");

        assert!(!lock.is_locked().await.unwrap());
    })
    .await;
}

#[tokio::test]
async fn a_dropped_lock_does_not_spawn_release_after_cut_off() {
    let app = app();

    app.scope(async || {
        let lock = cache::lock("cutoff", Duration::from_secs(60)).unwrap();
        let holder = hold_lock(lock.clone(), None).await;

        app.cut_off_requests();
        holder.abort();
        let _ = holder.await;

        tokio::time::timeout(Duration::from_secs(5), app.background_finished())
            .await
            .expect("no new background work is admitted after cut-off");

        assert!(
            lock.is_locked().await.unwrap(),
            "after cut-off, no release task is spawned"
        );
    })
    .await;
}
