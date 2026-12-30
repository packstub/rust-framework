use laravel::db::Connection;

pub async fn migrate(db: &Connection) -> laravel::Result<()> {
    db.query("CREATE TABLE comments (id INTEGER PRIMARY KEY)").statement().await?;
    db.query("INSERT INTO missing (id) VALUES (1)").insert().await?;
    Ok(())
}
