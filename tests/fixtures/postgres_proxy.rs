use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;
use tokio::task::{JoinHandle, JoinSet};

pub(super) struct PostgresProxy {
    pub(super) url: String,
    pub(super) pause_next: Arc<AtomicBool>,
    pub(super) reject_next_savepoint: Arc<AtomicBool>,
    pub(super) started: Arc<Notify>,
    pub(super) release: Arc<Notify>,
    task: JoinHandle<()>,
}

impl PostgresProxy {
    pub(super) async fn new(url: &str) -> laravel::Result<Self> {
        let mut url = url::Url::parse(url)?;
        let host = url.host_str().unwrap_or("localhost").to_owned();
        let port = url.port().unwrap_or(5432);
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        url.set_host(Some("127.0.0.1"))?;
        url.set_port(Some(listener.local_addr()?.port())).unwrap();
        url.query_pairs_mut().append_pair("sslmode", "disable");
        let pause_next = Arc::new(AtomicBool::new(false));
        let reject_next_savepoint = Arc::new(AtomicBool::new(false));
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let task = tokio::spawn({
            let pause_next = Arc::clone(&pause_next);
            let reject_next_savepoint = Arc::clone(&reject_next_savepoint);
            let started = Arc::clone(&started);
            let release = Arc::clone(&release);
            async move {
                let mut connections = JoinSet::new();
                loop {
                    tokio::select! {
                        accepted = listener.accept() => {
                            let Ok((client, _)) = accepted else { break };
                            let host = host.clone();
                            let pause_next = Arc::clone(&pause_next);
                            let reject_next_savepoint = Arc::clone(&reject_next_savepoint);
                            let started = Arc::clone(&started);
                            let release = Arc::clone(&release);
                            connections.spawn(async move {
                                let server = TcpStream::connect((host.as_str(), port)).await?;
                                let (mut client_read, mut client_write) = client.into_split();
                                let (mut server_read, mut server_write) = server.into_split();
                                tokio::select! {
                                    result = async {
                                        let mut buffer = [0; 8192];
                                        loop {
                                            let mut n = client_read.read(&mut buffer).await?;
                                            if n == 0 {
                                                return std::io::Result::Ok(());
                                            }
                                            if reject_next_savepoint.swap(false, Ordering::AcqRel) {
                                                // Corrupt the SQL so PostgreSQL itself aborts the transaction.
                                                let end = 5 + b"SAVEPOINT".len();
                                                if n < end {
                                                    client_read.read_exact(&mut buffer[n..end]).await?;
                                                    n = end;
                                                }
                                                assert_eq!(&buffer[5..end], b"SAVEPOINT");
                                                buffer[5] = b'!';
                                            }
                                            server_write.write_all(&buffer[..n]).await?;
                                        }
                                    } => result,
                                    result = async {
                                        loop {
                                            let mut header = [0; 5];
                                            server_read.read_exact(&mut header).await?;
                                            let length = u32::from_be_bytes(header[1..].try_into().unwrap());
                                            let mut body = vec![0; length as usize - 4];
                                            server_read.read_exact(&mut body).await?;
                                            if header[0] == b'C'
                                                && matches!(body.as_slice(), b"BEGIN\0" | b"SAVEPOINT\0" | b"COMMIT\0" | b"RELEASE\0" | b"ROLLBACK\0")
                                                && pause_next.swap(false, Ordering::AcqRel)
                                            {
                                                started.notify_one();
                                                release.notified().await;
                                            }
                                            client_write.write_all(&header).await?;
                                            client_write.write_all(&body).await?;
                                        }
                                    } => result,
                                }
                            });
                        }
                        _ = connections.join_next(), if !connections.is_empty() => {}
                    }
                }
            }
        });
        Ok(Self {
            url: url.into(),
            pause_next,
            reject_next_savepoint,
            started,
            release,
            task,
        })
    }
}

impl Drop for PostgresProxy {
    fn drop(&mut self) {
        self.task.abort();
    }
}
