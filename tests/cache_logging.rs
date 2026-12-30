use std::time::Duration;

use laravel::Application;
use laravel::cache;
use laravel::config::Env;
use serde_json::Value;

use crate::support::Lines;

const MINUTE: Duration = Duration::from_secs(60);

fn app() -> Application {
    Application::configure().replace_env(Env::default()).create()
}

pub(crate) fn logged(lines: &Lines, message: &str) -> Vec<Value> {
    lines
        .json()
        .into_iter()
        .filter(|line| line["target"] == "laravel::cache" && line["fields"]["message"] == message)
        .collect()
}

fn keys(lines: &Lines, message: &str) -> Vec<String> {
    logged(lines, message)
        .iter()
        .map(|line| line["fields"]["key"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn reads_log_hits_and_misses_without_values() -> laravel::Result<()> {
    let (lines, _guard) = Lines::capture();
    app()
        .scope(async || {
            cache::get::<String>("user").await?;
            cache::put("user", "Taylor", MINUTE).await?;
            cache::get::<String>("user").await?;
            cache::has("user").await?;
            cache::many::<String>(["user", "missing"]).await?;
            Ok::<_, laravel::Error>(())
        })
        .await?;

    assert_eq!(keys(&lines, "Cache hit"), ["user", "user", "user"]);
    assert_eq!(keys(&lines, "Cache missed"), ["user", "missing"]);
    let hit = &logged(&lines, "Cache hit")[0]["fields"];
    assert_eq!(hit["store"], "memory");
    assert!(hit["duration_ms"].as_f64().is_some());
    assert!(
        !lines.json().iter().any(|line| line.to_string().contains("Taylor")),
        "values aren't logged"
    );
    Ok(())
}

#[tokio::test]
async fn writes_log_each_key_written() -> laravel::Result<()> {
    let (lines, _guard) = Lines::capture();
    app()
        .scope(async || {
            cache::put("user", "Taylor", MINUTE).await?;
            cache::put_many([("a", 1), ("b", 2)], MINUTE).await?;
            assert!(cache::add("claim", true, MINUTE).await?);
            assert!(
                !cache::add("claim", false, MINUTE).await?,
                "a value that isn't added isn't logged"
            );
            cache::increment("a", 1).await?;
            cache::touch("a", MINUTE).await?;
            Ok::<_, laravel::Error>(())
        })
        .await?;

    assert_eq!(keys(&lines, "Cache key written"), ["user", "a", "b", "claim"]);
    let written = &logged(&lines, "Cache key written")[2]["fields"];
    assert_eq!(written["store"], "memory");
    assert_eq!(written["ttl_seconds"], 60);
    Ok(())
}

#[tokio::test]
async fn removals_and_flushes_are_logged() -> laravel::Result<()> {
    let (lines, _guard) = Lines::capture();
    app()
        .scope(async || {
            cache::put("a", 1, MINUTE).await?;
            cache::forget("a").await?;
            cache::forget("missing").await?;
            cache::put("b", 1, MINUTE).await?;
            cache::pull::<i64>("b").await?;
            cache::put("c", 1, Duration::ZERO).await?;
            cache::flush().await
        })
        .await?;

    assert_eq!(keys(&lines, "Cache key forgotten"), ["a", "missing", "b", "c"]);
    let flushed = logged(&lines, "Cache flushed");
    assert_eq!(flushed.len(), 1);
    assert_eq!(flushed[0]["fields"]["store"], "memory");
    Ok(())
}

#[tokio::test]
async fn remember_and_flexible_log_only_the_applications_keys() -> laravel::Result<()> {
    let (lines, _guard) = Lines::capture();
    app()
        .scope(async || {
            cache::remember("users", MINUTE, || async { Ok(vec!["Taylor".to_owned()]) }).await?;
            cache::remember("users", MINUTE, || async { Ok(vec!["Abigail".to_owned()]) }).await?;
            cache::flexible("stats", MINUTE, MINUTE * 2, || async { Ok(1) }).await?;
            cache::flexible("stats", MINUTE, MINUTE * 2, || async { Ok(2) }).await?;
            cache::lock("reports", MINUTE)?.get(|| async { Ok(()) }).await?;
            Ok::<_, laravel::Error>(())
        })
        .await?;

    assert_eq!(keys(&lines, "Cache missed"), ["users", "stats"]);
    assert_eq!(keys(&lines, "Cache hit"), ["users", "stats"]);
    assert_eq!(keys(&lines, "Cache key written"), ["users", "stats"]);
    assert!(keys(&lines, "Cache key forgotten").is_empty());
    Ok(())
}
