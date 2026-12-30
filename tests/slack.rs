use hmac::{Hmac, KeyInit, Mac};
use laravel::Application;
use laravel::config::Env;
use laravel::crypt::{Cipher, Encrypter};
use laravel::http::client;
use laravel::notification;
use laravel::notification::{ReceivesSlack, Slack};
use laravel::routing::Router;
use laravel::slack::{self, Button, Image, Interaction, Message, Route, Section, Select, UsersSelect};
use laravel::testing::MakesHttpRequests;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::Sha256;

const SECRET: &str = "8f742231b10e8888abcd99yyyzzz85a5";

struct Team {
    route: Option<Route>,
}

impl Team {
    fn on(route: impl Into<Route>) -> Self {
        Self {
            route: Some(route.into()),
        }
    }
}

impl ReceivesSlack for Team {
    fn slack_route(&self) -> Option<Route> {
        self.route.clone()
    }
}

#[derive(Serialize, Deserialize)]
struct Refund {
    invoice: u64,
}

#[slack::action(name = "tests.refund")]
impl Refund {
    async fn handle(self, interaction: &Interaction) -> laravel::Result<()> {
        let text = slack::markdown!(
            "Invoice #{} refunded by {}",
            self.invoice,
            slack::mention(interaction.user_id())
        );

        interaction.update(text).await
    }
}

#[derive(Serialize, Deserialize)]
struct SetPriority {
    level: u8,
}

#[slack::action(name = "tests.priority")]
impl SetPriority {
    async fn handle(self, interaction: &Interaction) -> laravel::Result<()> {
        let (channel, ts) = (interaction.channel_id(), interaction.message_ts());

        interaction
            .reply(format!("Priority {} for {ts} in {channel}", self.level))
            .await
    }
}

#[derive(Serialize, Deserialize)]
struct Assign {
    incident: u64,
}

#[slack::action(name = "tests.assign")]
impl Assign {
    async fn handle(self, interaction: &Interaction) -> laravel::Result<()> {
        let user = interaction.selected_user().unwrap_or("nobody");

        interaction
            .reply(slack::markdown!(
                "#{} assigned to {}",
                self.incident,
                slack::mention(user)
            ))
            .await
    }
}

struct InvoicePaid {
    customer: &'static str,
}

#[notification]
impl InvoicePaid {
    fn slack(&self, _: &Team) -> laravel::Result<Message> {
        Ok(Message::new(format!("{} paid invoice #42", self.customer))
            .header("Invoice paid")
            .section(
                Section::new(slack::markdown!(
                    "*{}* paid {}",
                    self.customer,
                    slack::link("https://forge.test/invoices/42", "invoice #42")
                ))
                .field("Amount", "$1,200 & tax")
                .accessory(Image::new("https://forge.test/logo.png", "Forge")),
            )
            .divider()
            .actions((
                Button::link("View", "https://forge.test/invoices/42").primary(),
                Button::action("Refund", Refund { invoice: 42 })
                    .danger()
                    .confirm("Refund $1,200?"),
                Select::new("Priority")
                    .option("Low", SetPriority { level: 1 })
                    .option("High", SetPriority { level: 2 }),
                UsersSelect::new("Assign", Assign { incident: 42 }),
            ))
            .context(["Sent by Forge"])
            .thread("1700000000.000100"))
    }
}

// Has a header longer than Slack's 150 characters...
struct TooLong;

#[notification]
impl TooLong {
    fn slack(&self, _: &Team) -> Message {
        Message::new("Long").header("x".repeat(151))
    }
}

fn app() -> Application {
    Application::configure()
        .replace_env(Env::from_iter([
            ("SLACK_BOT_TOKEN", "xoxb-default"),
            ("SLACK_SIGNING_SECRET", SECRET),
        ]))
        .with_config(|config, _| {
            config.app.key = Some(Encrypter::generate_key(Cipher::Aes256Cbc));
            config.queue.default = "sync".into();
        })
        .with_routing(|routing, _| {
            routing.api(|route: &mut Router| {
                route.post("/slack/interactions", slack::interactions);
            });
        })
        .create()
}

fn slack_accepts() -> client::FakeResponse {
    client::response().json(json!({ "ok": true, "channel": "C1", "ts": "1.2" }))
}

/// The blocks Slack received, with the action IDs, which hash what each element carries, taken out.
fn without_action_ids(mut body: Value) -> (Value, Vec<String>) {
    let mut ids = Vec::new();
    for element in body["blocks"][3]["elements"].as_array_mut().unwrap() {
        if let Some(id) = element.as_object_mut().unwrap().remove("action_id") {
            ids.push(id.as_str().unwrap().to_owned());
        }
    }

    (body, ids)
}

#[tokio::test]
async fn notifications_post_block_kit_messages_with_the_routes_token() {
    app()
        .scope(async || {
            let http = client::fake().with("slack.com/api/chat.postMessage", slack_accepts());
            let team = Team::on(Route::channel("C0123").token("xoxb-team"));

            notification::to(&team)
                .send(InvoicePaid { customer: "<!channel>" })
                .await
                .unwrap();

            let sent = http.sent();
            assert_eq!(sent.len(), 1);
            assert_eq!(sent[0].url(), "https://slack.com/api/chat.postMessage");
            assert_eq!(sent[0].header("authorization"), Some("Bearer xoxb-team"));
            let (body, ids) = without_action_ids(sent[0].json().unwrap());
            let plain = |text: &str| json!({ "type": "plain_text", "text": text });
            assert_eq!(
                body,
                json!({
                    "channel": "C0123",
                    "text": "&lt;!channel&gt; paid invoice #42",
                    "thread_ts": "1700000000.000100",
                    "blocks": [
                        { "type": "header", "text": plain("Invoice paid") },
                        {
                            "type": "section",
                            "text": { "type": "mrkdwn", "text": "*&lt;!channel&gt;* paid <https://forge.test/invoices/42|invoice #42>" },
                            "fields": [{ "type": "mrkdwn", "text": "*Amount*\n$1,200 &amp; tax" }],
                            "accessory": { "type": "image", "image_url": "https://forge.test/logo.png", "alt_text": "Forge" },
                        },
                        { "type": "divider" },
                        {
                            "type": "actions",
                            "elements": [
                                { "type": "button", "text": plain("View"), "url": "https://forge.test/invoices/42", "style": "primary" },
                                {
                                    "type": "button",
                                    "text": plain("Refund"),
                                    "value": "{\"invoice\":42}",
                                    "style": "danger",
                                    "confirm": {
                                        "title": plain("Are you sure?"),
                                        "text": plain("Refund $1,200?"),
                                        "confirm": plain("Confirm"),
                                        "deny": plain("Cancel"),
                                    },
                                },
                                {
                                    "type": "static_select",
                                    "placeholder": plain("Priority"),
                                    "options": [
                                        { "text": plain("Low"), "value": "{\"level\":1}" },
                                        { "text": plain("High"), "value": "{\"level\":2}" },
                                    ],
                                },
                                { "type": "users_select", "placeholder": plain("Assign") },
                            ],
                        },
                        { "type": "context", "elements": [{ "type": "mrkdwn", "text": "Sent by Forge" }] },
                    ],
                })
            );
            assert!(ids[0].starts_with("tests.refund#") && ids[1].starts_with("tests.priority#"), "{ids:?}");
            assert_eq!(ids[2], "tests.assign#{\"incident\":42}");
        })
        .await;
}

#[tokio::test]
async fn routes_without_a_token_use_the_bot_token_and_webhooks_use_none() {
    app()
        .scope(async || {
            let http = client::fake()
                .with("slack.com/api/chat.postMessage", slack_accepts())
                .with("hooks.slack.com/*", client::response().body("ok"));
            let teams = [
                Team::on("#ops"),
                Team::on("https://hooks.slack.com/services/T0/B0/X"),
                Team { route: None },
            ];

            notification::to(&teams[..])
                .send(InvoicePaid { customer: "Taylor" })
                .await
                .unwrap();

            let sent = http.sent();
            assert_eq!(sent.len(), 2);
            assert_eq!(sent[0].header("authorization"), Some("Bearer xoxb-default"));
            assert_eq!(sent[0].json::<Value>().unwrap()["channel"], "#ops");
            assert_eq!(sent[1].url(), "https://hooks.slack.com/services/T0/B0/X");
            assert_eq!(sent[1].header("authorization"), None);
            assert_eq!(sent[1].json::<Value>().unwrap()["text"], "Taylor paid invoice #42");
        })
        .await;
}

#[tokio::test]
async fn messages_over_slacks_limits_fail_before_any_is_sent() {
    app()
        .scope(async || {
            let http = client::fake().with("slack.com/*", slack_accepts());
            let teams = [Team::on("C1"), Team::on("C2")];

            let error = notification::to(&teams[..]).send(TooLong).await.unwrap_err();
            let notifications = notification::fake();
            let faked = notification::to(&teams[..]).send(TooLong).await.unwrap_err();

            assert!(
                error
                    .to_string()
                    .contains("block 1 (header): text has 151 characters; Slack allows 150"),
                "{error}"
            );
            assert_eq!(faked.to_string(), error.to_string());
            http.assert_nothing_sent();
            notifications.assert_nothing_sent();
        })
        .await;
}

#[tokio::test]
async fn the_notification_fake_records_slack_messages() {
    app()
        .scope(async || {
            let notifications = notification::fake();
            let ops = Team::on("C1");

            notification::to(&ops)
                .queue(InvoicePaid { customer: "Taylor" })
                .await
                .unwrap();

            notifications
                .assert_sent_to_where::<InvoicePaid>(&ops, |sent| {
                    sent.message::<Slack>()
                        .is_some_and(|message| message.text() == "Taylor paid invoice #42")
                })
                .assert_not_sent_to::<InvoicePaid>(&Team::on("C2"));
        })
        .await;
}

/// The body and headers of an interaction request signed with `secret` `age` seconds ago.
fn signed(payload: &Value, age: u64, secret: &str) -> (String, String, String) {
    let body = serde_urlencoded::to_string([("payload", payload.to_string())]).unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let timestamp = (now - age).to_string();
    let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(secret.as_bytes()).unwrap();
    mac.update(format!("v0:{timestamp}:{body}").as_bytes());

    (
        body,
        timestamp,
        format!("v0={}", hex::encode(mac.finalize().into_bytes())),
    )
}

/// A `block_actions` payload for one element of the message, as Slack sends it.
fn clicked(element: &Value, used: Value) -> Value {
    // Slack makes up an action ID for an element without one, such as a link button...
    let id = element.get("action_id").cloned().unwrap_or_else(|| "WaXA".into());
    let mut action = json!({ "type": element["type"], "action_id": id, "block_id": "b1" });
    if let Value::Object(used) = used {
        action.as_object_mut().unwrap().extend(used);
    }

    json!({
        "type": "block_actions",
        "user": { "id": "U777", "team_id": "T1" },
        "team": { "id": "T1" },
        "container": { "type": "message", "channel_id": "C0123", "message_ts": "1.2", "is_ephemeral": false },
        "response_url": "https://hooks.slack.com/actions/T1/1/xyz",
        "actions": [action],
    })
}

#[tokio::test]
async fn buttons_and_menus_run_their_actions_with_the_interaction() {
    let app = app();
    app.scope(async || {
        let http = client::fake()
            .with("slack.com/api/chat.postMessage", slack_accepts())
            .with(
                "hooks.slack.com/actions/*",
                client::response().json(json!({ "ok": true })),
            );
        notification::to(&Team::on("C0123"))
            .send(InvoicePaid { customer: "Taylor" })
            .await
            .unwrap();
        let sent: Value = http.sent()[0].json().unwrap();
        let elements = &sent["blocks"][3]["elements"];

        for (element, used) in [
            (&elements[0], json!({})),
            (&elements[1], json!({ "value": elements[1]["value"] })),
            (
                &elements[2],
                json!({ "selected_option": { "value": elements[2]["options"][1]["value"] } }),
            ),
            (&elements[3], json!({ "selected_user": "U999" })),
        ] {
            let (body, timestamp, signature) = signed(&clicked(element, used), 10, SECRET);
            app.post("/api/slack/interactions")
                .header("content-type", "application/x-www-form-urlencoded")
                .header("x-slack-request-timestamp", &timestamp)
                .header("x-slack-signature", &signature)
                .body(body)
                .await
                .assert_ok();
        }
        let mut outside_a_message = clicked(&elements[1], json!({ "value": elements[1]["value"] }));
        outside_a_message.as_object_mut().unwrap().remove("container");
        let (body, timestamp, signature) = signed(&outside_a_message, 10, SECRET);
        app.post("/api/slack/interactions")
            .header("x-slack-request-timestamp", &timestamp)
            .header("x-slack-signature", &signature)
            .body(body)
            .await
            .assert_status(400);

        let replies: Vec<Value> = http.sent()[1..]
            .iter()
            .map(|request| {
                assert_eq!(request.url(), "https://hooks.slack.com/actions/T1/1/xyz");
                request.json().unwrap()
            })
            .collect();
        assert_eq!(
            replies,
            [
                json!({ "text": "Invoice #42 refunded by <@U777>", "replace_original": true }),
                json!({ "text": "Priority 2 for 1.2 in C0123", "response_type": "ephemeral", "replace_original": false }),
                json!({ "text": "#42 assigned to <@U999>", "response_type": "ephemeral", "replace_original": false }),
            ]
        );
    })
    .await;
}

#[tokio::test]
async fn interactions_slack_didnt_sign_just_now_are_refused() {
    let app = app();
    app.scope(async || {
        let http = client::fake().prevent_stray_requests();
        let payload = clicked(
            &json!({ "type": "button", "action_id": "tests.refund#0" }),
            json!({ "value": "{\"invoice\":1}" }),
        );
        let (body, timestamp, signature) = signed(&payload, 0, SECRET);
        let (stale_body, stale_timestamp, stale_signature) = signed(&payload, 6 * 60, SECRET);

        for (body, timestamp, signature) in [
            (body.clone(), timestamp.clone(), "v0=00".to_owned()),
            (format!("{body}&x=1"), timestamp, signature),
            (stale_body, stale_timestamp, stale_signature),
        ] {
            app.post("/api/slack/interactions")
                .header("x-slack-request-timestamp", &timestamp)
                .header("x-slack-signature", &signature)
                .body(body)
                .await
                .assert_status(401);
        }
        app.post("/api/slack/interactions").body(body).await.assert_status(401);
        http.assert_nothing_sent();
    })
    .await;
}

#[tokio::test]
async fn an_empty_signing_secret_lets_no_request_through() {
    let app = Application::configure()
        .with_config(|config, _| config.slack.signing_secret = Some(String::new()))
        .with_routing(|routing, _| {
            routing.api(|route: &mut Router| {
                route.post("/slack/interactions", slack::interactions);
            });
        })
        .create();
    app.scope(async || {
        let payload = clicked(
            &json!({ "type": "button", "action_id": "tests.unregistered#0" }),
            json!({ "value": "{\"invoice\":1}" }),
        );
        let (body, timestamp, signature) = signed(&payload, 0, "");

        app.post("/api/slack/interactions")
            .header("x-slack-request-timestamp", &timestamp)
            .header("x-slack-signature", &signature)
            .body(body)
            .await
            .assert_status(500);
    })
    .await;
}

#[tokio::test]
async fn failures_never_show_the_webhook_url() {
    app()
        .scope(async || {
            let team = Team::on("https://hooks.slack.com/services/T0/B0/SECRET");

            for response in [
                client::response().status(404).body("no_service"),
                client::response().status(500),
            ] {
                let _http = client::fake().with("hooks.slack.com/*", response);

                let error = notification::to(&team)
                    .send(InvoicePaid { customer: "Taylor" })
                    .await
                    .unwrap_err();

                assert!(!format!("{error:?}").contains("SECRET"), "{error:?}");
            }
            let _http = client::fake().with("hooks.slack.com/*", client::failed_connection());
            let error = notification::to(&team)
                .send(InvoicePaid { customer: "Taylor" })
                .await
                .unwrap_err();
            assert!(!format!("{error:?}").contains("SECRET"), "{error:?}");
        })
        .await;
}

fn distributed() -> Application {
    Application::configure()
        .replace_env(Env::from_iter([
            ("SLACK_CLIENT_ID", "123.456"),
            ("SLACK_CLIENT_SECRET", "client-secret"),
        ]))
        .create()
}

#[tokio::test]
async fn authorize_url_asks_for_the_bot_scopes_with_encoded_state() {
    distributed()
        .scope(async || {
            let built = slack::authorize_url("s&t=1", ["chat:write", "incoming-webhook"]).unwrap();
            let parsed = url::Url::parse(&built).unwrap();

            assert_eq!(parsed.scheme(), "https");
            assert_eq!(parsed.host_str(), Some("slack.com"));
            assert_eq!(parsed.path(), "/oauth/v2/authorize");
            let query: std::collections::BTreeMap<String, String> = parsed.query_pairs().into_owned().collect();
            assert_eq!(
                query,
                std::collections::BTreeMap::from([
                    ("client_id".to_owned(), "123.456".to_owned()),
                    ("scope".to_owned(), "chat:write,incoming-webhook".to_owned()),
                    ("state".to_owned(), "s&t=1".to_owned()),
                ])
            );
        })
        .await;
}

#[tokio::test]
async fn authorize_url_requires_a_non_empty_client_id() {
    for env in [Env::default(), Env::from_iter([("SLACK_CLIENT_ID", "")])] {
        Application::configure()
            .replace_env(env)
            .create()
            .scope(async || {
                let error = slack::authorize_url("state-1", ["chat:write"]).unwrap_err();
                assert!(error.to_string().contains("SLACK_CLIENT_ID"), "{error}");
            })
            .await;
    }
}

#[tokio::test]
async fn install_trades_the_code_for_the_workspaces_bot_token() {
    distributed()
        .scope(async || {
            let http = client::fake().with(
                "slack.com/api/oauth.v2.access",
                client::response().json(json!({
                    "ok": true,
                    "access_token": "xoxb-installed",
                    "scope": "chat:write,incoming-webhook",
                    "bot_user_id": "U0BOT",
                    "team": { "id": "T0123", "name": "Acme" },
                    "incoming_webhook": {
                        "channel_id": "C0123",
                        "channel": "#deploys",
                        "url": "https://hooks.slack.com/services/T0/B0/X",
                    },
                })),
            );

            let installation = slack::install("code-1").await.unwrap();

            assert_eq!(
                installation,
                slack::Installation {
                    bot_token: "xoxb-installed".to_owned(),
                    bot_user_id: "U0BOT".to_owned(),
                    team_id: "T0123".to_owned(),
                    team_name: "Acme".to_owned(),
                    scopes: vec!["chat:write".to_owned(), "incoming-webhook".to_owned()],
                    webhook: Some(slack::Webhook {
                        channel_id: "C0123".to_owned(),
                        channel: "#deploys".to_owned(),
                        url: "https://hooks.slack.com/services/T0/B0/X".to_owned(),
                    }),
                }
            );
            let debug = format!("{installation:?}");
            assert!(!debug.contains("xoxb-installed"), "{debug}");
            assert!(!debug.contains("hooks.slack.com"), "{debug}");

            let sent = http.sent();
            assert_eq!(sent.len(), 1);
            assert_eq!(sent[0].method(), "POST");
            assert_eq!(sent[0].url(), "https://slack.com/api/oauth.v2.access");
            let form: std::collections::BTreeMap<String, String> =
                url::form_urlencoded::parse(sent[0].body()).into_owned().collect();
            assert_eq!(
                form,
                std::collections::BTreeMap::from([
                    ("client_id".to_owned(), "123.456".to_owned()),
                    ("client_secret".to_owned(), "client-secret".to_owned()),
                    ("code".to_owned(), "code-1".to_owned()),
                ])
            );
        })
        .await;
}

#[tokio::test]
async fn install_handles_missing_incoming_webhook_and_empty_scope() {
    distributed()
        .scope(async || {
            let _http = client::fake().with(
                "slack.com/api/oauth.v2.access",
                client::response().json(json!({
                    "ok": true,
                    "access_token": "xoxb-no-webhook",
                    "scope": "",
                    "bot_user_id": "U0BOT",
                    "team": { "id": "T0123", "name": "Acme" },
                })),
            );

            let installation = slack::install("code-2").await.unwrap();

            assert_eq!(installation.bot_token, "xoxb-no-webhook");
            assert!(installation.scopes.is_empty());
            assert_eq!(installation.webhook, None);
        })
        .await;
}

#[tokio::test]
async fn install_reports_slacks_refusal_and_invalid_answers() {
    distributed()
        .scope(async || {
            for (response, expected) in [
                (
                    client::response().json(json!({ "ok": false, "error": "invalid_code" })),
                    "Slack refused the installation: invalid_code",
                ),
                (
                    client::response().json(json!({ "ok": false })),
                    "Slack refused the installation",
                ),
                (
                    client::response().json(json!({ "ok": true, "access_token": "" })),
                    "access_token",
                ),
                (
                    client::response().status(503),
                    "Slack refused the installation with HTTP 503",
                ),
                (client::response().body("not json"), "Slack's answer doesn't decode"),
            ] {
                let _http = client::fake().with("slack.com/*", response);

                let error = slack::install("used").await.unwrap_err();

                assert!(
                    error.to_string().contains(expected),
                    "expected {expected:?} in {error:?}"
                );
                assert!(!format!("{error:?}").contains("client-secret"), "{error:?}");
            }
        })
        .await;
}

#[tokio::test]
async fn install_needs_the_apps_credentials() {
    for env in [
        Env::default(),
        Env::from_iter([("SLACK_CLIENT_ID", "123.456")]),
        Env::from_iter([("SLACK_CLIENT_SECRET", "client-secret")]),
        Env::from_iter([("SLACK_CLIENT_ID", "123.456"), ("SLACK_CLIENT_SECRET", "")]),
    ] {
        Application::configure()
            .replace_env(env)
            .create()
            .scope(async || {
                let http = client::fake();

                let error = slack::install("code-1").await.unwrap_err();

                assert!(error.to_string().contains("SLACK_CLIENT_ID"), "{error}");
                http.assert_nothing_sent();
            })
            .await;
    }
}
