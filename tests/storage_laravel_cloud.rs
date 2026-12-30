//! Run against a Laravel Cloud Object Storage bucket with `LARAVEL_TEST_CLOUD_BUCKET`,
//! `LARAVEL_TEST_CLOUD_ENDPOINT`, `LARAVEL_TEST_CLOUD_KEY`, and `LARAVEL_TEST_CLOUD_SECRET` set. The
//! test works under a random prefix and deletes everything it writes.

use std::time::Duration;

use bytes::Bytes;
use futures_util::{StreamExt, TryStreamExt, stream};
use laravel::config::filesystems::{Filesystems, LaravelCloudDisk};
use laravel::storage::{NotFound, StorageManager};

fn var(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("set {name} to a disposable Laravel Cloud bucket's credentials"))
}

#[tokio::test]
#[ignore = "requires a Laravel Cloud bucket in LARAVEL_TEST_CLOUD_*"]
async fn laravel_cloud_buckets_stream_transfer_paginate_and_sign() {
    let mut config = Filesystems::default();
    config.add_disk(
        "cloud",
        LaravelCloudDisk::new(
            var("LARAVEL_TEST_CLOUD_BUCKET"),
            var("LARAVEL_TEST_CLOUD_ENDPOINT"),
            var("LARAVEL_TEST_CLOUD_KEY"),
            var("LARAVEL_TEST_CLOUD_SECRET"),
        ),
    );
    let root = tempfile::tempdir().unwrap();
    let manager = StorageManager::new(&config, root.path());
    let disk = manager.disk("cloud").unwrap();
    let prefix = format!("laravel-{}", ulid::Ulid::generate().to_string().to_lowercase());
    let path = |name: &str| format!("{prefix}/{name}");

    assert!(!disk.exists(&path("missing")).await.unwrap());
    assert!(disk.get(&path("missing")).await.unwrap_err().is::<NotFound>());

    disk.put(&path("hello.txt"), "hello").await.unwrap();
    assert_eq!(disk.get(&path("hello.txt")).await.unwrap(), "hello");
    let metadata = disk.metadata(&path("hello.txt")).await.unwrap();
    assert_eq!(metadata.size, 5);
    assert_eq!(metadata.content_type.as_deref(), Some("text/plain"));
    assert!(metadata.last_modified.is_some());

    let large = "nested/a + résumé.bin";
    let chunks = [
        Bytes::from(vec![b'a'; 8 * 1024 * 1024]),
        Bytes::from_static(b"distinct tail"),
    ];
    disk.write_stream(
        &path(large),
        stream::iter(chunks.clone().into_iter().map(Ok::<_, std::io::Error>)),
    )
    .await
    .unwrap();
    assert_eq!(disk.size(&path(large)).await.unwrap(), 8 * 1024 * 1024 + 13);

    disk.copy(&path(large), &path("copied.bin")).await.unwrap();
    let copied = disk.get_with_limit(&path("copied.bin"), 9 * 1024 * 1024).await.unwrap();
    assert_eq!(&copied[..8 * 1024 * 1024], chunks[0].as_ref());
    assert_eq!(&copied[8 * 1024 * 1024..], b"distinct tail");
    disk.move_to(&path(large), &path("moved.bin")).await.unwrap();
    assert!(!disk.exists(&path(large)).await.unwrap());
    assert!(disk.exists(&path("moved.bin")).await.unwrap());

    let served = disk.clone();
    let served_path = path("copied.bin");
    let app = laravel::Application::configure()
        .replace_env(laravel::config::Env::default())
        .with_routing(move |routing, _| {
            routing.api(move |route| {
                route.get("/file", move || {
                    let (disk, path) = (served.clone(), served_path.clone());
                    async move { disk.response(&path) }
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

    let upload = disk
        .temporary_upload_url(&path("direct upload.txt"), Duration::from_secs(60))
        .await
        .unwrap();
    let client = reqwest::Client::new();
    client
        .put(&upload.url)
        .headers(upload.headers)
        .body("direct upload")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let download = disk
        .temporary_url(&path("direct upload.txt"), Duration::from_secs(60))
        .await
        .unwrap();
    let body = reqwest::get(&download).await.unwrap().error_for_status().unwrap();
    assert_eq!(body.text().await.unwrap(), "direct upload");
    let unsigned = download.split('?').next().unwrap();
    assert!(reqwest::get(unsigned).await.unwrap().status().is_client_error());
    let tampered = download.replace("X-Amz-Expires=60", "X-Amz-Expires=61");
    assert!(reqwest::get(&tampered).await.unwrap().status().is_client_error());

    stream::iter(0..1003)
        .map(|index| {
            let (disk, path) = (disk.clone(), path(&format!("pages/{index:04}")));
            async move { disk.put(&path, "x").await.unwrap() }
        })
        .buffer_unordered(16)
        .collect::<Vec<_>>()
        .await;
    let mut pages: Vec<String> = disk.all_files(&path("pages")).try_collect().await.unwrap();
    pages.sort();
    assert_eq!(pages.len(), 1003);
    assert_eq!(pages.first().unwrap(), &path("pages/0000"));

    disk.make_directory(&path("empty")).await.unwrap();
    assert!(disk.directory_exists(&path("empty")).await.unwrap());
    let mut directories: Vec<String> = disk.directories(&prefix).try_collect().await.unwrap();
    directories.sort();
    assert_eq!(directories, [path("empty"), path("pages")]);

    let failed = stream::iter([
        Ok(Bytes::from(vec![b'z'; 8 * 1024 * 1024])),
        Err(std::io::Error::other("source failed")),
    ]);
    assert!(disk.write_stream(&path("interrupted"), failed).await.is_err());
    assert!(!disk.exists(&path("interrupted")).await.unwrap());

    disk.delete_directory(&prefix).await.unwrap();
    assert!(!disk.directory_exists(&prefix).await.unwrap());
    let left: Vec<String> = disk.all_files(&prefix).try_collect().await.unwrap();
    assert!(left.is_empty(), "{left:?}");
}
