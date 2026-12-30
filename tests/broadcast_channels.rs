use hmac::{Hmac, KeyInit, Mac};
use laravel::Application;
use laravel::broadcast::{Channels, Member};
use laravel::config::broadcasting::Reverb;
use laravel::config::{Env, Section};
use laravel::container::Inject;
use laravel::crypt::{Cipher, Encrypter};
use laravel::foundation::ApplicationBuilder;
use laravel::http::{Json, Middleware, Next, Request, Response};
use laravel::routing::Params;
use laravel::testing::MakesHttpRequests;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::Sha256;

fn configure() -> ApplicationBuilder {
    Application::configure()
        .replace_env(Env::default())
        .with_config(|config, _| {
            config.app.key = Some(Encrypter::generate_key(Cipher::Aes256Cbc));
            config.session.driver = laravel::config::session::Driver::Memory;
            config.broadcasting.default = "reverb".into();
            config
                .broadcasting
                .add_connection("reverb", Reverb::new("app", "key", "secret"));
            config
                .broadcasting
                .add_connection("secondary", Reverb::new("other-app", "other-key", "other-secret"));
        })
}

fn application(channels: Channels) -> Application {
    configure()
        .with_services(|services| {
            services.instance(Account { id: 19 });
        })
        .with_config(|config, _| {
            config.set(Access { room: 73 });
        })
        .with_routing(move |routing, _| {
            routing.routes(move |routes| {
                routes.post("/broadcasting/auth", channels);
            });
        })
        .create()
}

fn signature(key: &str, secret: &str, message: &str) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
    mac.update(message.as_bytes());

    format!("{key}:{}", hex::encode(mac.finalize().into_bytes()))
}

struct Account {
    id: u64,
}

struct Access {
    room: u64,
}

async fn authorize_room(
    Params((account, room)): Params<(u64, u64)>,
    account_service: Inject<Account>,
) -> laravel::Result<bool> {
    Ok(account == account_service.id && room == 73)
}

#[tokio::test]
async fn plain_private_decisions_support_named_functions_and_extractors() {
    async fn authorize(Params(id): Params<u64>, account: Inject<Account>) -> bool {
        id == account.id
    }

    let mut channels = Channels::default();
    channels.private("allowed", || async { true });
    channels.private("denied.{id}", || async { false });
    channels.private("denied.19", || async { true });
    channels.private("single.{id}", |Params(id): Params<u64>| async move { id == 19 });
    channels.private("named.{id}", authorize);
    channels.private(
        "multiple.{id}",
        |account: Inject<Account>, Params(id): Params<u64>, Json(body): Json<Value>| async move {
            id == account.id && body["proof"] == "trusted"
        },
    );
    channels.private("named.invalid", || async { true });
    channels.private(
        "orders.{order}",
        |Params(order): Params<u64>, access: Section<Access>| async move { Ok(order == access.room) },
    );
    channels.private("accounts.{account}.rooms.{room}", authorize_room);
    channels.private("requests.{order}", |request: Request| async move {
        let order: u64 = request.route_as("order")?;
        Ok(order == 7 && request.route("order") == Some("7"))
    });
    let app = application(channels);

    for channel in [
        "allowed",
        "single.19",
        "named.19",
        "multiple.19",
        "orders.73",
        "accounts.19.rooms.73",
        "requests.7",
    ] {
        let wire = format!("private-{channel}");
        app.post("/broadcasting/auth")
            .json(json!({"socket_id": "3.97", "channel_name": wire, "proof": "trusted", "connection": "secondary"}))
            .await
            .assert_ok()
            .assert_exact_json(json!({"auth": signature("key", "secret", &format!("3.97:{wire}"))}));
    }
    for (channel, status) in [
        ("denied.19", 403),
        ("single.20", 403),
        ("named.20", 403),
        ("multiple.20", 403),
        ("single.invalid", 403),
        ("named.invalid", 403),
        ("multiple.invalid", 403),
        ("orders.19", 403),
        ("accounts.73.rooms.19", 403),
        ("accounts.20.rooms.73", 403),
        ("requests.8", 403),
    ] {
        app.post("/broadcasting/auth")
            .json(json!({"socket_id": "3.97", "channel_name": format!("private-{channel}"), "proof": "trusted"}))
            .await
            .assert_status(status);
    }
}

#[tokio::test]
async fn plain_presence_decisions_sign_members_and_deny_without_falling_through() {
    async fn authorize(Params(id): Params<u64>, account: Inject<Account>) -> Option<Member> {
        (id == account.id).then(|| Member::new("trusted", json!({"name": "Taylor"})).unwrap())
    }

    let mut channels = Channels::default();
    channels.presence("allowed", || async {
        Some(Member::new("trusted", json!({"name": "Taylor"})).unwrap())
    });
    channels.presence("denied.{id}", || async { None });
    channels.presence("denied.19", || async { Some(Member::new("admin", json!({})).unwrap()) });
    channels.presence("single.{id}", |Params(id): Params<u64>| async move {
        (id == 19).then(|| Member::new("trusted", json!({"name": "Taylor"})).unwrap())
    });
    channels.presence("named.{id}", authorize);
    let app = application(channels);

    for channel in ["allowed", "single.19", "named.19"] {
        let wire = format!("presence-{channel}");
        let response = app
            .post("/broadcasting/auth")
            .json(json!({"socket_id": "3.97", "channel_name": wire, "user_id": "forged"}))
            .await;
        response.assert_ok();
        let body = response.json();
        let data = body["channel_data"].as_str().unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(data).unwrap(),
            json!({"user_id": "trusted", "user_info": {"name": "Taylor"}})
        );
        response.assert_exact_json(json!({
            "channel_data": data,
            "auth": signature("key", "secret", &format!("3.97:{wire}:{data}"))
        }));
    }
    for (channel, status) in [
        ("denied.19", 403),
        ("single.20", 403),
        ("named.20", 403),
        ("single.invalid", 403),
        ("named.invalid", 403),
    ] {
        app.post("/broadcasting/auth")
            .json(json!({"socket_id": "3.97", "channel_name": format!("presence-{channel}")}))
            .await
            .assert_status(status);
    }
}

#[derive(Deserialize)]
struct Room {
    account: u64,
    room: u64,
}

#[derive(Clone)]
struct Authenticated {
    account: u64,
    user: &'static str,
}

struct Authenticate;

impl Middleware for Authenticate {
    async fn handle(&self, mut request: Request, next: Next) -> laravel::Result<Response> {
        request.extensions_mut().insert(Authenticated {
            account: 19,
            user: "member-42",
        });

        Ok(next.run(request).await)
    }
}

async fn authorize_presence(Params(room): Params<Room>, request: Request) -> laravel::Result<Option<Member>> {
    let identity = request.extension::<Authenticated>().unwrap();
    if room.account != identity.account || room.room != 73 || request.session()?.get::<u64>("account") != Some(19) {
        return Ok(None);
    }
    let body: serde_json::Map<String, serde_json::Value> = request.parse()?;
    assert_eq!(body["user_id"], json!("forged-admin"));
    assert_eq!(body["extra"], json!({"nested": [9, 2]}));
    request.session()?.put("authorized_room", room.room);

    Ok(Some(Member::new(
        identity.user,
        json!({"name": "Zoë: West", "role": "reader"}),
    )?))
}

#[tokio::test]
async fn presence_uses_trusted_identity_and_preserves_body_extensions_and_session() {
    let mut channels = Channels::default();
    channels.presence("accounts.{account}.rooms.{room}", authorize_presence);
    let app = configure()
        .with_routing(move |routing, _| {
            routing.web(move |routes| {
                routes.post("/broadcasting/auth", channels).middleware(Authenticate);
            });
        })
        .create();
    let response = app
        .post("/broadcasting/auth")
        .with_session(json!({"account": 19}))
        .json(json!({
            "socket_id": "812.305", "channel_name": "presence-accounts.19.rooms.73",
            "user_id": "forged-admin", "extra": {"nested": [9, 2]}
        }))
        .await;
    response.assert_ok().assert_session_has("authorized_room", 73);
    let body = response.json();
    let channel_data = body["channel_data"].as_str().expect("presence data is a JSON string");
    assert_eq!(
        serde_json::from_str::<Value>(channel_data).unwrap(),
        json!({"user_id": "member-42", "user_info": {"name": "Zoë: West", "role": "reader"}})
    );
    response.assert_exact_json(json!({
        "channel_data": channel_data,
        "auth": signature("key", "secret", &format!("812.305:presence-accounts.19.rooms.73:{channel_data}"))
    }));

    app.post("/broadcasting/auth")
        .with_session(json!({"account": 19}))
        .json(json!({
            "socket_id": "812.305", "channel_name": "presence-accounts.20.rooms.73",
            "user_id": "member-42", "account_id": 19
        }))
        .await
        .assert_forbidden()
        .assert_session_missing("authorized_room");
}

#[tokio::test]
async fn log_and_discard_connections_do_not_issue_subscription_grants() {
    for driver in ["log", "discard"] {
        let app = Application::configure()
            .replace_env(Env::from_iter([("BROADCAST_CONNECTION", driver)]))
            .with_routing(|routing, _| {
                routing.routes(|routes| {
                    let mut channels = Channels::default();
                    channels.private("orders.{order}", || async { Ok(true) });
                    channels.presence("rooms.{room}", || async {
                        Ok(Some(Member::new("trusted", json!({"name": "Taylor"}))?))
                    });
                    routes.post("/broadcasting/auth", channels);
                });
            })
            .create();
        for channel in ["private-orders.42", "presence-rooms.9"] {
            app.post("/broadcasting/auth")
                .json(json!({"socket_id": "13.27", "channel_name": channel}))
                .await
                .assert_forbidden();
        }
    }
}

#[tokio::test]
async fn matching_is_whole_channel_kind_specific_and_strips_only_one_prefix() {
    let mut channels = Channels::default();
    channels.private("orders.{id}", |Params(id): Params<String>| async move {
        Ok(id == "west_73")
    });
    channels.presence("rooms.{id}", || async { Ok(Some(Member::new("42", json!({}))?)) });
    channels.private(
        "private-vault.{id}",
        |Params(id): Params<u64>| async move { Ok(id == 9) },
    );
    let app = application(channels);

    for channel in ["private-orders.west_73", "private-private-vault.9", "presence-rooms.4"] {
        app.post("/broadcasting/auth")
            .json(json!({"socket_id": "3.97", "channel_name": channel}))
            .await
            .assert_ok();
    }
    for channel in [
        "orders.west_73",
        "private-orders.west_73.extra",
        "private-orders",
        "private-notorders.west_73",
        "private-ordersX.west_73",
        "private-unknown.west_73",
        "presence-orders.west_73",
        "private-rooms.4",
        "private-vault.9",
        "private-private-orders.west_73",
    ] {
        app.post("/broadcasting/auth")
            .json(json!({"socket_id": "3.97", "channel_name": channel}))
            .await
            .assert_forbidden();
    }
}

#[tokio::test]
async fn denial_and_callback_errors_never_fall_through_to_later_matches() {
    let mut channels = Channels::default();
    channels.private("orders.{id}", || async { Ok(false) });
    channels.private("orders.73", || async { Ok(true) });
    channels.presence("rooms.{id}", || async { Ok(None) });
    channels.presence("rooms.73", || async { Ok(Some(Member::new("admin", json!({}))?)) });
    channels.private("errors.{id}", || async {
        Err::<bool, _>(laravel::abort_with(503, "Authorization service unavailable"))
    });
    channels.private("errors.73", || async { Ok(true) });
    channels.presence("failures.{id}", || async {
        Err::<Option<Member>, _>(laravel::abort_with(503, "Membership service unavailable"))
    });
    channels.presence("failures.73", || async { Ok(Some(Member::new("admin", json!({}))?)) });
    let app = application(channels);

    for (channel, status) in [
        ("private-orders.73", 403),
        ("presence-rooms.73", 403),
        ("private-errors.73", 503),
        ("presence-failures.73", 503),
    ] {
        app.post("/broadcasting/auth")
            .json(json!({"socket_id": "3.97", "channel_name": channel}))
            .await
            .assert_status(status);
    }
}

#[tokio::test]
async fn malformed_authorization_inputs_are_bad_requests() {
    let mut channels = Channels::default();
    channels.private("orders.{id}", || async { Ok(true) });
    let app = application(channels);
    for body in [
        json!({}),
        json!({"socket_id": "3.97"}),
        json!({"channel_name": "private-orders.73"}),
        json!({"socket_id": 397, "channel_name": "private-orders.73"}),
        json!({"socket_id": [3, 97], "channel_name": "private-orders.73"}),
        json!({"socket_id": "3.97", "channel_name": 73}),
        json!({"socket_id": "3.97", "channel_name": null}),
        json!({"socket_id": "3.97", "channel_name": "private-bad/name"}),
        json!({"socket_id": "3.97", "channel_name": "private-"}),
        json!({"socket_id": "3.97", "channel_name": format!("private-{}", "a".repeat(193))}),
    ] {
        app.post("/broadcasting/auth").json(body).await.assert_status(400);
    }
    for socket in ["", "1", ".2", "1.", "1.2.3", "one.2", "-1.2", "1.\n2"] {
        app.post("/broadcasting/auth")
            .json(json!({"socket_id": socket, "channel_name": "private-orders.73"}))
            .await
            .assert_status(400);
    }
}

#[tokio::test]
async fn explicit_connection_credentials_cannot_be_overridden_by_submitted_input() {
    let mut channels = Channels::default();
    channels.via("secondary").private("orders.{id}", || async { Ok(true) });
    let app = application(channels);
    for connection in ["reverb", "secondary", "unconfigured"] {
        app.post("/broadcasting/auth")
            .json(json!({"socket_id": "91.4", "channel_name": "private-orders.73", "connection": connection}))
            .await
            .assert_ok()
            .assert_exact_json(json!({
                "auth": signature("other-key", "other-secret", "91.4:private-orders.73")
            }));
    }
}

#[tokio::test]
async fn convenience_route_keeps_web_sessions_and_csrf_protection() {
    let app = configure()
        .with_routing(|routing, _| {
            routing.channels(|channels| {
                channels.private("session.{id}", |Params(id): Params<u64>, request: Request| async move {
                    Ok(request.session()?.get::<u64>("account") == Some(id))
                });
            });
            routing.web(|routes| {
                routes.get("/token", |request: Request| async move {
                    request.session()?.put("account", 19_u64);
                    Ok::<_, laravel::Error>(request.session()?.token())
                });
                routes.get("/flash", |request: Request| async move {
                    request.session()?.flash("notice", "saved for navigation");
                    Ok::<_, laravel::Error>(())
                });
                routes.get("/notice", |request: Request| async move {
                    Ok::<_, laravel::Error>(Json(request.session()?.get::<String>("notice")))
                });
            });
        })
        .create();
    let page = app.get("/token").await;
    page.assert_ok();
    let token = page.text();
    for given in [None, Some("forged")] {
        let mut request = app
            .post("/broadcasting/auth")
            .with_cookies_from(&page)
            .header("sec-fetch-site", "cross-site")
            .json(json!({"socket_id": "91.4", "channel_name": "private-session.19"}));
        if let Some(given) = given {
            request = request.header("x-csrf-token", given);
        }
        request.await.assert_status(403);
    }
    let flashed = app.get("/flash").with_cookies_from(&page).await;
    let grant = app
        .post("/broadcasting/auth")
        .with_cookies_from(&flashed)
        .header("sec-fetch-site", "cross-site")
        .header("x-csrf-token", &token)
        .form([("socket_id", "91.4"), ("channel_name", "private-session.19")])
        .await;
    grant
        .assert_ok()
        .assert_exact_json(json!({"auth": signature("key", "secret", "91.4:private-session.19")}));
    app.get("/notice")
        .with_cookies_from(&grant)
        .await
        .assert_ok()
        .assert_exact_json(json!("saved for navigation"));
    app.get("/broadcasting/auth").await.assert_method_not_allowed();
}

#[cfg(feature = "database-sqlite")]
mod models {
    use laravel::broadcast::{self, Channels};
    use laravel::config::database::ConnectionConfig;
    use laravel::db;
    use laravel::event::Event;
    use laravel::model::{BelongsTo, create, model};
    use laravel::testing::MakesHttpRequests;
    use serde_json::json;

    use super::{configure, signature};

    #[model(route_key = "slug")]
    pub struct Team {
        pub id: i64,
        pub slug: String,
    }

    #[model]
    pub struct Order {
        pub id: i64,
        pub team_id: i64,
        pub total: i64,
        #[belongs_to]
        pub team: BelongsTo<Team>,
    }

    #[model]
    pub struct Note {
        pub id: i64,
    }

    #[derive(Event)]
    #[event(broadcast(private = "teams.{team}.orders.{order}"))]
    struct OrderShipped {
        team: Team,
        order: Order,
    }

    fn with_database() -> super::ApplicationBuilder {
        configure().with_config(|config, _| {
            let mut connection = ConnectionConfig::new("sqlite::memory:");
            connection.max_connections = 1;
            config.database.default = "app".into();
            config.database.add_connection("app", connection);
        })
    }

    async fn create_tables() -> laravel::Result<()> {
        let connection = db::default_connection()?;
        connection
            .schema()
            .create("teams", |table| {
                table.id();
                table.string("slug");
            })
            .await?;
        connection
            .schema()
            .create("orders", |table| {
                table.id();
                table.big_integer("team_id");
                table.big_integer("total");
            })
            .await?;
        Ok(())
    }

    fn application() -> laravel::Application {
        let mut channels = Channels::default();
        channels.private("teams.{team}", |team: Team| async move { Ok(team.slug != "closed") });
        channels.private("teams.{team}.orders.{order}", |team: Team, order: Order| async move {
            Ok(order.team_id == team.id && order.total < 100)
        });

        with_database()
            .with_routing(move |routing, _| {
                routing.routes(move |routes| {
                    routes.post("/broadcasting/auth", channels);
                });
            })
            .create()
    }

    #[tokio::test]
    async fn channel_callbacks_bind_models_by_route_key_and_refuse_missing_ones() -> laravel::Result<()> {
        let app = application();
        let (laravel, order) = app
            .scope(async || {
                create_tables().await?;
                let laravel = create!(Team { id: 7, slug: "laravel" }).await?;
                create!(Team { id: 8, slug: "closed" }).await?;
                let order = create!(Order {
                    id: 42,
                    team: &laravel,
                    total: 10
                })
                .await?;
                create!(Order {
                    id: 43,
                    team_id: 8,
                    total: 10
                })
                .await?;
                create!(Order {
                    id: 44,
                    team: &laravel,
                    total: 500
                })
                .await?;
                Ok::<_, laravel::Error>((laravel, order))
            })
            .await?;

        let broadcasts = app.scope(async || broadcast::fake()).await;
        app.scope(async || OrderShipped { team: laravel, order }.dispatch().await)
            .await?;
        broadcasts
            .assert_broadcasted_where::<OrderShipped>(|event| event.channels == ["private-teams.laravel.orders.42"]);

        for channel in ["private-teams.laravel", "private-teams.laravel.orders.42"] {
            app.post("/broadcasting/auth")
                .json(json!({"socket_id": "3.97", "channel_name": channel}))
                .await
                .assert_ok()
                .assert_exact_json(json!({"auth": signature("key", "secret", &format!("3.97:{channel}"))}));
        }
        for channel in [
            // The callback refuses...
            "private-teams.closed",
            "private-teams.laravel.orders.44",
            // No team has the slug, or no order has the key...
            "private-teams.7",
            "private-teams.laravel.orders.99",
            // The key doesn't parse...
            "private-teams.laravel.orders.forty-two",
            // The order belongs to another team...
            "private-teams.laravel.orders.43",
        ] {
            app.post("/broadcasting/auth")
                .json(json!({"socket_id": "3.97", "channel_name": channel}))
                .await
                .assert_forbidden();
        }

        Ok(())
    }

    #[tokio::test]
    async fn convenience_channels_scope_nested_models_without_calling_the_callback() -> laravel::Result<()> {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let calls = Arc::new(AtomicUsize::new(0));
        let app = with_database()
            .with_routing({
                let calls = Arc::clone(&calls);
                move |routing, _| {
                    routing.channels(move |channels| {
                        channels.private("teams.{team}.orders.{order}", move |_team: Team, _order: Order| {
                            let calls = Arc::clone(&calls);
                            async move {
                                calls.fetch_add(1, Ordering::SeqCst);
                                Ok(true)
                            }
                        });
                        channels.private("teams.{team}.notes.{note}", |_team: Team, _note: Note| async move {
                            Ok(true)
                        });
                    });
                }
            })
            .create();

        app.scope(async || {
            create_tables().await?;
            db::default_connection()?
                .schema()
                .create("notes", |table| {
                    table.id();
                })
                .await?;
            let laravel = create!(Team { id: 7, slug: "laravel" }).await?;
            let other = create!(Team { id: 8, slug: "other" }).await?;
            create!(Note { id: 1 }).await?;
            create!(Order {
                id: 42,
                team: &laravel,
                total: 10
            })
            .await?;
            create!(Order {
                id: 43,
                team: &other,
                total: 10
            })
            .await?;
            Ok::<_, laravel::Error>(())
        })
        .await?;

        app.post("/broadcasting/auth")
            .json(json!({"socket_id": "3.97", "channel_name": "private-teams.laravel.orders.42"}))
            .await
            .assert_ok();
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // Order 43 belongs to `other`, so scoped binding must reject it before the callback runs...
        app.post("/broadcasting/auth")
            .json(json!({"socket_id": "3.97", "channel_name": "private-teams.laravel.orders.43"}))
            .await
            .assert_forbidden();
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // `Note` has no relationship to `Team`, so scoped binding is misconfigured...
        app.post("/broadcasting/auth")
            .json(json!({"socket_id": "3.97", "channel_name": "private-teams.laravel.notes.1"}))
            .await
            .assert_internal_server_error();

        Ok(())
    }
}

#[tokio::test]
async fn channels_with_authenticated_user_deny_guests_with_403_even_with_a_login_page() {
    use laravel::auth::{Authenticatable, Authenticated, RememberToken, UserProvider};
    use laravel::hash::PasswordHash;

    #[derive(Clone, Authenticatable)]
    struct Member {
        id: u64,
        password: Option<PasswordHash>,
        remember_token: Option<RememberToken>,
    }

    struct Members;

    impl UserProvider for Members {
        type User = Member;

        async fn find(&self, id: &u64) -> laravel::Result<Option<Member>> {
            Ok(Some(Member {
                id: *id,
                password: None,
                remember_token: None,
            }))
        }

        async fn find_for_login(&self, _: &str) -> laravel::Result<Option<Member>> {
            Ok(None)
        }

        async fn update_password(&self, _: &Member, _: &PasswordHash) -> laravel::Result<()> {
            Ok(())
        }

        async fn update_remember_token(&self, _: &Member, _: &str) -> laravel::Result<()> {
            Ok(())
        }
    }

    let app = configure()
        .with_services(|app| {
            app.instance(Members);
        })
        .with_auth(|auth, _| {
            auth.session::<Members>();
        })
        .with_routing(|routing, _| {
            routing.channels(|channel| {
                channel.private(
                    "orders.{order}",
                    async |user: Authenticated<Member>, Params(order): Params<u64>| user.id == order,
                );
                channel.presence(
                    "rooms.{room}",
                    async |user: Authenticated<Member>, Params(room): Params<u64>| {
                        if room == 7 {
                            Ok(Some(laravel::broadcast::Member::new(
                                user.id.to_string(),
                                json!({ "id": user.id }),
                            )?))
                        } else {
                            Ok(None)
                        }
                    },
                );
            });
        })
        .create();

    let member = Member {
        id: 42,
        password: None,
        remember_token: None,
    };

    // Form-encoded guest request (as Echo sends) gets 403, not a 302 redirect to /login...
    app.post("/broadcasting/auth")
        .form([("socket_id", "3.97"), ("channel_name", "private-orders.42")])
        .await
        .assert_forbidden();
    app.post("/broadcasting/auth")
        .json(json!({"socket_id": "3.97", "channel_name": "presence-rooms.7"}))
        .await
        .assert_forbidden();

    app.post("/broadcasting/auth")
        .acting_as(&member)
        .form([("socket_id", "3.97"), ("channel_name", "private-orders.42")])
        .await
        .assert_ok();
    app.post("/broadcasting/auth")
        .acting_as(&member)
        .form([("socket_id", "3.97"), ("channel_name", "private-orders.99")])
        .await
        .assert_forbidden();
    app.post("/broadcasting/auth")
        .acting_as(&member)
        .form([("socket_id", "3.97"), ("channel_name", "presence-rooms.7")])
        .await
        .assert_ok();
}
