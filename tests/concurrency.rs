use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use laravel::Application;
use laravel::config::Env;
use laravel::config::session::Driver;
use laravel::container::Registrar;
use laravel::foundation::ServiceProvider;
use laravel::http::Request;
use laravel::routing::Router;
use laravel::testing::{MakesHttpRequests, TestResponse};
use rstest::rstest;
use serde_json::json;

use crate::support::TempDir;

const REQUESTS: usize = 50;

async fn all_at_once<F, Fut>(send: F) -> Vec<TestResponse>
where
    F: Fn(usize) -> Fut,
    Fut: Future<Output = TestResponse> + Send + 'static,
{
    let tasks: Vec<_> = (0..REQUESTS).map(|index| tokio::spawn(send(index))).collect();

    let mut responses = Vec::with_capacity(REQUESTS);
    for task in tasks {
        responses.push(task.await.expect("the request shouldn't panic"));
    }
    responses
}

fn session_app(driver: Driver, sessions: &TempDir) -> Application {
    let sessions = sessions.to_path_buf();

    Application::configure()
        .replace_env(Env::default())
        .with_config(move |config, _| {
            config.app.key = Some(laravel::crypt::Encrypter::generate_key(
                laravel::crypt::Cipher::Aes256Cbc,
            ));
            config.session.driver = driver;
            config.session.files = sessions;
        })
        .with_routing(|routing, _| {
            routing.web(|route: &mut Router| {
                route.post("/login", |request: Request| async move {
                    let session = request.session()?;
                    session.put("name", "Taylor");
                    session.regenerate()
                });
                route.get(
                    "/touch/{index}",
                    |index: laravel::routing::Params<usize>, request: Request| async move {
                        let session = request.session()?;
                        session.put(&format!("touched.{}", index.0), true);
                        session.flash("status", "Touched");
                        Ok::<_, laravel::Error>(session.get::<String>("name").unwrap_or_default())
                    },
                );
                route.get("/whoami", |request: Request| async move {
                    let session = request.session()?;
                    Ok::<_, laravel::Error>(laravel::http::Json(
                        json!({ "name": session.get::<String>("name"), "token": session.token() }),
                    ))
                });
            });
        })
        .create()
}

#[rstest]
#[case::file(Driver::File)]
#[case::memory(Driver::Memory)]
#[case::cookie(Driver::Cookie)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_session_survives_many_requests_at_once(#[case] driver: Driver) {
    let sessions = TempDir::new("concurrent-sessions");
    let app = session_app(driver.clone(), &sessions);
    let login = app.post("/login").await;
    login.assert_ok();
    let before = app.get("/whoami").with_cookies_from(&login).await;

    let responses = all_at_once(|index| {
        let request = app.get(format!("/touch/{index}")).with_cookies_from(&login);
        async move { request.await }
    })
    .await;

    for response in &responses {
        response.assert_ok().assert_see("Taylor").assert_nothing_reported();
    }

    let latest = responses.last().unwrap();
    let cookies = if matches!(driver, Driver::Cookie) {
        latest
    } else {
        &login
    };
    let after = app.get("/whoami").with_cookies_from(cookies).await;
    after.assert_ok();
    assert_eq!(after.json()["name"], "Taylor");
    assert_eq!(after.json()["token"], before.json()["token"]);
}

struct SlowService(Arc<AtomicUsize>);

struct Pool;

impl ServiceProvider for SlowService {
    fn register(&self, app: &mut Registrar) {
        let built = Arc::clone(&self.0);
        app.singleton(move |_| {
            let built = Arc::clone(&built);
            async move {
                tokio::time::sleep(Duration::from_millis(50)).await;
                built.fetch_add(1, Ordering::SeqCst);
                Ok(Pool)
            }
        });
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_first_requests_build_a_service_once() {
    let built = Arc::new(AtomicUsize::new(0));
    let provider = SlowService(Arc::clone(&built));
    let app = Application::configure()
        .replace_env(Env::default())
        .with_providers(|providers| {
            providers.add(provider);
        })
        .with_routing(|routing, _| {
            routing.api(|route: &mut Router| {
                route.get("/pool", |_pool: laravel::container::Inject<Pool>| async { "pooled" });
            });
        })
        .create();

    let responses = all_at_once(|_| {
        let request = app.get("/api/pool");
        async move { request.await }
    })
    .await;

    for response in &responses {
        response.assert_ok().assert_see("pooled");
    }
    assert_eq!(built.load(Ordering::SeqCst), 1);
}

async fn computation() -> usize {
    static COMPUTED: AtomicUsize = AtomicUsize::new(0);

    laravel::once(|| async { COMPUTED.fetch_add(1, Ordering::SeqCst) }).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn requests_at_once_each_see_their_own_context() {
    let app = Application::configure()
        .replace_env(Env::default())
        .with_config(|config, _| {
            config.app.key = Some(laravel::crypt::Encrypter::generate_key(
                laravel::crypt::Cipher::Aes256Cbc,
            ));
            config.session.driver = Driver::Memory;
        })
        .with_routing(|routing, _| {
            routing.web(|route: &mut Router| {
                route.get("/echo/{index}", |index: laravel::routing::Params<usize>| async move {
                    laravel::view::share("index", index.0);
                    tokio::task::yield_now().await;
                    let first = computation().await;
                    tokio::task::yield_now().await;
                    let again = computation().await;
                    laravel::http::Response::new(format!(
                        "{}:{}",
                        index.0,
                        if first == again { "memoized" } else { "recomputed" },
                    ))
                    .with_cookie(("index", index.0.to_string()))
                });
                route.get("/index", |request: laravel::http::Request| async move {
                    request.cookie("index").unwrap_or_default()
                });
            });
        })
        .create();

    let responses = all_at_once(|index| {
        let request = app.get(format!("/echo/{index}"));
        async move { request.await }
    })
    .await;

    for (index, response) in responses.iter().enumerate() {
        response.assert_ok().assert_see(&format!("{index}:memoized"));
        app.get("/index")
            .with_cookies_from(response)
            .await
            .assert_see(&index.to_string());
    }
}
