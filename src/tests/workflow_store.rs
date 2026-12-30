//! The database workflow store's test, which needs an application.

#![cfg(feature = "database-sqlite")]

use crate::context::{Context, Internals};
use crate::workflow::Manager;
use crate::workflow::store_contract::contract;

mod schema {
    crate::workflow::tables!();
}

#[tokio::test]
async fn the_database_store_keeps_the_contract() {
    let directory = tempfile::tempdir().unwrap();
    let url = format!("sqlite://{}?mode=rwc", directory.path().join("store.sqlite").display());
    let app = crate::Application::configure()
        .replace_env(crate::config::Env::default())
        .with_config(move |config, _| {
            config.database.default = "primary".into();
            config
                .database
                .connections
                .insert("primary".into(), crate::config::database::ConnectionConfig::new(url));
        })
        .create();

    app.scope(async || {
        let connection = crate::db::default_connection().unwrap();
        connection.transaction(schema::migrate).await.unwrap();
        let store = Manager::of(Context::expect("a test").services()).store().unwrap();

        contract(&*store).await;
    })
    .await;
}
