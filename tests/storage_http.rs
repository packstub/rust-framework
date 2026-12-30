use std::time::Duration;

use laravel::Application;
use laravel::config::Env;
use laravel::config::filesystems::LocalDisk;
use laravel::http::client::Attachment;
use laravel::http::{IntoResponse, Request};
use laravel::routing::Params;
use laravel::storage;
use laravel::testing::MakesHttpRequests;

#[derive(serde::Deserialize, laravel::validation::Validate)]
#[validate(anyone)]
struct Avatar {
    #[validate(required)]
    avatar: laravel::http::UploadedFile,
}

fn app(root: &std::path::Path) -> Application {
    let root = root.to_owned();
    Application::configure()
        .replace_env(Env::default())
        .with_config(move |config, _| {
            config.app.base_path = root;
            config.app.key = Some(laravel::crypt::Encrypter::generate_key(
                laravel::crypt::Cipher::Aes256Cbc,
            ));
            config.session.driver = laravel::config::session::Driver::Memory;
            config
                .filesystems
                .add_disk("public", LocalDisk::new("public-files").mount("/media").public());
            config
                .filesystems
                .add_disk("local", LocalDisk::new("private-files").mount("/media/private"));
            config
                .filesystems
                .add_disk("shared", LocalDisk::new("shared-files").mount("/media/a b"));
            config.app.signed_url_ignore = vec!["operation".into()];
        })
        .with_middleware(|middleware, _| {
            middleware.prepend(laravel::http::middleware::LimitBody::bytes(1024));
            middleware.prepend(laravel::http::middleware::LimitUploads::megabytes(4));
        })
        .with_routing(|routing, _| {
            routing.web(|route| {
                route.post("/avatar", |request: Request| async move {
                    let avatar = request.validate::<Avatar>().await?.avatar;
                    let generated = avatar.store("avatars").disk("public").await?;
                    avatar.store_as("avatars", "chosen.png").disk("public").await?;
                    Ok::<_, laravel::Error>(generated)
                });
                route.post("/avatar/outside", |request: Request| async move {
                    let avatar = request.validate::<Avatar>().await.unwrap().avatar;
                    let line = line!() + 1;
                    let error = avatar.store("../outside").disk("public").await.unwrap_err();
                    let location = error.location().map(|location| (location.file(), location.line()));
                    assert_eq!(location, Some((file!(), line)));
                    "checked"
                });
                route.get("/download", || async {
                    storage::disk("local")?
                        .download("invoice.txt")
                        .map(|file| file.name("Invoice.txt"))
                });
                route.get("/download/flashed", || async {
                    Ok::<_, laravel::Error>(
                        storage::disk("local")?
                            .download("invoice.txt")?
                            .into_response()
                            .with_header("content-type", "text/markdown")
                            .with("status", "Exported"),
                    )
                });
            });
        })
        .create()
}

#[tokio::test]
async fn default_disk_helpers_use_the_configured_disk() {
    use futures_util::TryStreamExt;

    let root = tempfile::tempdir().unwrap();
    let base = root.path().to_owned();
    let app = Application::configure()
        .replace_env(Env::default())
        .with_config(move |config, _| {
            config.app.base_path = base;
            config.app.key = Some(laravel::crypt::Encrypter::generate_key(
                laravel::crypt::Cipher::Aes256Cbc,
            ));
            config.filesystems.default = "assets".into();
            config
                .filesystems
                .add_disk("assets", LocalDisk::new("assets").mount("/assets").public());
        })
        .with_routing(|routing, _| {
            routing.api(|route| {
                route.get("/download", || async { storage::download("report.txt") });
                route.get("/inline", || async { storage::response("report.txt") });
            });
        })
        .create();

    let (url, signed, upload) = app
        .scope(async || {
            storage::disk("local")
                .unwrap()
                .put("report.txt", "wrong disk")
                .await
                .unwrap();
            storage::put("report.txt", "chosen disk").await.unwrap();
            storage::put("nested/deeper/file.txt", "nested").await.unwrap();
            assert!(storage::directory_exists("nested").await.unwrap());
            assert!(!storage::directory_exists("missing").await.unwrap());
            assert_eq!(
                storage::files("").unwrap().try_collect::<Vec<_>>().await.unwrap(),
                ["report.txt"]
            );
            let mut files = storage::all_files("").unwrap().try_collect::<Vec<_>>().await.unwrap();
            files.sort();
            assert_eq!(files, ["nested/deeper/file.txt", "report.txt"]);
            assert_eq!(
                storage::directories("").unwrap().try_collect::<Vec<_>>().await.unwrap(),
                ["nested"]
            );
            let mut directories = storage::all_directories("")
                .unwrap()
                .try_collect::<Vec<_>>()
                .await
                .unwrap();
            directories.sort();
            assert_eq!(directories, ["nested", "nested/deeper"]);
            assert!(
                storage::files("../outside")
                    .unwrap()
                    .try_collect::<Vec<_>>()
                    .await
                    .is_err()
            );
            (
                storage::url("report.txt").await.unwrap(),
                storage::temporary_url("report.txt", Duration::from_secs(60))
                    .await
                    .unwrap(),
                storage::temporary_upload_url("new.txt", Duration::from_secs(60))
                    .await
                    .unwrap(),
            )
        })
        .await;

    assert_eq!(url, "http://localhost/assets/report.txt");
    app.get(&url).await.assert_ok().assert_see("chosen disk");
    app.get(&signed).await.assert_ok().assert_see("chosen disk");
    app.get("/api/download")
        .await
        .assert_ok()
        .assert_see("chosen disk")
        .assert_header("content-disposition", "attachment; filename=\"report.txt\"");
    app.get("/api/inline")
        .await
        .assert_ok()
        .assert_see("chosen disk")
        .assert_header("content-disposition", "inline; filename=\"report.txt\"");
    app.put(&upload.url)
        .json(serde_json::json!("uploaded"))
        .await
        .assert_no_content();
    app.scope(async || {
        assert_eq!(storage::get("new.txt").await.unwrap(), "\"uploaded\"");
        assert!(storage::disk("local").unwrap().missing("new.txt").await.unwrap());
    })
    .await;
}

#[tokio::test]
async fn mounts_serve_public_files_and_protect_nested_private_files() {
    let root = tempfile::tempdir().unwrap();
    let app = app(root.path());
    let (public, private) = app
        .scope(async || {
            let public = storage::disk("public").unwrap();
            public.put("hello world.txt", "public contents").await.unwrap();
            public.put("private/invoice.txt", "public shadow").await.unwrap();
            let private = storage::disk("local").unwrap();
            private.put("invoice.txt", "private contents").await.unwrap();
            (
                public.url("hello world.txt").await.unwrap(),
                private
                    .temporary_url("invoice.txt", Duration::from_secs(60))
                    .await
                    .unwrap(),
            )
        })
        .await;
    assert_eq!(public, "http://localhost/media/hello%20world.txt");
    app.get(&public).await.assert_ok().assert_see("public contents");
    app.get(format!("{public}?response-content-disposition=attachment"))
        .await
        .assert_ok()
        .assert_header("content-disposition", "inline; filename=\"hello world.txt\"");
    for path in [
        "/media/private/invoice.txt",
        "/media/%70rivate/invoice.txt",
        "/media/private%2Finvoice.txt",
        "/media/./private/invoice.txt",
        "/media/%2E/private/invoice.txt",
    ] {
        app.get(path).await.assert_not_found();
    }
    app.get(&private)
        .await
        .assert_ok()
        .assert_header("cache-control", "private, no-store")
        .assert_see("private contents");
    app.get(private.replace("invoice.txt", "other.txt"))
        .await
        .assert_not_found();
    app.travel(Duration::from_secs(61));
    app.get(&private).await.assert_not_found();
    app.get(&public).await.assert_ok();
}

#[tokio::test]
async fn parent_mount_cannot_issue_urls_for_a_nested_disk() {
    let root = tempfile::tempdir().unwrap();
    let app = app(root.path());
    app.scope(async || {
        let public = storage::disk("public").unwrap();
        let private = storage::disk("local").unwrap();
        private.put("invoice.txt", "private contents").await.unwrap();
        public.put("private/invoice.txt", "public shadow").await.unwrap();
        assert!(
            public
                .temporary_url("private/invoice.txt", Duration::from_secs(60))
                .await
                .is_err(),
            "a public disk must not issue a download capability for the private disk"
        );
        assert!(
            public
                .temporary_upload_url("private/invoice.txt", Duration::from_secs(60))
                .await
                .is_err(),
            "a public disk must not issue an upload capability for the private disk"
        );
        assert!(public.url("private/invoice.txt").await.is_err());
        assert!(public.url("private").await.is_err());
        assert!(
            public
                .temporary_url("a b/invoice.txt", Duration::from_secs(60))
                .await
                .is_err()
        );
        assert!(public.url("a b/invoice.txt").await.is_err());
        assert_eq!(
            public.url("private-other/invoice.txt").await.unwrap(),
            "http://localhost/media/private-other/invoice.txt"
        );
    })
    .await;
}

#[tokio::test]
async fn temporary_urls_bind_the_filename_and_content_type() {
    let root = tempfile::tempdir().unwrap();
    let app = app(root.path());
    let (upload, download) = app
        .scope(async || {
            let upload = storage::temporary_upload_url_with_type("report", Duration::from_secs(60), "application/json")
                .await
                .unwrap();
            let download = storage::download("report")
                .unwrap()
                .name("Q1 & Q2.json")
                .content_type("application/json")
                .temporary_url(Duration::from_secs(60))
                .await
                .unwrap();
            (upload, download)
        })
        .await;
    assert_eq!(upload.headers["content-type"], "application/json");
    app.put(&upload.url).await.assert_forbidden();
    app.put(&upload.url)
        .header("content-type", "text/plain")
        .await
        .assert_forbidden();
    app.get(&download).await.assert_not_found();
    app.put(&upload.url)
        .json(serde_json::json!([42]))
        .await
        .assert_no_content();
    app.get(&download)
        .await
        .assert_ok()
        .assert_see("42")
        .assert_header("content-type", "application/json")
        .assert_header("content-disposition", "attachment; filename=\"Q1 & Q2.json\"")
        .assert_header("cache-control", "private, no-store");
    app.get(download.replace("Q1", "Q3")).await.assert_not_found();
}

#[tokio::test]
async fn signed_uploads_are_operation_bound_and_persist_before_success() {
    let root = tempfile::tempdir().unwrap();
    let app = app(root.path());
    let (upload, download) = app
        .scope(async || {
            let disk = storage::disk("local").unwrap();
            let upload = disk
                .temporary_upload_url("new.json", Duration::from_secs(60))
                .await
                .unwrap();
            let download = disk.temporary_url("new.json", Duration::from_secs(60)).await.unwrap();
            (upload, download)
        })
        .await;
    assert_eq!(upload.method, laravel::http::Method::PUT);
    app.get(&upload.url).await.assert_not_found();
    app.put(&download)
        .json(serde_json::json!({"bad": true}))
        .await
        .assert_not_found();
    app.put(upload.url.replace("operation=upload", "operation=download"))
        .json(serde_json::json!({"bad": true}))
        .await
        .assert_not_found();
    app.put(&upload.url)
        .json(serde_json::json!({"saved": 42}))
        .await
        .assert_no_content();
    app.get(&download).await.assert_ok().assert_see("42");
    app.travel(Duration::from_secs(61));
    app.put(&upload.url)
        .json(serde_json::json!({"saved": 99}))
        .await
        .assert_not_found();
}

#[tokio::test]
async fn signed_uploads_stream_past_the_body_limit_up_to_the_upload_limit() {
    let root = tempfile::tempdir().unwrap();
    let app = app(root.path());
    let upload = app
        .scope(async || {
            storage::disk("local")
                .unwrap()
                .temporary_upload_url("large.json", Duration::from_secs(60))
                .await
                .unwrap()
        })
        .await;
    let large = serde_json::json!({"data": "x".repeat(3 * 1024 * 1024)});

    app.put(&upload.url).json(&large).await.assert_no_content();
    app.put(&upload.url)
        .json(serde_json::json!({"oversized": "x".repeat(5 * 1024 * 1024)}))
        .await
        .assert_status(413);

    app.scope(async || {
        assert_eq!(
            storage::disk("local")
                .unwrap()
                .json::<serde_json::Value>("large.json")
                .await
                .unwrap(),
            large
        );
    })
    .await;
}

#[tokio::test]
async fn downloads_and_mounts_handle_head_ranges_and_missing_files() {
    let root = tempfile::tempdir().unwrap();
    let app = app(root.path());
    app.scope(async || {
        storage::disk("local")
            .unwrap()
            .put("invoice.txt", "0123456789")
            .await
            .unwrap();
    })
    .await;
    app.get("/download")
        .await
        .assert_ok()
        .assert_header("content-disposition", "attachment; filename=\"Invoice.txt\"");
    app.get("/download/flashed")
        .await
        .assert_ok()
        .assert_header("content-type", "text/markdown")
        .assert_header("x-content-type-options", "nosniff")
        .assert_session_has("status", "Exported");
    let range = app.get("/download").header("range", "bytes=2-5").await;
    range.assert_status(206).assert_header("content-range", "bytes 2-5/10");
    assert_eq!(range.text(), "2345");
    let suffix = app.get("/download").header("range", "bytes=-3").await;
    suffix.assert_status(206);
    assert_eq!(suffix.text(), "789");
    for (range, expected) in [("bytes=7-", "789"), ("bytes=8-99", "89"), ("bytes=0-0", "0")] {
        let response = app.get("/download").header("range", range).await;
        response.assert_status(206);
        assert_eq!(response.text(), expected);
    }
    for range in ["bytes=0-1,4-5", "items=2-5"] {
        let response = app.get("/download").header("range", range).await;
        response.assert_ok();
        assert_eq!(response.text(), "0123456789");
    }
    app.get("/download")
        .header("range", "bytes=10-")
        .await
        .assert_status(416);
    let head = app.request(laravel::http::Method::HEAD, "/download").await;
    head.assert_ok().assert_header("content-length", "10");
    assert_eq!(head.text(), "");
    app.scope(async || {
        storage::disk("local").unwrap().delete("invoice.txt").await.unwrap();
    })
    .await;
    app.get("/download").await.assert_not_found();
    app.get("/media/private/").await.assert_not_found();
    app.scope(async || {
        storage::disk("public").unwrap().make_directory("folder").await.unwrap();
    })
    .await;
    app.get("/media/folder").await.assert_not_found();
}

#[tokio::test]
async fn read_through_ranges_still_promote_the_complete_file() {
    use laravel::config::filesystems::ReadThroughDisk;

    let root = tempfile::tempdir().unwrap();
    let base = root.path().to_owned();
    let app = Application::configure()
        .replace_env(Env::default())
        .with_config(move |config, _| {
            config.app.base_path = base;
            config.app.key = Some(laravel::crypt::Encrypter::generate_key(
                laravel::crypt::Cipher::Aes256Cbc,
            ));
            config.session.driver = laravel::config::session::Driver::Memory;
            config.filesystems.add_disk("primary", LocalDisk::new("primary"));
            config.filesystems.add_disk("fallback", LocalDisk::new("fallback"));
            config
                .filesystems
                .add_disk("through", ReadThroughDisk::new("primary", "fallback"));
        })
        .with_routing(|routing, _| {
            routing.web(|route| {
                route.get("/file", || async { storage::disk("through")?.response("file.txt") });
            });
        })
        .create();
    app.scope(async || {
        storage::disk("fallback")
            .unwrap()
            .put("file.txt", "0123456789")
            .await
            .unwrap();
    })
    .await;
    let head = app.request(laravel::http::Method::HEAD, "/file").await;
    head.assert_ok().assert_header("content-length", "10");
    assert_eq!(head.text(), "");
    app.scope(async || {
        assert!(storage::disk("primary").unwrap().missing("file.txt").await.unwrap());
    })
    .await;
    for _ in 0..2 {
        let response = app.get("/file").header("range", "bytes=4-6").await;
        response
            .assert_status(206)
            .assert_header("content-range", "bytes 4-6/10");
        assert_eq!(response.text(), "456");
        app.scope(async || {
            assert_eq!(
                storage::disk("primary").unwrap().get("file.txt").await.unwrap(),
                "0123456789"
            );
        })
        .await;
    }
}

#[tokio::test]
async fn uploaded_files_are_persisted_after_request_cleanup() {
    let root = tempfile::tempdir().unwrap();
    let app = app(root.path());
    let png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR";
    let response = app
        .post("/avatar")
        .attach("avatar", Attachment::from_data(png.to_vec(), "untrusted.php"))
        .await;
    response.assert_ok();
    let key = response.text();
    assert!(key.starts_with("avatars/"));
    assert!(key.ends_with(".png"));
    assert!(!key.contains("untrusted"));
    app.scope(async || {
        let disk = storage::disk("public").unwrap();
        assert_eq!(disk.get(&key).await.unwrap().as_ref(), png);
        assert_eq!(disk.get("avatars/chosen.png").await.unwrap().as_ref(), png);
    })
    .await;

    app.post("/avatar/outside")
        .attach("avatar", Attachment::from_data(png.to_vec(), "avatar.png"))
        .await
        .assert_ok()
        .assert_see("checked");
}

#[tokio::test]
async fn encoded_traversal_cannot_escape_a_public_mount() {
    let root = tempfile::tempdir().unwrap();
    let app = app(root.path());
    std::fs::write(root.path().join("secret"), "not public").unwrap();
    for path in [
        "/media/%2e%2e/secret",
        "/media/%2Fsecret",
        "/media/a%5C..%5Csecret",
        "/media/a/%2e%2e/secret",
    ] {
        app.get(path).await.assert_not_found();
    }
}

#[tokio::test]
async fn on_demand_local_disks_cannot_issue_urls_for_another_root() {
    let root = tempfile::tempdir().unwrap();
    let app = app(root.path());
    app.scope(async || {
        let disk = storage::build(LocalDisk::new("unregistered").mount("/media").public()).unwrap();
        assert!(disk.url("file.txt").await.is_err());
        assert!(disk.temporary_url("file.txt", Duration::from_secs(60)).await.is_err());
        assert!(
            disk.temporary_upload_url("file.txt", Duration::from_secs(60))
                .await
                .is_err()
        );
    })
    .await;
}

#[tokio::test]
async fn handlers_that_read_a_missing_file_or_an_invalid_path_are_server_errors() {
    let root = tempfile::tempdir().unwrap();
    let base = root.path().to_owned();
    let app = Application::configure()
        .replace_env(Env::default())
        .with_config(move |config, _| config.app.base_path = base)
        .with_routing(|routing, _| {
            routing.routes(|route| {
                route.get("/reports/{name}", |Params(name): Params<String>| async move {
                    storage::get(&format!("reports/{name}")).await
                });
                route.get("/escape", || async { storage::get("../.env").await });
                route.get("/downloads/{name}", |Params(name): Params<String>| async move {
                    storage::disk("local")?.download(&format!("reports/{name}"))
                });
            });
        })
        .create();

    app.get("/reports/missing.csv").await.assert_status(500);
    app.get("/escape").await.assert_status(500);
    app.get("/downloads/missing.csv").await.assert_not_found();

    let missing = app
        .scope(async || storage::get("reports/missing.csv").await)
        .await
        .unwrap_err();
    let not_found = missing.downcast_ref::<storage::NotFound>().expect("a missing file");
    assert_eq!(not_found.path(), "reports/missing.csv");
}
