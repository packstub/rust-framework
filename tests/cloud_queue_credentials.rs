//! Laravel Cloud managed queues sign with the platform role rather than the application's own
//! `AWS_*` environment variables.
//!
//! The AWS SDK reads its ambient credentials from the process environment, so this file is its
//! own test binary, with one test that sets those variables before starting a runtime.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::mpsc;
use std::time::Duration;

use laravel::Application;
use laravel::config::Env;
use laravel::config::queue::{CloudQueue, SqsQueue};
use laravel::queue::{Queueable, job};

#[derive(Queueable)]
struct Ping;

#[job(name = "cloud_credentials.ping")]
impl Ping {
    async fn handle(self) {}
}

#[test]
fn cloud_queues_sign_with_the_platform_role_instead_of_app_aws_keys() {
    let ecs_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let ecs_url = format!("http://{}/creds", ecs_listener.local_addr().unwrap());

    // SAFETY: nothing else runs yet, since this binary has one test and it hasn't started a thread...
    unsafe {
        std::env::set_var("AWS_ACCESS_KEY_ID", "AKIAAPPKEY");
        std::env::set_var("AWS_SECRET_ACCESS_KEY", "app-secret");
        std::env::set_var("AWS_PROFILE", "nonexistent-app-profile");
        std::env::set_var("AWS_CONTAINER_CREDENTIALS_FULL_URI", &ecs_url);
        std::env::set_var("AWS_EC2_METADATA_DISABLED", "true");
    }

    std::thread::spawn(move || {
        let body = r#"{"AccessKeyId":"ASIACLOUDPLATFORM","SecretAccessKey":"platform-secret","Token":"platform-token","Expiration":"2099-01-01T00:00:00Z"}"#;
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        for stream in ecs_listener.incoming().flatten() {
            let mut reader = BufReader::new(stream);
            let mut headers = String::new();
            while !headers.ends_with("\r\n\r\n") && reader.read_line(&mut headers).unwrap_or(0) > 0 {}
            let _ = reader.get_mut().write_all(response.as_bytes());
        }
    });

    let (sqs_url, auth_headers) = fake_sqs();

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    runtime.block_on(async {
        let mut cloud: CloudQueue = serde_json::json!({
            "driver": "cloud",
            "connection": {
                "driver": "sqs",
                "region": "us-east-1",
                "prefix": "https://sqs.us-east-1.amazonaws.com/123456789012",
                "suffix": "-env",
                "queue": "default",
                "credentials": "ecs",
            },
        })
        .to_string()
        .parse()
        .unwrap();
        cloud.connection.endpoint = Some(sqs_url.clone());
        cloud.events = "unix:///nonexistent/cloud-events.sock".into();

        let mut static_cloud: CloudQueue = serde_json::json!({
            "driver": "cloud",
            "connection": {
                "driver": "sqs",
                "region": "us-east-1",
                "prefix": "https://sqs.us-east-1.amazonaws.com/123456789012",
                "queue": "default",
                "key": "AKIAEXPLICIT",
                "secret": "explicit-secret",
            },
        })
        .to_string()
        .parse()
        .unwrap();
        static_cloud.connection.endpoint = Some(sqs_url.clone());
        static_cloud.events = "unix:///nonexistent/cloud-events.sock".into();

        let sqs = SqsQueue::new()
            .region("us-east-1")
            .prefix("https://sqs.us-east-1.amazonaws.com/123456789012")
            .endpoint(&sqs_url);

        let app = Application::configure()
            .replace_env(Env::default())
            .with_config(|config, _| {
                config.queue.default = "cloud".into();
                config.queue.add_connection("cloud", cloud);
                config.queue.add_connection("cloud-static", static_cloud);
                config.queue.add_connection("sqs", sqs);
            })
            .create();

        app.scope(async || {
            Ping.dispatch().await.unwrap();
            Ping.dispatch().on_connection("cloud-static").await.unwrap();
            Ping.dispatch().on_connection("sqs").await.unwrap();
        })
        .await;

        let cloud_auth = auth_headers.recv_timeout(Duration::from_secs(5)).unwrap();
        let static_auth = auth_headers.recv_timeout(Duration::from_secs(5)).unwrap();
        let sqs_auth = auth_headers.recv_timeout(Duration::from_secs(5)).unwrap();

        assert!(
            cloud_auth.contains("Credential=ASIACLOUDPLATFORM/"),
            "cloud queue should sign with platform role credentials, got: {cloud_auth}"
        );
        assert!(
            static_auth.contains("Credential=AKIAEXPLICIT/"),
            "cloud queue with explicit static keys should sign with them, got: {static_auth}"
        );
        assert!(
            sqs_auth.contains("Credential=AKIAAPPKEY/"),
            "regular sqs queue should still sign with ambient AWS_ACCESS_KEY_ID, got: {sqs_auth}"
        );
    });
}

fn fake_sqs() -> (String, mpsc::Receiver<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let body = r#"{"MessageId":"msg-1"}"#;
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/x-amz-json-1.0\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        for stream in listener.incoming().flatten() {
            let mut reader = BufReader::new(stream);
            let mut headers = String::new();
            while !headers.ends_with("\r\n\r\n") && reader.read_line(&mut headers).unwrap_or(0) > 0 {}
            let length = headers
                .lines()
                .find_map(|line| {
                    line.to_ascii_lowercase()
                        .strip_prefix("content-length:")?
                        .trim()
                        .parse()
                        .ok()
                })
                .unwrap_or(0);
            let mut req_body = vec![0; length];
            let _ = reader.read_exact(&mut req_body);
            let auth = headers
                .lines()
                .find(|line| line.to_ascii_lowercase().starts_with("authorization:"))
                .unwrap_or_default()
                .to_owned();
            let _ = reader.get_mut().write_all(response.as_bytes());
            let _ = tx.send(auth);
        }
    });

    (url, rx)
}
