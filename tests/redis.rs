#![cfg(feature = "redis")]

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use laravel::Application;
use laravel::config::Env;
use laravel::config::redis::{ConnectionConfig, Redis};
use laravel::redis::client::{self, aio::ConnectionLike};
use laravel::redis::{self, Commands, Message, RedisManager, Subscription};
use laravel::stream::StreamExt;
use laravel::testing::MakesHttpRequests;
use laravel::time::ToSpan;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};

use crate::support::Lines;
pub(crate) use crate::support::redis::{key, server};

fn manager(connections: impl IntoIterator<Item = (&'static str, ConnectionConfig)>) -> RedisManager {
    let mut config = Redis::default();
    config.connections.clear();
    for (name, connection) in connections {
        config.add_connection(name, connection);
    }

    RedisManager::new(&config)
}

#[test]
fn lookups_fail_for_undefined_and_invalid_connections_without_revealing_credentials() {
    let manager = manager([
        (
            "invalid",
            ConnectionConfig::new("redis://app:secret@127.0.0.1:6379/not-a-database"),
        ),
        (
            "sharded",
            ConnectionConfig::cluster(["redis://10.0.0.1:6379"]).database(2),
        ),
    ]);

    let undefined = manager.connection("missing").unwrap_err().to_string();
    let invalid = manager.connection("invalid").unwrap_err().to_string();
    let sharded = manager.connection("sharded").unwrap_err().to_string();
    let default = manager.default_connection().unwrap_err().to_string();

    assert_eq!(undefined, "Redis connection `missing` isn't defined");
    assert!(
        invalid.starts_with("Redis connection `invalid` is invalid"),
        "{invalid}"
    );
    assert!(!invalid.contains("secret"), "{invalid}");
    assert_eq!(
        sharded,
        "Redis connection `sharded` is a cluster, which only has database 0"
    );
    assert_eq!(default, "Redis connection `default` isn't defined");
}

#[tokio::test]
async fn lookups_never_connect_and_the_first_command_reports_the_failure() {
    let manager = manager([("default", ConnectionConfig::new("redis://127.0.0.1:1"))]);

    let mut connection = manager.default_connection().unwrap();
    let error = connection.get("name").await.unwrap_err();

    assert_eq!(connection.name(), "default");
    assert!(error.is_io_error(), "{error:?}");
}

#[tokio::test]
async fn tls_connections_reach_the_handshake() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            drop(socket);
        }
    });
    let manager = manager([("default", ConnectionConfig::new(format!("rediss://127.0.0.1:{port}")))]);

    let error = manager.default_connection().unwrap().ping().await.unwrap_err();

    assert!(error.is_io_error(), "{error:?}");
}

async fn demoted_primary() -> (String, Arc<AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("redis://{}", listener.local_addr().unwrap());
    let connections = Arc::new(AtomicUsize::new(0));
    let accepted = Arc::clone(&connections);
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            let replica = accepted.fetch_add(1, Ordering::SeqCst) == 0;
            tokio::spawn(answer(socket, replica));
        }
    });

    (url, connections)
}

async fn answer(socket: tokio::net::TcpStream, replica: bool) {
    let (reader, mut writer) = socket.into_split();
    let mut reader = tokio::io::BufReader::new(reader);
    while let Some(command) = read_command(&mut reader).await {
        let reply: &[u8] = match command.as_str() {
            "SET" | "INCRBY" if replica => b"-READONLY You can't write against a read only replica.\r\n",
            "INCRBY" => b":1\r\n",
            "LPUSH" => b"-WRONGTYPE Operation against a key holding the wrong kind of value\r\n",
            _ => b"+OK\r\n",
        };
        if writer.write_all(reply).await.is_err() {
            return;
        }
    }
}

async fn read_command(reader: &mut (impl AsyncBufRead + Unpin)) -> Option<String> {
    let mut parts = read_command_args(reader).await?;
    let name = parts.drain(..1).next()?;
    Some(name.to_uppercase())
}

async fn read_command_args(reader: &mut (impl AsyncBufRead + Unpin)) -> Option<Vec<String>> {
    let mut line = String::new();
    reader.read_line(&mut line).await.ok().filter(|&read| read > 0)?;
    let count: usize = line.trim_end().strip_prefix('*')?.parse().ok()?;

    let mut parts = Vec::with_capacity(count);
    for _ in 0..count {
        line.clear();
        reader.read_line(&mut line).await.ok()?;
        let length: usize = line.trim_end().strip_prefix('$')?.parse().ok()?;
        let mut argument = vec![0; length + 2];
        reader.read_exact(&mut argument).await.ok()?;
        parts.push(String::from_utf8_lossy(&argument[..length]).into_owned());
    }

    Some(parts)
}

#[tokio::test]
async fn a_demoted_primary_reconnects_and_repeats_the_writes_it_refused() {
    let (url, connections) = demoted_primary().await;
    let mut connection = manager([("default", ConnectionConfig::new(url))])
        .default_connection()
        .unwrap();

    assert_eq!(connection.incr("visits", 1).await.unwrap(), 1);
    assert_eq!(connections.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn a_write_whose_socket_dropped_isnt_repeated() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("redis://{}", listener.local_addr().unwrap());
    let writes = Arc::new(AtomicUsize::new(0));
    let received = Arc::clone(&writes);
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            let received = Arc::clone(&received);
            tokio::spawn(async move {
                let (reader, mut writer) = socket.into_split();
                let mut reader = tokio::io::BufReader::new(reader);
                while let Some(command) = read_command(&mut reader).await {
                    if command == "SET" {
                        received.fetch_add(1, Ordering::SeqCst);
                        return;
                    }
                    writer.write_all(b"+OK\r\n").await.unwrap();
                }
            });
        }
    });
    let mut connection = manager([("default", ConnectionConfig::new(url))])
        .default_connection()
        .unwrap();

    let error = connection.set("name", "Taylor").await.unwrap_err();

    assert!(error.is_connection_dropped(), "{error:?}");
    assert_eq!(writes.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_write_after_the_server_closed_an_idle_connection_runs_on_a_new_one() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("redis://{}", listener.local_addr().unwrap());
    let writes = Arc::new(AtomicUsize::new(0));
    let received = Arc::clone(&writes);
    tokio::spawn(async move {
        let mut first = true;
        while let Ok((socket, _)) = listener.accept().await {
            let (closes_when_idle, received) = (std::mem::take(&mut first), Arc::clone(&received));
            tokio::spawn(async move {
                let (reader, mut writer) = socket.into_split();
                let mut reader = tokio::io::BufReader::new(reader);
                while let Some(command) = read_command(&mut reader).await {
                    let reply: &[u8] = match command.as_str() {
                        "INCRBY" => {
                            received.fetch_add(1, Ordering::SeqCst);
                            b":1\r\n"
                        }
                        "PING" => b"+PONG\r\n",
                        _ => b"+OK\r\n",
                    };
                    writer.write_all(reply).await.unwrap();
                    if closes_when_idle && command == "SET" {
                        return;
                    }
                }
            });
        }
    });
    let mut connection = manager([("default", ConnectionConfig::new(url))])
        .default_connection()
        .unwrap();
    connection.set("name", "Taylor").await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;

    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(11)).await;
    tokio::time::resume();
    let visits = connection.incr("visits", 1).await;

    assert_eq!(visits.unwrap(), 1);
    assert_eq!(writes.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_connection_that_stops_answering_is_replaced_after_a_timeout() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("redis://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let mut first = true;
        while let Ok((socket, _)) = listener.accept().await {
            if std::mem::take(&mut first) {
                tokio::spawn(async move {
                    let (reader, mut writer) = socket.into_split();
                    let mut reader = tokio::io::BufReader::new(reader);
                    while let Some(command) = read_command(&mut reader).await {
                        if command != "INCRBY" {
                            writer.write_all(b"+OK\r\n").await.unwrap();
                        }
                    }
                });
            } else {
                tokio::spawn(answer(socket, false));
            }
        }
    });
    let mut config = ConnectionConfig::new(url);
    config.response_timeout = Some(Duration::from_millis(100).into());
    let mut connection = manager([("default", config)]).default_connection().unwrap();

    let timed_out = connection.incr("visits", 1).await.unwrap_err();

    assert!(timed_out.is_timeout(), "{timed_out:?}");
    assert_eq!(connection.incr("visits", 1).await.unwrap(), 1);
}

#[tokio::test]
async fn opening_a_subscription_times_out_when_the_server_never_answers() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("redis://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            tokio::spawn(async move {
                let (reader, mut writer) = socket.into_split();
                let mut reader = tokio::io::BufReader::new(reader);
                while let Some(command) = read_command(&mut reader).await {
                    if command != "SUBSCRIBE" {
                        writer.write_all(b"+OK\r\n").await.unwrap();
                    }
                }
            });
        }
    });
    let mut config = ConnectionConfig::new(url);
    config.connect_timeout = Duration::from_millis(200).into();
    let connection = manager([("default", config)]).default_connection().unwrap();

    let opened = tokio::time::timeout(Duration::from_secs(5), connection.subscribe("orders")).await;

    let Ok(Err(error)) = opened else {
        panic!("the subscription didn't time out");
    };
    assert_eq!(error.to_string(), "opening a Redis subscription timed out");
}

#[tokio::test]
async fn commands_are_logged_once_without_their_arguments() {
    let (lines, _guard) = Lines::capture();
    let (url, _connections) = demoted_primary().await;
    let mut connection = manager([("default", ConnectionConfig::new(url))])
        .default_connection()
        .unwrap();

    connection.set("name", "Taylor").await.unwrap();
    connection.incr("visits", 1).await.unwrap();

    let logged: Vec<_> = lines
        .json()
        .into_iter()
        .filter(|line| line["target"] == "laravel::redis")
        .map(|line| line["fields"].clone())
        .collect();
    assert_eq!(logged.len(), 2, "a repeated command is logged once: {logged:#?}");
    assert_eq!(logged[0]["message"], "Redis command executed");
    assert_eq!(logged[0]["connection"], "default");
    assert_eq!(logged[0]["command"], "SET");
    assert_eq!(logged[1]["command"], "INCRBY");
    assert!(!format!("{logged:?}").contains("Taylor"), "arguments aren't logged");

    let (url, _connections) = demoted_primary().await;
    let mut connection = manager([("default", ConnectionConfig::new(url))])
        .default_connection()
        .unwrap();
    connection.lpush("visits", 1).await.unwrap_err();

    let failed = lines.find("Redis command failed");
    assert_eq!(failed["fields"]["command"], "LPUSH");
    assert!(
        failed["fields"]["error"].as_str().unwrap().contains("WRONGTYPE"),
        "{failed}"
    );
}

#[tokio::test]
async fn replacing_a_connection_applies_to_future_lookups_only() {
    let manager = manager([("reports", ConnectionConfig::new("redis://127.0.0.1:6379/1"))]);
    let before = manager.connection("reports").unwrap();

    manager.add_connection("reports", ConnectionConfig::new("redis://127.0.0.1:6379/1").database(2));

    assert_eq!(before.get_db(), 1);
    assert_eq!(manager.connection("reports").unwrap().get_db(), 2);
}

#[tokio::test]
async fn removing_a_connection_unregisters_it_while_existing_handles_keep_working() {
    let (url, _connections) = demoted_primary().await;
    let manager = manager([("tenant", ConnectionConfig::new(url))]);
    let mut before = manager.connection("tenant").unwrap();

    manager.remove_connection("tenant");
    manager.remove_connection("unknown");

    assert_eq!(
        manager.connection("tenant").unwrap_err().to_string(),
        "Redis connection `tenant` isn't defined"
    );
    assert_eq!(before.incr("visits", 1).await.unwrap(), 1);
}

#[tokio::test]
async fn dedicated_connections_and_subscriptions_need_a_single_server() {
    let manager = manager([("sharded", ConnectionConfig::cluster(["redis://127.0.0.1:1"]))]);
    let connection = manager.connection("sharded").unwrap();

    let dedicated = connection.dedicated().await.unwrap_err().to_string();
    let Err(subscription) = connection.subscribe("orders").await else {
        panic!("a cluster connection subscribed");
    };

    assert_eq!(
        dedicated,
        "Redis connection `sharded` is a cluster, which doesn't support dedicated connections"
    );
    assert_eq!(
        subscription.to_string(),
        "Redis connection `sharded` is a cluster, which doesn't support subscriptions"
    );
}

#[tokio::test]
async fn top_level_helpers_run_everyday_commands_on_the_default_connection() {
    use std::collections::{HashMap, HashSet};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("redis://{}", listener.local_addr().unwrap());
    let recorded = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
    let log = Arc::clone(&recorded);
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            let log = Arc::clone(&log);
            tokio::spawn(async move {
                let (reader, mut writer) = socket.into_split();
                let mut reader = tokio::io::BufReader::new(reader);
                while let Some(parts) = read_command_args(&mut reader).await {
                    let name = parts[0].to_uppercase();
                    if name != "CLIENT" && name != "HELLO" && name != "SELECT" {
                        let mut entry = parts.clone();
                        entry[0] = name.clone();
                        log.lock().unwrap().push(entry);
                    }
                    let reply: &[u8] = match name.as_str() {
                        "GET" | "HGET" => b"$6\r\nTaylor\r\n",
                        "SET" | "SETEX" => b"+OK\r\n",
                        "SETNX" | "EXISTS" | "EXPIRE" | "HSET" | "HDEL" | "LPUSH" | "SADD" | "SREM" | "SISMEMBER"
                        | "ZADD" | "ZREM" => b":1\r\n",
                        "DEL" | "RPUSH" | "LLEN" => b":2\r\n",
                        "TTL" => b":299\r\n",
                        "INCRBY" => b":5\r\n",
                        "DECRBY" => b":4\r\n",
                        "HGETALL" => b"*2\r\n$4\r\nname\r\n$6\r\nTaylor\r\n",
                        "LPOP" => b"$1\r\na\r\n",
                        "RPOP" => b"$1\r\nb\r\n",
                        "LRANGE" => b"*2\r\n$1\r\na\r\n$1\r\nb\r\n",
                        "SMEMBERS" => b"*2\r\n$4\r\nrust\r\n$7\r\nlaravel\r\n",
                        "ZRANGE" => b"*2\r\n$5\r\nalice\r\n$3\r\nbob\r\n",
                        "ZSCORE" => b"$4\r\n42.5\r\n",
                        _ => b"+OK\r\n",
                    };
                    if writer.write_all(reply).await.is_err() {
                        return;
                    }
                }
            });
        }
    });

    let app = Application::configure()
        .replace_env(Env::default())
        .with_config(move |config, _| {
            config.redis.add_connection("default", ConnectionConfig::new(url));
        })
        .with_routing(|routing, _| {
            routing.routes(|route| {
                route.get("/commands", || async {
                    assert_eq!(redis::get("name").await?, Some("Taylor".to_owned()));
                    redis::set("name", "Taylor").await?;
                    redis::set_ex("token", "abc", 1.minute()).await?;
                    redis::set_ex("short", "xyz", 250.milliseconds()).await?;
                    assert!(redis::set_nx("lock", "1").await?);
                    assert_eq!(redis::del(&["a", "b"]).await?, 2);
                    assert!(redis::exists("name").await?);
                    assert!(redis::expire("name", 5.minutes()).await?);
                    assert_eq!(redis::ttl("name").await?, client::IntegerReplyOrNoOp::IntegerReply(299));
                    assert_eq!(redis::incr("views", 2).await?, 5);
                    assert_eq!(redis::decr("views", 1).await?, 4);

                    assert_eq!(redis::hget("user:1", "name").await?, Some("Taylor".to_owned()));
                    assert_eq!(redis::hset("user:1", "name", "Taylor").await?, 1);
                    assert_eq!(redis::hdel("user:1", "name").await?, 1);
                    assert_eq!(
                        redis::hgetall("user:1").await?,
                        HashMap::from([("name".to_owned(), "Taylor".to_owned())])
                    );

                    assert_eq!(redis::lpush("queue", "a").await?, 1);
                    assert_eq!(redis::rpush("queue", "b").await?, 2);
                    assert_eq!(redis::lpop("queue").await?, Some("a".to_owned()));
                    assert_eq!(redis::rpop("queue").await?, Some("b".to_owned()));
                    assert_eq!(redis::lrange("queue", 0, -1).await?, vec!["a", "b"]);
                    assert_eq!(redis::llen("queue").await?, 2);

                    assert_eq!(redis::sadd("tags", "rust").await?, 1);
                    assert_eq!(redis::srem("tags", "rust").await?, 1);
                    assert_eq!(
                        redis::smembers("tags").await?,
                        HashSet::from(["rust".to_owned(), "laravel".to_owned()])
                    );
                    assert!(redis::sismember("tags", "rust").await?);

                    assert_eq!(redis::zadd("scores", "alice", 42).await?, 1);
                    assert_eq!(redis::zrem("scores", "alice").await?, 1);
                    assert_eq!(redis::zrange("scores", 0, -1).await?, vec!["alice", "bob"]);
                    assert_eq!(redis::zscore("scores", "alice").await?, Some(42.5));

                    Ok::<_, laravel::Error>("ok")
                });
            });
        })
        .create();

    app.get("/commands").await.assert_ok().assert_see("ok");

    let recorded = recorded.lock().unwrap().clone();
    assert_eq!(
        recorded,
        vec![
            vec!["GET", "name"],
            vec!["SET", "name", "Taylor"],
            vec!["SETEX", "token", "60", "abc"],
            vec!["SETEX", "short", "1", "xyz"],
            vec!["SETNX", "lock", "1"],
            vec!["DEL", "a", "b"],
            vec!["EXISTS", "name"],
            vec!["EXPIRE", "name", "300"],
            vec!["TTL", "name"],
            vec!["INCRBY", "views", "2"],
            vec!["DECRBY", "views", "1"],
            vec!["HGET", "user:1", "name"],
            vec!["HSET", "user:1", "name", "Taylor"],
            vec!["HDEL", "user:1", "name"],
            vec!["HGETALL", "user:1"],
            vec!["LPUSH", "queue", "a"],
            vec!["RPUSH", "queue", "b"],
            vec!["LPOP", "queue"],
            vec!["RPOP", "queue"],
            vec!["LRANGE", "queue", "0", "-1"],
            vec!["LLEN", "queue"],
            vec!["SADD", "tags", "rust"],
            vec!["SREM", "tags", "rust"],
            vec!["SMEMBERS", "tags"],
            vec!["SISMEMBER", "tags", "rust"],
            vec!["ZADD", "scores", "42", "alice"],
            vec!["ZREM", "scores", "alice"],
            vec!["ZRANGE", "scores", "0", "-1"],
            vec!["ZSCORE", "scores", "alice"],
        ]
    );
}

#[tokio::test]
async fn top_level_helpers_report_when_the_default_connection_is_missing() {
    let app = Application::configure()
        .replace_env(Env::default())
        .with_config(|config, _| {
            config.redis.connections.clear();
        })
        .with_routing(|routing, _| {
            routing.routes(|route| {
                route.get("/missing", || async {
                    let message = redis::get("name").await.unwrap_err().to_string();
                    Ok::<_, laravel::Error>(message)
                });
            });
        })
        .create();

    app.get("/missing")
        .await
        .assert_ok()
        .assert_see("Redis connection `default` isn't defined");
}

#[tokio::test]
#[ignore = "requires LARAVEL_TEST_REDIS_URL pointing to a disposable Redis server"]
async fn handlers_run_commands_on_the_default_and_named_connections() {
    let url = server();
    let app = Application::configure()
        .replace_env(Env::default())
        .with_config(move |config, _| {
            config
                .redis
                .add_connection("default", ConnectionConfig::new(url.clone()).database(14));
            config
                .redis
                .add_connection("cache", ConnectionConfig::new(url).database(15));
        })
        .with_routing(|routing, _| {
            routing.routes(|route| {
                route.post("/names/{key}", |key: laravel::routing::Params<String>| async move {
                    redis::default_connection()?.set(key.0.as_str(), "Taylor").await?;
                    Ok::<_, laravel::Error>("stored")
                });
                route.get("/names/{key}", |key: laravel::routing::Params<String>| async move {
                    let default = redis::default_connection()?.get(key.0.as_str()).await?;
                    let cache = redis::connection("cache")?.get(key.0.as_str()).await?;
                    Ok::<_, laravel::Error>(format!("{default:?} {cache:?}"))
                });
            });
        })
        .create();
    let key = key("handlers");

    app.post(format!("/names/{key}")).await.assert_ok().assert_see("stored");
    app.get(format!("/names/{key}"))
        .await
        .assert_ok()
        .assert_see(r#"Some("Taylor") None"#);

    let mut connection = app.resolve::<RedisManager>().await.default_connection().unwrap();
    connection.del(key.as_str()).await.unwrap();
}

#[tokio::test]
#[ignore = "requires LARAVEL_TEST_REDIS_URL pointing to a disposable Redis server"]
async fn a_lost_connection_repeats_safe_commands_but_not_others() {
    let manager = manager([("default", ConnectionConfig::new(server()).database(14))]);
    let mut connection = manager.default_connection().unwrap();
    let (name, visits) = (key("name"), key("visits"));
    connection.set(name.as_str(), "Taylor").await.unwrap();
    let mut admin = connection.dedicated().await.unwrap();
    let mut lose_connection = async |connection: &mut redis::Connection| {
        let id: i64 = client::cmd("CLIENT").arg("ID").query_async(connection).await.unwrap();
        let killed: i64 = client::cmd("CLIENT")
            .arg("KILL")
            .arg("ID")
            .arg(id)
            .query_async(&mut admin)
            .await
            .unwrap();
        assert_eq!(killed, 1);
        tokio::time::sleep(Duration::from_millis(50)).await;
    };

    lose_connection(&mut connection).await;
    assert_eq!(connection.get(name.as_str()).await.unwrap().as_deref(), Some("Taylor"));

    lose_connection(&mut connection).await;
    let error = connection.incr(visits.as_str(), 1).await.unwrap_err();
    assert!(error.is_connection_dropped(), "{error:?}");
    assert_eq!(connection.incr(visits.as_str(), 1).await.unwrap(), 1);

    lose_connection(&mut connection).await;
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(61)).await;
    tokio::time::resume();
    assert_eq!(connection.incr(visits.as_str(), 1).await.unwrap(), 2);

    connection.del(&[name.as_str(), visits.as_str()]).await.unwrap();
}

#[tokio::test]
#[ignore = "requires LARAVEL_TEST_REDIS_URL pointing to a disposable Redis server"]
async fn dedicated_connections_block_without_holding_up_the_shared_connection() {
    let manager = manager([("default", ConnectionConfig::new(server()).database(14))]);
    let mut connection = manager.default_connection().unwrap();
    let mut worker = connection.dedicated().await.unwrap();
    let queue = key("queue");

    let started = Instant::now();
    let (job, ping) = tokio::join!(worker.blpop(queue.as_str(), 1.0), async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let ping = connection.ping().await;
        (ping, started.elapsed())
    });

    assert_eq!(job.unwrap(), None);
    assert!(started.elapsed() >= Duration::from_secs(1));
    assert_eq!(ping.0.unwrap(), "PONG");
    assert!(ping.1 < Duration::from_millis(500), "PING waited {:?}", ping.1);
}

async fn next(messages: &mut Subscription) -> Message {
    let next = tokio::time::timeout(Duration::from_secs(5), messages.next());

    next.await
        .expect("a message within 5 seconds")
        .expect("an open subscription")
}

#[tokio::test]
#[ignore = "requires LARAVEL_TEST_REDIS_URL pointing to a disposable Redis server"]
async fn subscriptions_receive_published_messages() {
    #[derive(Debug, PartialEq, serde::Serialize, serde::Deserialize)]
    struct OrderShipped {
        id: u64,
    }

    let manager = manager([("default", ConnectionConfig::new(server()).database(14))]);
    let connection = manager.default_connection().unwrap();
    let channel = key("orders");
    let mut messages = connection.subscribe(channel.as_str()).await.unwrap();
    let mut matching = connection.psubscribe(format!("{channel}*")).await.unwrap();

    assert_eq!(connection.publish(&channel, OrderShipped { id: 42 }).await.unwrap(), 2);
    connection.publish(&channel, "shipped").await.unwrap();

    let order = next(&mut messages).await;
    let text = next(&mut messages).await;
    let matched = next(&mut matching).await;
    assert_eq!(order.channel(), channel);
    assert_eq!(order.pattern(), None);
    assert_eq!(order.json::<OrderShipped>().unwrap(), OrderShipped { id: 42 });
    assert_eq!(order.text(), r#"{"id":42}"#);
    assert_eq!(text.text(), "shipped");
    assert_eq!(text.body(), b"shipped");
    assert_eq!(matched.channel(), channel);
    assert_eq!(matched.pattern(), Some(format!("{channel}*").as_str()));
}

struct Proxy {
    url: String,
    connections: Arc<Mutex<Vec<tokio::task::AbortHandle>>>,
    refusing: Arc<AtomicBool>,
    accepting: tokio::task::JoinHandle<()>,
}

impl Proxy {
    async fn start() -> Self {
        let upstream = server().trim_start_matches("redis://").trim_end_matches('/').to_owned();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("redis://{}", listener.local_addr().unwrap());
        let connections = Arc::<Mutex<Vec<tokio::task::AbortHandle>>>::default();
        let refusing = Arc::new(AtomicBool::new(false));
        let (open, refused) = (Arc::clone(&connections), Arc::clone(&refusing));
        let accepting = tokio::spawn(async move {
            while let Ok((mut client, _)) = listener.accept().await {
                if refused.load(Ordering::SeqCst) {
                    continue;
                }
                let upstream = upstream.clone();
                let forwarding = tokio::spawn(async move {
                    let mut redis = tokio::net::TcpStream::connect(upstream).await.unwrap();
                    let _ = tokio::io::copy_bidirectional(&mut client, &mut redis).await;
                });
                open.lock().unwrap().push(forwarding.abort_handle());
            }
        });

        Self {
            url,
            connections,
            refusing,
            accepting,
        }
    }

    fn drop_connections(&self, refuse: bool) {
        self.refusing.store(refuse, Ordering::SeqCst);
        for connection in self.connections.lock().unwrap().drain(..) {
            connection.abort();
        }
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        self.accepting.abort();
        self.drop_connections(true);
    }
}

#[tokio::test]
#[ignore = "requires LARAVEL_TEST_REDIS_URL pointing to a disposable Redis server"]
async fn subscriptions_resubscribe_after_a_lost_connection() {
    let proxy = Proxy::start().await;
    let manager = manager([("default", ConnectionConfig::new(proxy.url.clone()))]);
    let (channel, pattern) = (key("orders"), key("users"));
    let messages = manager
        .default_connection()
        .unwrap()
        .subscribe(channel.as_str())
        .await
        .unwrap();
    let matching = manager
        .default_connection()
        .unwrap()
        .psubscribe(format!("{pattern}*"))
        .await
        .unwrap();
    let read_until = |mut messages: Subscription, last: &'static str| {
        tokio::spawn(async move {
            loop {
                let message = messages.next().await.expect("the subscription is open");
                if message.text() == last {
                    return message;
                }
            }
        })
    };
    let (orders, users) = (read_until(messages, "shipped"), read_until(matching, "joined"));

    proxy.drop_connections(false);

    // Publish until both subscriptions are back, since a message sent while they reconnect is lost...
    let publisher = manager.default_connection().unwrap();
    let started = Instant::now();
    while publisher.publish(&channel, "probe").await.unwrap_or(0) == 0
        || publisher.publish(&format!("{pattern}.42"), "probe").await.unwrap_or(0) == 0
    {
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the subscriptions didn't come back"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    publisher.publish(&channel, "shipped").await.unwrap();
    publisher.publish(&format!("{pattern}.42"), "joined").await.unwrap();

    let within = |task| tokio::time::timeout(Duration::from_secs(5), task);
    let order = within(orders).await.unwrap().unwrap();
    let user = within(users).await.unwrap().unwrap();
    assert_eq!(order.channel(), channel);
    assert_eq!(user.channel(), format!("{pattern}.42"));
    assert_eq!(user.pattern(), Some(format!("{pattern}*").as_str()));
}

#[tokio::test]
#[ignore = "requires LARAVEL_TEST_REDIS_URL pointing to a disposable Redis server"]
async fn subscriptions_end_when_they_cant_reconnect_within_30_seconds() {
    let proxy = Proxy::start().await;
    let manager = manager([("default", ConnectionConfig::new(proxy.url.clone()))]);
    let mut messages = manager
        .default_connection()
        .unwrap()
        .subscribe(key("orders").as_str())
        .await
        .unwrap();

    // A paused clock jumps to its next timer whenever the runtime waits, so the time limit is a thread's sleep...
    tokio::time::pause();
    proxy.drop_connections(true);
    let started = tokio::time::Instant::now();
    let (expired, limit) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(10));
        let _ = expired.send(());
    });
    let ended = tokio::select! {
        message = messages.next() => message,
        _ = limit => panic!("the subscription didn't end within 10 real seconds"),
    };

    assert!(ended.is_none(), "the subscription received a message");
    assert!(
        started.elapsed() >= Duration::from_secs(30),
        "it ended after {:?}",
        started.elapsed()
    );
}

#[tokio::test]
#[ignore = "requires LARAVEL_TEST_REDIS_URL pointing to a disposable Redis server"]
async fn transactions_run_in_multi_and_pipelines_do_not() {
    let manager = manager([("default", ConnectionConfig::new(server()).database(14))]);
    let mut connection = manager.default_connection().unwrap();
    let (first, second) = (key("first"), key("second"));

    let (first_count, second_count, client): (i64, i64, String) = connection
        .transaction(|tx| {
            tx.set(first.as_str(), 10).ignore();
            tx.incr(first.as_str(), 1).incr(second.as_str(), 2);
            tx.cmd("CLIENT").arg("INFO");
        })
        .await
        .unwrap();
    let (values, pipelined): (Vec<i64>, String) = connection
        .pipeline(|pipe| {
            pipe.mget(&[first.as_str(), second.as_str()]);
            pipe.cmd("CLIENT").arg("INFO");
        })
        .await
        .unwrap();
    let () = connection
        .pipeline(|pipe| {
            pipe.del(&[first.as_str(), second.as_str()]).ignore();
        })
        .await
        .unwrap();

    assert_eq!((first_count, second_count), (11, 2));
    assert!(client.contains(" flags=x "), "{client}");
    assert_eq!(values, [11, 2]);
    assert!(pipelined.contains(" flags=N "), "{pipelined}");
    assert!(!connection.exists(first.as_str()).await.unwrap());
}

#[tokio::test]
#[ignore = "requires LARAVEL_TEST_REDIS_URL pointing to a disposable Redis server"]
async fn commands_and_scripts_without_methods_run_on_a_connection() {
    let manager = manager([("default", ConnectionConfig::new(server()).database(14))]);
    let mut connection = manager.default_connection().unwrap();
    let (first, second, third) = (key("first"), key("second"), key("third"));

    let () = connection.command("SET").arg(second.as_str()).arg(2).await.unwrap();
    let encoding: String = connection
        .command("OBJECT")
        .arg("ENCODING")
        .arg(second.as_str())
        .await
        .unwrap();
    assert_eq!(encoding, "int");

    let () = connection.command("SCRIPT").arg("FLUSH").await.unwrap();
    let script = "return {redis.call('INCRBY', KEYS[1], ARGV[1]) + redis.call('GET', KEYS[2]), #KEYS, #ARGV}";
    for expected in [12, 22] {
        let (total, keys, args): (i64, i64, i64) = connection
            .eval(script)
            .key(first.as_str())
            .key(vec![second.as_str(), third.as_str()])
            .arg(10)
            .await
            .unwrap();
        assert_eq!((total, keys, args), (expected, 3, 1));
    }

    let failure = connection
        .eval::<()>("return redis.error_reply('nope')")
        .await
        .unwrap_err();
    assert!(failure.to_string().contains("nope"), "{failure}");

    connection.del(&[first.as_str(), second.as_str()]).await.unwrap();
}

#[tokio::test]
#[ignore = "requires LARAVEL_TEST_REDIS_CLUSTER_URL pointing to a node of a disposable Redis Cluster"]
async fn cluster_connections_route_concurrent_commands_across_nodes() {
    let node = std::env::var("LARAVEL_TEST_REDIS_CLUSTER_URL")
        .expect("LARAVEL_TEST_REDIS_CLUSTER_URL points to a cluster node");
    let manager = manager([("default", ConnectionConfig::cluster([node]))]);
    let connection = manager.default_connection().unwrap();
    let keys: Vec<String> = (0..20).map(|_| key("cluster")).collect();

    let writes = keys.iter().map(|key| {
        let mut connection = connection.clone();
        async move { connection.set(key.as_str(), key.as_str()).await }
    });
    for write in futures_util::future::join_all(writes).await {
        write.unwrap();
    }

    let mut connection = connection.clone();
    for key in &keys {
        assert_eq!(
            connection.get(key.as_str()).await.unwrap().as_deref(),
            Some(key.as_str())
        );
        connection.del(key.as_str()).await.unwrap();
    }
}
