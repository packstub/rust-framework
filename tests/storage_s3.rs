//! Run against a disposable S3-compatible server with `LARAVEL_TEST_S3_ENDPOINT` set.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use aws_sdk_s3::{
    Client,
    config::{BehaviorVersion, Credentials, Region},
};
use aws_smithy_http_client::tls::{Provider, rustls_provider::CryptoMode};
use axum::http::{HeaderMap, Method, Uri};
use bytes::Bytes;
use futures_util::{StreamExt, TryStreamExt, stream};
use laravel::config::filesystems::{Filesystems, LaravelCloudDisk, ReadThroughDisk, S3Credentials, S3Disk};
use laravel::storage::StorageManager;
use laravel::time::ToSpan;

#[tokio::test]
#[ignore = "requires a disposable S3 server with storage-test / storage-test-secret credentials"]
async fn s3_and_laravel_cloud_buckets_stream_transfer_paginate_and_sign_without_acls() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let endpoint =
        std::env::var("LARAVEL_TEST_S3_ENDPOINT").expect("set LARAVEL_TEST_S3_ENDPOINT to a disposable server");
    let client = Client::from_conf(
        aws_sdk_s3::Config::builder()
            .behavior_version(BehaviorVersion::latest())
            .http_client(
                aws_smithy_http_client::Builder::new()
                    .tls_provider(Provider::Rustls(CryptoMode::AwsLc))
                    .build_https(),
            )
            .region(Region::new("us-east-1"))
            .credentials_provider(Credentials::new(
                "storage-test",
                "storage-test-secret",
                None,
                None,
                "test",
            ))
            .endpoint_url(&endpoint)
            .force_path_style(true)
            .build(),
    );
    // The Laravel Cloud driver signs its own requests, so the server checks its signatures too...
    for laravel_cloud in [false, true] {
        let prefix = format!("laravel-{}", ulid::Ulid::generate().to_string().to_lowercase());
        let buckets = [format!("{prefix}-a"), format!("{prefix}-b")];
        for bucket in &buckets {
            client.create_bucket().bucket(bucket).send().await.unwrap();
        }
        let mut config = Filesystems::default();
        for (name, bucket) in ["a", "b"].into_iter().zip(&buckets) {
            if laravel_cloud {
                let mut disk = LaravelCloudDisk::new(bucket, &endpoint, "storage-test", "storage-test-secret");
                disk.region = "us-east-1".into();
                config.add_disk(name, disk);
            } else {
                let mut disk = S3Disk::new(bucket, "us-east-1").prefix(format!("/team one/{name}/"));
                disk.endpoint = Some(endpoint.clone());
                disk.path_style = true;
                disk.credentials = Some(S3Credentials {
                    access_key: "storage-test".into(),
                    secret_key: "storage-test-secret".into(),
                    session_token: None,
                });
                config.add_disk(name, disk);
            }
        }
        let root = tempfile::tempdir().unwrap();
        let manager = StorageManager::new(&config, root.path());
        let source = manager.disk("a").unwrap();
        let destination = manager.disk("b").unwrap();
        assert!(!source.exists("missing").await.unwrap());
        assert!(
            source
                .get("missing")
                .await
                .unwrap_err()
                .is::<laravel::storage::NotFound>()
        );
        source.put("hello.txt", "hello").await.unwrap();
        if !laravel_cloud {
            let config = S3Disk::new(&buckets[0], "us-east-1")
                .endpoint(&endpoint)
                .path_style()
                .credentials("storage-test", "storage-test-secret");
            let bucket = manager.build(config.clone()).unwrap();
            let sibling = manager.build(config.prefix("team one/ab")).unwrap();
            assert_eq!(bucket.get("team one/a/hello.txt").await.unwrap(), "hello");
            assert!(
                source
                    .move_to_disk_as(&bucket, "hello.txt", "team one/a/hello.txt")
                    .await
                    .unwrap_err()
                    .is::<laravel::storage::InvalidPath>()
            );
            source.move_to_disk(&sibling, "hello.txt").await.unwrap();
            assert!(!source.exists("hello.txt").await.unwrap());
            assert_eq!(bucket.get("team one/ab/hello.txt").await.unwrap(), "hello");
            sibling.move_to_disk(&source, "hello.txt").await.unwrap();

            bucket.put("team one/ab/other", "outside").await.unwrap();
            source.make_directory("docs").await.unwrap();
            source.put("docs/report.txt", "report").await.unwrap();
            assert_eq!(source.directories("").try_collect::<Vec<_>>().await.unwrap(), ["docs"]);
            assert_eq!(
                source.files("docs").try_collect::<Vec<_>>().await.unwrap(),
                ["docs/report.txt"]
            );
            source.delete_directory("docs").await.unwrap();
            assert!(!source.directory_exists("docs").await.unwrap());
            assert_eq!(
                source.all_files("").try_collect::<Vec<_>>().await.unwrap(),
                ["hello.txt"]
            );
            bucket.delete("team one/ab/other").await.unwrap();
        }
        assert_eq!(
            source.mime_type("hello.txt").await.unwrap().as_deref(),
            Some("text/plain")
        );

        let chunks = [
            Bytes::from(vec![b'a'; 8 * 1024 * 1024]),
            Bytes::from_static(b"distinct tail"),
        ];
        source
            .write_stream(
                "nested/a + résumé.bin",
                stream::iter(chunks.clone().into_iter().map(Ok::<_, std::io::Error>)),
            )
            .await
            .unwrap();
        assert_eq!(
            source.size("nested/a + résumé.bin").await.unwrap(),
            8 * 1024 * 1024 + 13
        );
        source
            .copy_to_disk_as(&destination, "nested/a + résumé.bin", "copied.bin")
            .await
            .unwrap();
        assert!(source.exists("nested/a + résumé.bin").await.unwrap());
        let copied = destination.get_with_limit("copied.bin", 9 * 1024 * 1024).await.unwrap();
        assert_eq!(&copied[..8 * 1024 * 1024], chunks[0].as_ref());
        assert_eq!(&copied[8 * 1024 * 1024..], b"distinct tail");
        let disk = destination.clone();
        let app = laravel::Application::configure()
            .replace_env(laravel::config::Env::default())
            .with_routing(move |routing, _| {
                routing.api(move |route| {
                    route.get("/file", move || {
                        let disk = disk.clone();
                        async move { disk.response("copied.bin") }
                    });
                });
            })
            .create();
        use laravel::testing::MakesHttpRequests;
        let response = app.get("/api/file").header("range", "bytes=8388608-").await;
        response
            .assert_status(206)
            .assert_header("content-range", "bytes 8388608-8388620/8388621");
        assert_eq!(response.text(), "distinct tail");
        source
            .move_to_disk_as(&destination, "nested/a + résumé.bin", "moved.bin")
            .await
            .unwrap();
        assert!(!source.exists("nested/a + résumé.bin").await.unwrap());
        assert_eq!(
            destination.get_with_limit("moved.bin", 9 * 1024 * 1024).await.unwrap(),
            copied
        );

        let upload = source
            .temporary_upload_url_with_type("direct.txt", Duration::from_secs(60), "text/plain")
            .await
            .unwrap();
        let rejected = reqwest::Client::new()
            .put(&upload.url)
            .header("content-type", "text/html")
            .body("wrong type")
            .send()
            .await
            .unwrap();
        assert_eq!(rejected.status(), 403);
        reqwest::Client::new()
            .put(upload.url)
            .headers(upload.headers)
            .body("direct upload")
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
        let download = source
            .download("direct.txt")
            .unwrap()
            .name("Q1 & Q2.csv")
            .content_type("text/csv")
            .temporary_url(Duration::from_secs(60))
            .await
            .unwrap();
        assert_eq!(source.get("direct.txt").await.unwrap(), "direct upload");
        let response = reqwest::get(download).await.unwrap().error_for_status().unwrap();
        assert_eq!(response.headers()["content-type"], "text/csv");
        assert_eq!(
            response.headers()["content-disposition"],
            "attachment; filename=\"Q1 & Q2.csv\""
        );
        assert_eq!(response.text().await.unwrap(), "direct upload");

        stream::iter(0..1003)
            .map(|index| {
                let source = source.clone();
                async move {
                    source.put(&format!("pages/{index:04}"), "x").await.unwrap();
                }
            })
            .buffer_unordered(16)
            .collect::<Vec<_>>()
            .await;
        let mut paths: Vec<String> = source.all_files("pages").try_collect().await.unwrap();
        paths.sort();
        assert_eq!(paths.len(), 1003);
        assert_eq!(paths.first().unwrap(), "pages/0000");
        assert_eq!(paths.last().unwrap(), "pages/1002");

        let failed = stream::iter([
            Ok(Bytes::from(vec![b'z'; 8 * 1024 * 1024])),
            Err(std::io::Error::other("source failed")),
        ]);
        assert!(source.write_stream("interrupted", failed).await.is_err());
        assert!(!source.exists("interrupted").await.unwrap());
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if client
                    .list_multipart_uploads()
                    .bucket(&buckets[0])
                    .send()
                    .await
                    .unwrap()
                    .uploads()
                    .is_empty()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("failed multipart upload should be aborted");

        for disk in [&source, &destination] {
            let files: Vec<String> = disk.all_files("").try_collect().await.unwrap();
            disk.delete_many(files).await.unwrap();
        }
        for bucket in &buckets {
            client.delete_bucket().bucket(bucket).send().await.unwrap();
        }
    }
}

#[tokio::test]
async fn aws_urls_follow_the_bucket_addressing_style() {
    let mut config = Filesystems::default();
    config.add_disk("virtual", S3Disk::new("reports", "eu-west-1"));
    let mut path_style = S3Disk::new("my.reports", "eu-west-1");
    path_style.path_style = true;
    config.add_disk("path", path_style);
    let root = tempfile::tempdir().unwrap();
    let manager = StorageManager::new(&config, root.path());

    assert_eq!(
        manager.disk("virtual").unwrap().url("a b.pdf").await.unwrap(),
        "https://reports.s3.eu-west-1.amazonaws.com/a%20b.pdf"
    );
    assert_eq!(
        manager.disk("path").unwrap().url("a b.pdf").await.unwrap(),
        "https://s3.eu-west-1.amazonaws.com/my.reports/a%20b.pdf"
    );
}

#[tokio::test]
async fn aws_prefix_applies_to_public_and_signed_urls() {
    use laravel::config::Env;
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let env = Env::from_iter([("AWS_BUCKET", "reports"), ("AWS_PREFIX", "/team one//./2026/")]);
    let config = S3Disk::from_env(&env).credentials("test", "test-secret").path_style();
    let root = tempfile::tempdir().unwrap();
    let manager = StorageManager::new(&Filesystems::default(), root.path());
    assert!(manager.build(config.clone().prefix("a/../b")).is_err());
    let disk = manager.build(config.clone()).unwrap();
    assert_eq!(
        disk.url("a b.pdf").await.unwrap(),
        "https://s3.us-east-1.amazonaws.com/reports/team%20one/2026/a%20b.pdf"
    );
    let cdn = manager
        .build(config.public_url("https://cdn.example.com/docs/"))
        .unwrap();
    assert_eq!(
        cdn.url("a b.pdf").await.unwrap(),
        "https://cdn.example.com/docs/team%20one/2026/a%20b.pdf"
    );
    let expires = Duration::from_secs(60);
    let upload = cdn.temporary_upload_url("a b.pdf", expires).await.unwrap();
    assert!(!upload.headers.contains_key("x-amz-acl"));
    for url in [upload.url, cdn.temporary_url("a b.pdf", expires).await.unwrap()] {
        assert!(url.contains("/reports/team%20one/2026/a%20b.pdf?"), "{url}");
    }
}

#[tokio::test]
async fn write_options_apply_to_every_request_that_creates_an_object() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&requests);
    let server = axum::Router::new().fallback(move |method: Method, uri: Uri, headers: HeaderMap| {
        let query = uri.query().unwrap_or_default().to_owned();
        recorded.lock().unwrap().push((method, query.clone(), headers));
        async move {
            let body = if query.contains("uploads") {
                "<InitiateMultipartUploadResult><UploadId>1</UploadId></InitiateMultipartUploadResult>"
            } else if query.contains("uploadId") {
                "<CompleteMultipartUploadResult></CompleteMultipartUploadResult>"
            } else {
                "<CopyObjectResult></CopyObjectResult>"
            };
            ([("etag", "\"1\"")], body)
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, server).await.unwrap() });
    let root = tempfile::tempdir().unwrap();
    let disk = StorageManager::new(&Filesystems::default(), root.path())
        .build(
            S3Disk::new("uploads", "us-east-1")
                .endpoint(endpoint)
                .path_style()
                .credentials("storage-test", "storage-test-secret")
                .server_side_encryption("aws:kms")
                .kms_key_id("alias/uploads")
                .bucket_key_enabled()
                .storage_class("STANDARD_IA"),
        )
        .unwrap();
    let assert_write_options = |headers: &HeaderMap| {
        assert_eq!(headers["x-amz-server-side-encryption"], "aws:kms");
        assert_eq!(headers["x-amz-server-side-encryption-aws-kms-key-id"], "alias/uploads");
        assert_eq!(headers["x-amz-server-side-encryption-bucket-key-enabled"], "true");
        assert_eq!(headers["x-amz-storage-class"], "STANDARD_IA");
    };

    disk.put("small.txt", "small").await.unwrap();
    disk.put("large.bin", vec![0; 8 * 1024 * 1024]).await.unwrap();
    disk.copy("small.txt", "copy.txt").await.unwrap();

    let requests = std::mem::take(&mut *requests.lock().unwrap());
    let [put, start, _part, _complete, _head, copy] = requests.as_slice() else {
        panic!("unexpected requests: {requests:?}");
    };
    assert!(start.1.contains("uploads"));
    assert!(copy.2.contains_key("x-amz-copy-source"));
    for (_, _, headers) in [put, start, copy] {
        assert_write_options(headers);
    }

    let upload = disk
        .temporary_upload_url("direct.txt", Duration::from_secs(60))
        .await
        .unwrap();
    assert_write_options(&upload.headers);
}

#[tokio::test]
async fn s3_buckets_share_the_disks_client_and_prefix() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let mut config = Filesystems::default();
    config.add_disk(
        "uploads",
        S3Disk::new("acme-uploads", "eu-west-1")
            .prefix("/team/")
            .credentials("storage-test", "storage-test-secret")
            .timeout(30.seconds()),
    );
    config.add_disk("migrating", ReadThroughDisk::new("uploads", "local"));
    let root = tempfile::tempdir().unwrap();
    let manager = StorageManager::new(&config, root.path());

    for name in ["uploads", "migrating"] {
        let bucket = manager.disk(name).unwrap().s3_bucket().await.unwrap();
        let config = bucket.client.config();

        assert_eq!(bucket.bucket, "acme-uploads");
        assert_eq!(bucket.key("photos//hero.jpg").unwrap(), "team/photos/hero.jpg");
        assert!(
            bucket
                .key("../hero.jpg")
                .unwrap_err()
                .is::<laravel::storage::InvalidPath>()
        );
        assert_eq!(config.region().unwrap().as_ref(), "eu-west-1");
        assert_eq!(
            config.timeout_config().unwrap().operation_attempt_timeout(),
            Some(Duration::from_secs(30))
        );
    }

    let error = manager.disk("local").unwrap().s3_bucket().await.unwrap_err();
    assert_eq!(
        error.to_string(),
        "unsupported storage operation: only an S3 disk that isn't faked has an S3 bucket"
    );
}

#[tokio::test]
async fn backend_errors_name_the_operation_and_the_object() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let mut disk = S3Disk::new("reports", "us-east-1");
    disk.endpoint = Some("http://127.0.0.1:9".into());
    disk.path_style = true;
    disk.credentials = Some(S3Credentials {
        access_key: "storage-test".into(),
        secret_key: "storage-test-secret".into(),
        session_token: None,
    });
    let mut config = Filesystems::default();
    config.add_disk("unreachable", disk);
    config.add_disk(
        "unreachable-cloud",
        LaravelCloudDisk::new("reports", "http://127.0.0.1:9", "storage-test", "storage-test-secret"),
    );
    let root = tempfile::tempdir().unwrap();
    let manager = StorageManager::new(&config, root.path());

    for (name, scheme) in [("unreachable", "s3"), ("unreachable-cloud", "laravel-cloud")] {
        let disk = manager.disk(name).unwrap();
        let errors = [
            ("write", disk.put("q3/summary.txt", "x").await.unwrap_err()),
            ("read", disk.get("q3/summary.txt").await.unwrap_err()),
        ];

        for (operation, error) in errors {
            let message = format!("{error:#}");
            assert!(
                message.starts_with(&format!("can't {operation} `{scheme}://reports/q3/summary.txt`: ")),
                "{message}"
            );
        }
    }
}

#[tokio::test]
async fn requests_to_a_server_that_never_answers_time_out() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let mut sockets = Vec::new();
        while let Ok((socket, _)) = listener.accept().await {
            sockets.push(socket);
        }
    });
    let mut config = Filesystems::default();
    config.add_disk(
        "silent",
        S3Disk::new("reports", "us-east-1")
            .endpoint(endpoint)
            .path_style()
            .credentials("storage-test", "storage-test-secret")
            .timeout(200.milliseconds()),
    );
    let root = tempfile::tempdir().unwrap();
    let disk = StorageManager::new(&config, root.path()).disk("silent").unwrap();

    let written = tokio::time::timeout(Duration::from_secs(10), disk.put("q3/summary.txt", "x")).await;

    assert!(written.expect("the write didn't time out").is_err());
}
