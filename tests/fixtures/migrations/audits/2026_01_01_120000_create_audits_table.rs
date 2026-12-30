use laravel::db::Transaction;

pub async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query("CREATE TABLE audits (id INTEGER PRIMARY KEY)").statement().await?;
    Ok(())
}
