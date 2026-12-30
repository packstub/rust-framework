use laravel::db::{AssertSqlSafe, Driver, Transaction};

pub async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    let id = match tx.driver() {
        Driver::Postgres => "id BIGSERIAL PRIMARY KEY",
        _ => "id INTEGER PRIMARY KEY",
    };
    tx.query(AssertSqlSafe(format!(
        "CREATE TABLE users ({id}, email VARCHAR(255) NOT NULL)"
    )))
    .statement()
    .await?;
    Ok(())
}
