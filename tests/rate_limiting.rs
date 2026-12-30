use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use laravel::auth::{Auth, Authenticatable, Authenticate, RememberToken, RequestGuard, UserProvider};
use laravel::cache::{MemoryStore, Store};
use laravel::config::Env;
use laravel::config::cache::StoreConfig;
use laravel::hash::PasswordHash;
use laravel::http::middleware::Throttle;
use laravel::http::{IntoResponse, Next, Request, Response, middleware};
use laravel::rate_limit::{self, Limit, TooManyAttempts};
use laravel::testing::TestResponse;
use laravel::testing::prelude::*;
use laravel::time::{Timestamp, ToSpan};

#[derive(Clone, Debug, Authenticatable)]
struct User {
    id: u64,
    password: Option<PasswordHash>,
    remember_token: Option<RememberToken>,
}

fn user(id: u64) -> User {
    User {
        id,
        password: None,
        remember_token: None,
    }
}

struct Users;

impl UserProvider for Users {
    type User = User;

    async fn find(&self, id: &u64) -> laravel::Result<Option<User>> {
        Ok(Some(user(*id)))
    }

    async fn find_for_login(&self, _: &str) -> laravel::Result<Option<User>> {
        Ok(None)
    }

    async fn update_password(&self, _: &User, _: &PasswordHash) -> laravel::Result<()> {
        Ok(())
    }

    async fn update_remember_token(&self, _: &User, _: &str) -> laravel::Result<()> {
        Ok(())
    }
}

/// Authenticates a request whose bearer token is a user ID.
struct IdTokens;

impl RequestGuard for IdTokens {
    type User = User;

    async fn user(&self, request: &mut Request) -> laravel::Result<Option<User>> {
        Ok(request.bearer_token().and_then(|token| token.parse().ok()).map(user))
    }
}

/// A device, which authenticates with its ID as a bearer token, like `IdTokens` users.
#[derive(Clone, Debug, Authenticatable)]
struct Device {
    id: u64,
    password: Option<PasswordHash>,
    remember_token: Option<RememberToken>,
}

struct DeviceTokens;

impl RequestGuard for DeviceTokens {
    type User = Device;

    async fn user(&self, request: &mut Request) -> laravel::Result<Option<Device>> {
        Ok(request
            .bearer_token()
            .and_then(|token| token.parse().ok())
            .map(|id| Device {
                id,
                password: None,
                remember_token: None,
            }))
    }
}

/// How many requests reached a handler.
#[derive(Default)]
struct Handled(AtomicUsize);

async fn ok(handled: Inject<Handled>) -> &'static str {
    handled.0.fetch_add(1, Ordering::SeqCst);
    "ok"
}

async fn log_in(auth: Auth<User>, Params(id): Params<u64>) -> laravel::Result<&'static str> {
    auth.login(&user(id)).await?;
    Ok("logged in")
}

/// Throttles each team, from the `x-team` header, and lets admins through.
#[middleware]
async fn throttle_teams(request: Request, next: Next) -> laravel::Result<Response> {
    match request.header("x-team") {
        Some("admins") => Ok(next.run(request).await),
        Some(team) => {
            let team = team.to_owned();
            Throttle::new(Limit::per_minute(2))
                .by(format!("team:{team}"))
                .handle(request, next)
                .await
        }
        None => Throttle::new(Limit::per_minute(1)).handle(request, next).await,
    }
}

/// Throttles each team's exports in their own named bucket.
#[middleware]
async fn throttle_team_exports(request: Request, next: Next) -> laravel::Result<Response> {
    let team = request.header("x-team").unwrap_or("default").to_owned();

    Throttle::new(Limit::per_minute(2))
        .bucket("exports")
        .by(format!("team:{team}"))
        .handle(request, next)
        .await
}

/// Throttles every request in one bucket, at the limit the `x-limit` header names, as a limit that
/// comes from a team's plan does.
#[middleware]
async fn throttle_plan(request: Request, next: Next) -> laravel::Result<Response> {
    let max = request.header("x-limit").and_then(|max| max.parse().ok()).unwrap_or(1);

    Throttle::new(Limit::per_minute(max))
        .bucket("plan")
        .global()
        .handle(request, next)
        .await
}

fn app() -> Application {
    let app = Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_services(|app| {
            app.instance(Users);
            app.instance(Handled::default());
            app.singleton(|_| async { Ok(IdTokens) });
            app.singleton(|_| async { Ok(DeviceTokens) });
        })
        .with_auth(|auth, _| {
            auth.session::<Users>();
        })
        .with_errors(|errors, _| {
            errors.render(|error: &TooManyAttempts, request, status| {
                (request.path() == "/custom")
                    .then(|| (status, format!("Wait {:?}", error.retry_after())).into_response())
            });
        })
        .with_routing(|routing, _| {
            routing.web(|route| {
                route.get("/three", ok).middleware(Throttle::new(Limit::per_minute(3)));
                route
                    .get("/also-three", ok)
                    .middleware(Throttle::new(Limit::per_minute(3)));
                route.get("/ten", ok).middleware(Throttle::new(Limit::per_minute(10)));
                route.get("/custom", ok).middleware(Throttle::new(Limit::per_minute(1)));
                route.get("/log-in/{id}", log_in);
                route
                    .get("/global", ok)
                    .middleware(Throttle::new(Limit::per_minute(2)).global());
                route
                    .get("/uploads", ok)
                    .middleware(Throttle::new(Limit::per_minute(3)).bucket("uploads"));
                route
                    .get("/signups", ok)
                    .middleware(Throttle::new(Limit::per_minute(2)).bucket("signups").global());
                route
                    .get("/second-and-minute", ok)
                    .middleware(Throttle::new(Limit::per_second(1)).and(Limit::per_minute(3)));
                route.get("/teams", ok).middleware(throttle_teams);
                route.get("/team-exports", ok).middleware(throttle_team_exports);
                route.get("/plan", ok).middleware(throttle_plan);
                route.middleware(Throttle::new(Limit::per_minute(100))).group(|route| {
                    route.get("/nested", ok).middleware(Throttle::new(Limit::per_minute(2)));
                    route.get("/unthrottled", ok).without_middleware::<Throttle>();
                });
            });
            routing.api(|route| {
                route.middleware(Throttle::new(Limit::per_minute(2))).group(|route| {
                    route.get("/open", ok);
                    route
                        .get("/me", ok)
                        .middleware(Authenticate::via::<IdTokens>())
                        .middleware(Throttle::new(Limit::per_minute(1)));
                });
                route
                    .get("/sensor", ok)
                    .middleware(Authenticate::via::<DeviceTokens>())
                    .middleware(Throttle::new(Limit::per_minute(1)));
            });
        })
        .create();

    app.travel_to("2026-10-28T12:00:00Z".parse::<Timestamp>().unwrap());
    app
}

async fn handled(app: &Application) -> usize {
    app.scope(async || laravel::resolve::<Handled>().await)
        .await
        .expect("registered")
        .0
        .load(Ordering::SeqCst)
}

fn retry_after(response: &TestResponse) -> i64 {
    response
        .header("retry-after")
        .expect("a Retry-After header")
        .parse()
        .unwrap()
}

#[tokio::test]
async fn requests_over_the_limit_are_rejected_until_attempts_become_available() {
    let app = app();

    for remaining in ["2", "1", "0"] {
        app.get("/three")
            .await
            .assert_ok()
            .assert_header("x-ratelimit-limit", "3")
            .assert_header("x-ratelimit-remaining", remaining);
    }

    let rejected = app.get("/three").await;
    rejected
        .assert_status(429)
        .assert_header("x-ratelimit-limit", "3")
        .assert_header("x-ratelimit-remaining", "0")
        .assert_error::<TooManyAttempts>();
    // Three a minute gives one attempt back every 20 seconds...
    let wait = retry_after(&rejected);
    assert_eq!(wait, 20);
    rejected.assert_header("x-ratelimit-reset", "1793188820");
    assert_eq!(handled(&app).await, 3, "the rejected request didn't reach the handler");

    // Rejected requests don't count, so retrying doesn't make the wait longer...
    app.travel((wait - 1).seconds());
    app.get("/three").await.assert_status(429);
    app.travel(1.second());
    app.get("/three")
        .await
        .assert_ok()
        .assert_header("x-ratelimit-remaining", "0");
    app.get("/three").await.assert_status(429);
}

#[tokio::test]
async fn attempts_become_available_one_at_a_time_rather_than_all_at_once() {
    let app = app();

    for _ in 0..10 {
        app.get("/ten").await.assert_ok();
    }
    app.get("/ten").await.assert_status(429);

    let mut allowed = 0;
    for _ in 0..120 {
        app.travel(1.second());
        if app.get("/ten").await.status() == 200 {
            allowed += 1;
        }
    }
    assert_eq!(allowed, 20, "one attempt every 6 seconds, not bursts of 10");
}

#[tokio::test]
async fn each_ip_address_and_each_user_has_its_own_count() {
    let app = app();

    app.get("/custom").with_ip([10, 0, 0, 1]).await.assert_ok();
    app.get("/custom").with_ip([10, 0, 0, 1]).await.assert_status(429);
    app.get("/custom").with_ip([10, 0, 0, 2]).await.assert_ok();

    app.get("/custom").acting_as(&user(1)).await.assert_ok();
    app.get("/custom").acting_as(&user(1)).await.assert_status(429);
    app.get("/custom").acting_as(&user(2)).await.assert_ok();
}

#[tokio::test]
async fn the_session_guards_user_is_counted_by_id_from_any_address() {
    let app = app();

    let session = app.get("/log-in/7").await;
    session.assert_ok();

    app.get("/custom")
        .with_cookies_from(&session)
        .with_ip([10, 0, 0, 1])
        .await
        .assert_ok();
    app.get("/custom")
        .with_cookies_from(&session)
        .with_ip([10, 0, 0, 2])
        .await
        .assert_status(429);
    app.get("/custom").with_ip([10, 0, 0, 2]).await.assert_ok();
}

#[tokio::test]
async fn api_routes_without_authentication_count_guests_by_ip_address() {
    let app = app();

    app.get("/api/open")
        .await
        .assert_ok()
        .assert_header("x-ratelimit-remaining", "1");
    app.get("/api/open").await.assert_ok();
    app.get("/api/open")
        .await
        .assert_status(429)
        .assert_header("content-type", "application/json");
    app.get("/api/open").with_ip([10, 0, 0, 1]).await.assert_ok();
}

#[tokio::test]
async fn guests_share_a_limit_within_an_ipv6_network() {
    let app = app();
    let get = |ip: &str| app.get("/custom").with_ip(ip.parse::<std::net::IpAddr>().unwrap());

    get("2001:db8:1:2::1").await.assert_ok();
    get("2001:db8:1:2:8000::2").await.assert_status(429);
    get("2001:db8:1:3::1").await.assert_ok();
    get("::ffff:192.0.2.1").await.assert_ok();
    get("192.0.2.1").await.assert_status(429);
    get("::ffff:192.0.2.2").await.assert_ok();
}

#[tokio::test]
async fn api_routes_count_the_user_a_request_guard_authenticates() {
    let app = app();

    app.get("/api/me").token("1").await.assert_ok();
    app.get("/api/me")
        .token("1")
        .with_ip([10, 0, 0, 1])
        .await
        .assert_status(429);
    app.get("/api/me").token("2").await.assert_ok();
}

#[tokio::test]
async fn users_of_different_types_with_the_same_id_have_their_own_counts() {
    let app = app();

    app.get("/api/sensor")
        .token("1")
        .with_ip([10, 0, 0, 9])
        .await
        .assert_ok();
    app.get("/custom").acting_as(&user(1)).await.assert_ok();
    app.get("/custom").acting_as(&user(1)).await.assert_status(429);
}

#[tokio::test]
async fn routes_with_equal_throttles_share_a_count_and_others_dont() {
    let app = app();

    app.get("/three").await.assert_ok();
    app.get("/also-three")
        .await
        .assert_ok()
        .assert_header("x-ratelimit-remaining", "1");
    app.get("/ten")
        .await
        .assert_ok()
        .assert_header("x-ratelimit-remaining", "9");
    app.get("/uploads")
        .await
        .assert_ok()
        .assert_header("x-ratelimit-remaining", "2");
}

#[tokio::test]
async fn a_global_throttle_counts_every_client_together() {
    let app = app();

    app.get("/global").with_ip([10, 0, 0, 1]).await.assert_ok();
    app.get("/global").acting_as(&user(1)).await.assert_ok();
    app.get("/global").with_ip([10, 0, 0, 2]).await.assert_status(429);

    app.get("/signups").with_ip([10, 0, 0, 3]).await.assert_ok();
    app.get("/signups").with_ip([10, 0, 0, 4]).await.assert_ok();
    app.get("/signups").with_ip([10, 0, 0, 5]).await.assert_status(429);
}

#[tokio::test]
async fn requests_that_one_limit_rejects_dont_count_toward_the_others() {
    let app = app();

    app.get("/second-and-minute").await.assert_ok();
    for _ in 0..5 {
        app.get("/second-and-minute").await.assert_status(429);
    }

    app.travel(2.seconds());
    app.get("/second-and-minute").await.assert_ok();
    app.travel(2.seconds());
    app.get("/second-and-minute")
        .await
        .assert_ok()
        .assert_header("x-ratelimit-remaining", "0");
    app.travel(2.seconds());
    app.get("/second-and-minute")
        .await
        .assert_status(429)
        .assert_header("x-ratelimit-limit", "3");
}

#[tokio::test]
async fn nested_throttles_report_the_fewest_remaining_and_can_be_excluded() {
    let app = app();

    app.get("/nested")
        .await
        .assert_ok()
        .assert_header("x-ratelimit-limit", "2")
        .assert_header("x-ratelimit-remaining", "1");
    app.get("/unthrottled")
        .await
        .assert_ok()
        .assert_header_missing("x-ratelimit-limit");
}

#[tokio::test]
async fn a_middleware_function_chooses_the_limit_for_each_request() {
    let app = app();

    for _ in 0..2 {
        app.get("/teams")
            .header("x-team", "red")
            .with_ip([10, 0, 0, 1])
            .await
            .assert_ok();
    }
    app.get("/teams")
        .header("x-team", "red")
        .with_ip([10, 0, 0, 2])
        .await
        .assert_status(429);
    app.get("/teams").header("x-team", "blue").await.assert_ok();

    // A separate bucket with the same `by` key gets its own count...
    app.get("/team-exports")
        .header("x-team", "red")
        .with_ip([10, 0, 0, 1])
        .await
        .assert_ok();
    app.get("/team-exports")
        .header("x-team", "red")
        .with_ip([10, 0, 0, 2])
        .await
        .assert_ok();
    app.get("/team-exports")
        .header("x-team", "red")
        .with_ip([10, 0, 0, 3])
        .await
        .assert_status(429);

    for _ in 0..5 {
        app.get("/teams")
            .header("x-team", "admins")
            .await
            .assert_ok()
            .assert_header_missing("x-ratelimit-limit");
    }

    app.get("/teams").await.assert_ok();
    app.get("/teams").await.assert_status(429);
}

#[tokio::test]
async fn a_bucket_keeps_the_share_of_its_limit_used_when_the_limit_changes() {
    let app = app();

    for _ in 0..2 {
        app.get("/plan").header("x-limit", "4").await.assert_ok();
    }

    app.get("/plan")
        .header("x-limit", "2")
        .await
        .assert_ok()
        .assert_header("x-ratelimit-remaining", "0");
    app.get("/plan").header("x-limit", "2").await.assert_status(429);
}

#[tokio::test]
async fn a_custom_renderer_keeps_the_rate_limit_headers() {
    let app = app();

    app.get("/custom").await.assert_ok();
    let rejected = app.get("/custom").await;
    rejected
        .assert_status(429)
        .assert_see("Wait ")
        .assert_header("x-ratelimit-limit", "1")
        .assert_header("x-ratelimit-remaining", "0");
}

/// A memory store whose reads arrive a moment after it reads, as a store's across the network do, so
/// concurrent attempts read a bucket that another attempt is about to swap.
#[derive(Clone, Default)]
struct RemoteStore(MemoryStore);

impl Store for RemoteStore {
    async fn get(&self, key: &str) -> laravel::Result<Option<String>> {
        let value = self.0.get(key).await;
        tokio::task::yield_now().await;
        value
    }
    async fn put(&self, key: &str, value: String, ttl: Duration) -> laravel::Result<()> {
        self.0.put(key, value, ttl).await
    }
    async fn add(&self, key: &str, value: String, ttl: Duration) -> laravel::Result<bool> {
        self.0.add(key, value, ttl).await
    }
    async fn increment(&self, key: &str, by: i64) -> laravel::Result<Option<i64>> {
        self.0.increment(key, by).await
    }
    async fn forget(&self, key: &str) -> laravel::Result<bool> {
        self.0.forget(key).await
    }
    async fn flush(&self) -> laravel::Result<()> {
        self.0.flush().await
    }
    async fn compare_and_swap(
        &self,
        key: &str,
        current: Option<&str>,
        new: String,
        ttl: Duration,
    ) -> laravel::Result<bool> {
        self.0.compare_and_swap(key, current, new, ttl).await
    }
}

#[tokio::test]
async fn a_burst_of_concurrent_attempts_within_the_limit_all_succeed() -> laravel::Result<()> {
    let app = Application::configure()
        .replace_env(Env::from_iter([("CACHE_STORE", "remote")]))
        .with_config(|config, _| {
            config.cache.add_store("remote", StoreConfig::custom("remote"));
        })
        .with_services(|app| {
            app.cache()
                .extend("remote", |_app, _definition| async { Ok(RemoteStore::default()) });
        })
        .create();

    app.scope(async || {
        let attempts = (0..300).map(|_| rate_limit::attempt("imports", Limit::per_minute(1_000)));
        let results = futures_util::future::try_join_all(attempts).await?;

        assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 300);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn check_hit_and_clear_count_only_the_attempts_the_caller_chooses() -> laravel::Result<()> {
    let app = app();
    let limit = Limit::per_minute(3);

    app.scope(async || {
        assert_eq!(rate_limit::check("login:taylor", limit).await?.unwrap().remaining(), 3);

        for _ in 0..3 {
            rate_limit::hit("login:taylor", limit).await?;
        }
        let too_many = rate_limit::check("login:taylor", limit).await?.unwrap_err();
        assert_eq!(too_many.limit(), 3);
        assert_eq!(too_many.retry_after().as_secs(), 20);
        assert!(rate_limit::check("login:other", limit).await?.is_ok());

        rate_limit::clear("login:taylor").await?;
        assert_eq!(rate_limit::check("login:taylor", limit).await?.unwrap().remaining(), 3);

        let quota = rate_limit::attempt("login:taylor", limit).await??;
        assert_eq!((quota.limit(), quota.remaining()), (3, 2));
        Ok(())
    })
    .await
}

#[tokio::test]
async fn attempts_over_the_limit_become_a_429_with_question_marks() {
    async fn import() -> laravel::Result<&'static str> {
        rate_limit::attempt("imports", Limit::per_hour(1)).await??;
        Ok("imported")
    }

    let app = Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_routing(|routing, _| {
            routing.api(|route| {
                route.post("/imports", import);
            });
        })
        .create();

    app.post("/api/imports").await.assert_ok();
    let rejected = app.post("/api/imports").await;
    rejected
        .assert_status(429)
        .assert_header("x-ratelimit-limit", "1")
        .assert_header("x-ratelimit-remaining", "0");
    assert!(retry_after(&rejected) > 0);
}

#[tokio::test]
async fn a_throttle_in_global_middleware_counts_every_request() {
    let app = Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_middleware(|middleware, _| {
            middleware.append(Throttle::new(Limit::per_minute(2)));
        })
        .with_routing(|routing, _| {
            routing.web(|route| {
                route.get("/first", || async { "first" });
                route.get("/second", || async { "second" });
            });
        })
        .create();

    app.get("/first")
        .await
        .assert_ok()
        .assert_header("x-ratelimit-remaining", "1");
    app.get("/second").await.assert_ok();
    app.get("/first")
        .await
        .assert_status(429)
        .assert_header("x-ratelimit-limit", "2");
    app.get("/missing").await.assert_status(429);
}

#[test]
#[should_panic(expected = "a rate limit must allow at least one attempt")]
fn a_limit_allows_at_least_one_attempt() {
    let _ = Limit::per_minute(0);
}

#[tokio::test]
async fn throttle_convenience_constructors_match_limit_constructors() {
    let app = Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_routing(|routing, _| {
            routing.api(|route| {
                route
                    .get("/minute", || async { "ok" })
                    .middleware(Throttle::per_minute(2));
                route
                    .get("/second", || async { "ok" })
                    .middleware(Throttle::per_second(1));
                route.get("/hour", || async { "ok" }).middleware(Throttle::per_hour(1));
                route.get("/day", || async { "ok" }).middleware(Throttle::per_day(1));
                route
                    .get("/span", || async { "ok" })
                    .middleware(Throttle::per(1, 5.minutes()));
            });
        })
        .create();
    app.travel_to("2026-10-28T12:00:00Z".parse::<Timestamp>().unwrap());

    app.get("/api/minute").await.assert_ok();
    app.get("/api/minute").await.assert_ok();
    let rejected = app.get("/api/minute").await;
    rejected.assert_status(429);
    assert_eq!(retry_after(&rejected), 30);

    for (path, expected_wait) in [
        ("/api/second", 1),
        ("/api/hour", 3_600),
        ("/api/day", 86_400),
        ("/api/span", 300),
    ] {
        app.get(path).await.assert_ok();
        let rejected = app.get(path).await;
        rejected.assert_status(429);
        assert_eq!(retry_after(&rejected), expected_wait, "{path}");
    }
}

#[tokio::test]
async fn a_guest_behind_a_trusted_proxy_cant_leave_its_limit_by_claiming_another_address() {
    let app = Application::configure()
        .replace_env(
            [("LARAVEL_CLOUD", "1"), ("CACHE_STORE", "memory")]
                .into_iter()
                .collect(),
        )
        .with_routing(|routing, _| {
            routing.api(|route| {
                route
                    .post("/login", || async { "wrong password" })
                    .middleware(Throttle::per_minute(1));
            });
        })
        .create();

    app.post("/api/login")
        .with_ip([10, 0, 0, 1])
        .header("x-forwarded-for", "203.0.113.1, 198.51.100.7")
        .await
        .assert_ok();
    app.post("/api/login")
        .with_ip([10, 0, 0, 1])
        .header("x-forwarded-for", "203.0.113.2, 198.51.100.7")
        .await
        .assert_status(429);
}
