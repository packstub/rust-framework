//! Exporting traces over OTLP to the endpoint the `OTEL_*` variables configure.
//!
//! Installing the logger sets the process's subscriber, and the exporter's HTTP client needs the
//! process's TLS crypto provider, so this file is its own test binary, with one test.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::mpsc;
use std::time::Duration;

use laravel::Application;
use laravel::config::Env;

#[test]
fn the_logger_exports_to_the_configured_otlp_endpoint() {
    // SAFETY: nothing else runs yet, since this binary has one test and it hasn't started a thread...
    unsafe {
        std::env::set_var("OTEL_SERVICE_NAME", "process-service");
        std::env::set_var("OTEL_RESOURCE_ATTRIBUTES", "process.only=leaked");
    }
    let (collector, export) = collector();
    let app = Application::configure()
        .replace_env(Env::from_iter([
            ("LOG_LEVEL", "warn"),
            ("OTEL_EXPORTER_OTLP_ENDPOINT", collector.as_str()),
            (
                "OTEL_EXPORTER_OTLP_TRACES_HEADERS",
                "x-api-key=secret,x-discount=50%2541",
            ),
            (
                "OTEL_RESOURCE_ATTRIBUTES",
                "service.name=billing,deployment.environment.name=production",
            ),
            ("OTEL_TRACES_SAMPLER", "always_on"),
        ]))
        .create();

    let logs = app.init_logging().expect("the logger installs");
    tracing::info_span!(target: "app", "checkout").in_scope(|| {});
    drop(logs);

    let (headers, body) = export
        .recv_timeout(Duration::from_secs(10))
        .expect("the spans are exported as the logger stops");
    assert!(headers.contains("x-api-key: secret\r\n"), "{headers}");
    assert!(
        headers.contains("x-discount: 50%41\r\n"),
        "a header's value is decoded once: {headers}"
    );
    let body = String::from_utf8_lossy(&body);
    for expected in [
        "checkout",
        "billing",
        "deployment.environment.name",
        "production",
        "telemetry.sdk.name",
    ] {
        assert!(body.contains(expected), "the export includes `{expected}`");
    }
    for leaked in ["process-service", "process.only"] {
        assert!(
            !body.contains(leaked),
            "the resource comes from the application's environment, not the process's: `{leaked}`"
        );
    }
}

/// A collector that answers one export, and sends its headers and body.
fn collector() -> (String, mpsc::Receiver<(String, Vec<u8>)>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream);
        let mut headers = String::new();
        while !headers.ends_with("\r\n\r\n") && reader.read_line(&mut headers).unwrap() > 0 {}
        let length = headers
            .lines()
            .find_map(|line| line.to_ascii_lowercase().strip_prefix("content-length: ")?.parse().ok())
            .unwrap_or(0);
        let mut body = vec![0; length];
        reader.read_exact(&mut body).unwrap();
        reader
            .get_mut()
            .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
            .unwrap();
        let _ = sender.send((headers, body));
    });

    (url, receiver)
}
