use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use laravel::Application;
use laravel::auth::Authenticated;
use laravel::config::Env;
use laravel::config::mail::{MailerConfig, Resend};
use laravel::crypt::{Cipher, Encrypter};
use laravel::foundation::{ApplicationBuilder, StartupError};
use laravel::http::client::{self, Request};
use laravel::mail::{
    self, Address, Attachment, Email, Mailable, MailerDefinition, Message, SentMessage, Transport, resend,
};
use laravel::routing::Router;
use laravel::testing::MakesHttpRequests;
use laravel::view::{data, view};
use serde::Serialize;
use serde_json::{Value, json};

use crate::support::{Lines, TempDir};

struct OrderShipped {
    order_id: u64,
}

impl Mailable for OrderShipped {
    fn build(&self) -> laravel::Result<Message> {
        Ok(Message::new()
            .subject(format!("Order #{} has shipped", self.order_id))
            .html(view("mail.shipped", data! { order_id => self.order_id }))
            .text(format!("Order #{} has shipped.", self.order_id)))
    }
}

struct Welcome;

impl Mailable for Welcome {
    fn build(&self) -> laravel::Result<Message> {
        Ok(Message::new().to("admin@example.com").subject("Welcome").text("Hi"))
    }
}

#[derive(Serialize)]
struct User {
    email: String,
    name: String,
}

impl From<&User> for Address {
    fn from(user: &User) -> Self {
        Address::new(&user.email).with_name(&user.name)
    }
}

fn views() -> TempDir {
    TempDir::with_files(
        "mail-views",
        &[
            (
                "resources/views/mail/shipped.html",
                "<p>Order #{{ order_id }} is on its way.{% if errors %} Errors: {{ errors }}{% endif %}</p>",
            ),
            ("resources/views/mail/topic.html", "<p>{{ topic }}</p>"),
            (
                "resources/views/mail/order-confirmed.html",
                "<p>Hi {{ customer.name }}, order #{{ order.id }} totals {{ order.total }}.</p>",
            ),
            (
                "resources/views/mail/topic-text.html",
                "{% extends \"mail.layout-text\" %}{% block body %}{{ topic }}{% endblock %}",
            ),
            (
                "resources/views/mail/layout-text.html",
                "Acme & Co: {% block body %}{% endblock %}",
            ),
            (
                "resources/views/mail/delivered.html",
                r#"{% extends "laravel::mail.message" %}
{% import "laravel::mail.components" as mail %}
{% block content %}
<h1>Your order shipped</h1>
<p>Hi {{ name }}, order #42 is on its way.</p>
{% call mail.panel() %}Arriving Friday{% endcall %}
{{ mail.button("Track your order", url) }}
{% call mail.table() %}<table><tr><th>Item</th><th>Price</th></tr><tr><td>Mug</td><td>$12</td></tr></table>{% endcall %}
{% endblock %}
{% block subcopy %}{% call mail.subcopy() %}Trouble with the button? Paste {{ url }} into your browser.{% endcall %}{% endblock %}"#,
            ),
        ],
    )
}

fn configure(root: &TempDir) -> ApplicationBuilder {
    Application::configure()
        .replace_env(Env::from_iter([
            ("APP_BASE_PATH", root.to_str().unwrap()),
            ("APP_NAME", "Acme"),
            ("MAIL_FROM_ADDRESS", "orders@acme.test"),
        ]))
        .with_config(|config, _| {
            config.app.key = Some(Encrypter::generate_key(Cipher::Aes256Cbc));
            config.mail.add_mailer("resend", Resend::new("re_test"));
            config.mail.default = "resend".into();
        })
}

fn resend_accepts(id: &'static str) -> client::FakeResponse {
    client::response().json(json!({ "id": id }))
}

fn resend_body(request: &Request) -> Value {
    request.json().unwrap()
}

#[tokio::test]
async fn the_fake_records_rendered_email_with_merged_recipients_and_the_configured_sender() {
    let root = views();
    let app = configure(&root).create();
    app.scope(async || {
        let mail = mail::fake();
        let user = User {
            email: "taylor@laravel.com".into(),
            name: "Taylor Otwell".into(),
        };

        let sent = mail::to(&user)
            .cc(["ops@acme.test", "support@acme.test"])
            .bcc("audit@acme.test")
            .send(OrderShipped { order_id: 42 })
            .await
            .unwrap();
        mail::queue(Welcome).await.unwrap();
        mail::to("ops@acme.test")
            .send_background(OrderShipped { order_id: 7 })
            .unwrap();

        assert_eq!(sent, SentMessage::default());
        mail.assert_sent_times::<OrderShipped>(2)
            .assert_sent_to::<OrderShipped>(&user)
            .assert_queued_times::<Welcome>(1)
            .assert_queued_to::<Welcome>("ADMIN@example.com");
        mail.assert_sent_where::<OrderShipped>(|sent| sent.mailable().order_id == 7 && sent.has_to("ops@acme.test"));
        let shipped: Vec<_> = mail
            .sent::<OrderShipped>()
            .iter()
            .map(|sent| sent.mailable().order_id)
            .collect();
        assert_eq!(shipped, [42, 7]);
        mail.assert_sent_where::<OrderShipped>(|email| {
            email.has_to("TAYLOR@laravel.com")
                && email.has_cc("support@acme.test")
                && email.has_bcc("audit@acme.test")
                && email.subject() == "Order #42 has shipped"
                && email.html() == Some("<p>Order #42 is on its way.</p>")
                && email.text() == Some("Order #42 has shipped.")
        });
        let email = &mail.sent::<OrderShipped>()[0];
        assert_eq!(email.from(), &Address::new("orders@acme.test").with_name("Acme"));
        assert_eq!(email.to()[0].to_string(), "Taylor Otwell <taylor@laravel.com>");
        assert_eq!(email.id().len(), 36);
        assert!(mail.sent::<Welcome>().is_empty());
        assert!(mail.queued::<Welcome>()[0].has_to("admin@example.com"));
        mail.assert_not_sent::<Message>();
    })
    .await;
}

#[tokio::test]
#[should_panic(expected = "was sent to ops@acme.test")]
async fn a_copy_does_not_count_as_sending_to_the_recipient() {
    let root = views();
    configure(&root)
        .create()
        .scope(async || {
            let mail = mail::fake();
            mail::to("customer@acme.test")
                .cc("ops@acme.test")
                .send(Welcome)
                .await
                .unwrap();

            mail.assert_sent_to::<Welcome>("ops@acme.test");
        })
        .await;
}

#[derive(Serialize)]
struct Order {
    id: u64,
    total: f64,
}

#[derive(Mailable)]
struct OrderConfirmed {
    #[mail(to)]
    customer: User,
    order: Order,
    #[mail(attach)]
    receipt: Attachment,
}

#[tokio::test]
async fn derived_mailables_pass_their_fields_to_the_view_named_after_the_struct() {
    let root = views();
    let app = configure(&root).create();
    app.scope(async || {
        let mail = laravel::mail::fake();
        let confirmed = || OrderConfirmed {
            customer: User {
                email: "taylor@laravel.com".into(),
                name: "Taylor <Otwell>".into(),
            },
            order: Order { id: 42, total: 9.5 },
            receipt: Attachment::from_bytes("paid", "receipt.pdf"),
        };

        mail::queue(confirmed()).await.unwrap();
        mail::to("ops@acme.test").send(confirmed()).await.unwrap();

        let queued = &mail.queued::<OrderConfirmed>()[0];
        assert_eq!(queued.subject(), "Order Confirmed");
        assert_eq!(
            queued.to().iter().map(ToString::to_string).collect::<Vec<_>>(),
            [r#""Taylor <Otwell>" <taylor@laravel.com>"#]
        );
        assert_eq!(
            queued.html(),
            Some("<p>Hi Taylor &lt;Otwell&gt;, order #42 totals 9.5.</p>")
        );
        assert_eq!(queued.text(), Some("Hi Taylor <Otwell>, order #42 totals 9.5."));
        assert_eq!(queued.attachments()[0].file_name(), "receipt.pdf");
        assert_eq!(
            (queued.mailable().order.id, queued.mailable().customer.email.as_str()),
            (42, "taylor@laravel.com")
        );
        mail.assert_sent_where::<OrderConfirmed>(|email| {
            email.has_to("taylor@laravel.com") && email.has_to("ops@acme.test") && email.attachments().len() == 1
        });
    })
    .await;
}

#[derive(Mailable)]
#[mail(
    view = "mail.topic",
    text = "mail.topic-text",
    subject = "{{{topic}}} costs ${price:.2}"
)]
struct Announcement {
    topic: String,
    price: f64,
    #[mail(bcc)]
    audit: String,
}

#[derive(Mailable)]
#[mail(text = "mail.topic-text")]
struct Deployed {
    topic: String,
}

#[derive(Mailable)]
struct Ping;

#[tokio::test]
async fn derived_mailables_take_their_views_and_subject_from_their_options() {
    let root = views();
    let app = configure(&root).create();
    app.scope(async || {
        let announcement = mail::render(Announcement {
            topic: "Q&A".into(),
            price: 9.5,
            audit: "audit@acme.test".into(),
        })
        .unwrap();
        assert_eq!(announcement.subject(), "{Q&A} costs $9.50");
        assert_eq!(announcement.html(), Some("<p>Q&amp;A</p>"));
        assert_eq!(announcement.text(), Some("Acme & Co: Q&A"));
        assert!(announcement.has_bcc("audit@acme.test"));

        let deployed = mail::render(Deployed { topic: "v2".into() }).unwrap();
        assert_eq!(deployed.subject(), "Deployed");
        assert_eq!((deployed.html(), deployed.text()), (None, Some("Acme & Co: v2")));

        let error = mail::render(Ping).unwrap_err().to_string();
        assert!(error.contains("mail.ping"), "{error}");
    })
    .await;
}

#[tokio::test]
async fn the_fake_records_where_queued_email_goes() {
    use laravel::time::ToSpan;

    let root = views();
    let app = configure(&root)
        .with_config(|config, _| config.mail.queue = Some("mail".into()))
        .create();
    app.scope(async || {
        let mail = mail::fake();

        mail::queue(Welcome).await.unwrap();
        mail::queue(Welcome)
            .on_connection("sync")
            .on_queue("priority")
            .delay(10.minutes())
            .tries(8)
            .backoff([10.seconds(), 10.minutes()])
            .await
            .unwrap();

        let queued = mail.queued::<Welcome>();
        assert_eq!((queued[0].connection(), queued[0].queue()), ("database", "mail"));
        assert_eq!(queued[0].delay(), Duration::ZERO);
        assert_eq!((queued[1].connection(), queued[1].queue()), ("sync", "priority"));
        assert_eq!(queued[1].delay(), 10.minutes());
        assert_ne!(queued[1].delay(), 9.minutes());
        assert_eq!(queued[0].tries(), 3);
        assert_eq!(queued[0].backoff(), [10.seconds(), 60.seconds()]);
        assert_eq!(queued[1].tries(), 8);
        assert_eq!(queued[1].backoff(), [10.seconds(), 600.seconds()]);
        mail.assert_queued_where::<Welcome>(|email| {
            email.has_to("admin@example.com") && email.queue() == "priority" && email.delay() == 600.seconds()
        });
    })
    .await;
}

#[tokio::test]
async fn recipient_assertions_match_international_domains_in_either_form() {
    let root = views();
    let app = configure(&root).create();
    app.scope(async || {
        let mail = mail::fake();

        mail::to("user@bücher.de")
            .send(Message::new().text("Hi"))
            .await
            .unwrap();

        mail.assert_sent_where::<Message>(|email| {
            email.has_to("user@bücher.de") && email.has_to("USER@xn--bcher-kva.de")
        });
    })
    .await;
}

#[tokio::test]
async fn authenticated_users_are_recipients_through_their_address_conversion() {
    let root = views();
    let app = configure(&root).create();
    app.scope(async || {
        let mail = mail::fake();
        let user = Authenticated(User {
            email: "taylor@laravel.com".into(),
            name: "Taylor Otwell".into(),
        });

        mail::to(&user).send(Message::new().text("Hi")).await.unwrap();

        let email = &mail.sent::<Message>()[0];
        assert_eq!(email.to()[0].to_string(), "Taylor Otwell <taylor@laravel.com>");
    })
    .await;
}

#[tokio::test]
async fn text_bodies_render_their_views_without_escaping_html() {
    let root = views();
    let app = configure(&root).create();
    app.scope(async || {
        let topic = "Q&A: <script> isn't \"code\"";
        let message = || {
            Message::new()
                .html(view("mail.topic", data! { topic }))
                .text(view("mail.topic-text", data! { topic }))
        };

        for _ in 0..2 {
            let email = mail::render(message()).unwrap();

            assert_eq!(email.text(), Some("Acme & Co: Q&A: <script> isn't \"code\""));
            assert_eq!(
                email.html(),
                Some("<p>Q&amp;A: &lt;script&gt; isn&#039;t &quot;code&quot;</p>")
            );
        }
    })
    .await;
}

#[tokio::test]
async fn mail_views_rendered_during_a_web_request_never_read_its_session() {
    let root = TempDir::with_files(
        "mail-session",
        &[
            ("resources/views/mail/token.html", "<p>{{ csrf_token() }}</p>"),
            ("resources/views/mail/old.html", "<p>{{ old(\"email\", \"none\") }}</p>"),
        ],
    );
    let app = configure(&root)
        .with_routing(|routing, _| {
            routing.web(|route: &mut Router| {
                route.get("/send", |request: laravel::http::Request| async move {
                    let session = request.session()?;
                    session.flash("_old_input", serde_json::json!({ "email": "taylor@laravel.com" }));
                    let token = mail::render(Message::new().html(view("mail.token", ())))
                        .map_or_else(|error| error.to_string(), |email| email.html().unwrap().to_owned());
                    let old = mail::render(Message::new().html(view("mail.old", ())))?;
                    Ok::<_, laravel::Error>(format!("{}\n{token}\n{}", session.token(), old.html().unwrap()))
                });
            });
        })
        .create();

    let body = app.get("/send").await.assert_ok().text();
    let [session_token, token, old] = body.splitn(3, '\n').collect::<Vec<_>>()[..] else {
        panic!("{body}");
    };

    assert!(!token.contains(session_token), "{token}");
    assert!(token.contains("`csrf_token()` needs a session"), "{token}");
    assert_eq!(old, "<p>none</p>");
}

#[tokio::test]
async fn views_render_the_html_body_and_generate_the_text_body() {
    let root = views();
    let app = configure(&root)
        .with_envs([
            ("APP_URL", "https://acme.test"),
            ("MAIL_LOGO_URL", "https://acme.test/logo.png"),
        ])
        .create();
    app.scope(async || {
        let delivered = || {
            view(
                "mail.delivered",
                data! { name => "Q&A <b>Ann</b>", url => "https://acme.test/track?a=1&b=2" },
            )
        };

        let email = mail::render(Message::new().view(delivered())).unwrap();

        assert_eq!(
            email.text(),
            Some(
                "Acme: https://acme.test\n\n\
                 Your order shipped\n==================\n\n\
                 Hi Q&A <b>Ann</b>, order #42 is on its way.\n\n\
                 \x20   Arriving Friday\n\n\
                 Track your order: https://acme.test/track?a=1&b=2\n\n\
                 Item | Price\nMug | $12\n\n\
                 Trouble with the button? Paste https://acme.test/track?a=1&b=2 into your browser.\n\n\
                 © Acme. All rights reserved."
            )
        );
        let html = email.html().unwrap();
        assert!(html.starts_with("<!DOCTYPE html>"), "{html}");
        assert!(
            html.contains(r#"<img src="https://acme.test/logo.png" alt="Acme""#),
            "{html}"
        );
        assert!(
            html.contains(r#"<a href="https://acme.test/track?a=1&amp;b=2" class="button button-primary""#),
            "{html}"
        );
        assert!(
            html.contains(r#"class="panel-content""#) && html.contains(">Arriving Friday</td>"),
            "{html}"
        );
        assert!(html.contains("Hi Q&amp;A &lt;b&gt;Ann&lt;/b&gt;"), "{html}");

        for message in [
            Message::new().text("Mine").view(delivered()),
            Message::new().view(delivered()).text("Mine"),
        ] {
            assert_eq!(mail::render(message).unwrap().text(), Some("Mine"));
        }
    })
    .await;
}

#[tokio::test]
async fn applications_override_mail_components_in_their_vendor_views() {
    let root = views();
    std::fs::create_dir_all(root.join("resources/views/vendor/laravel/mail")).unwrap();
    std::fs::write(
        root.join("resources/views/vendor/laravel/mail/components.html"),
        r#"{% macro button(label, url) %}{% if mail_text %}<p>{{ label }} at {{ url }}</p>{% else %}<a class="mine" href="{{ url }}">{{ label }}</a>{% endif %}{% endmacro %}"#,
    )
    .unwrap();
    std::fs::write(
        root.join("resources/views/mail/button.html"),
        r#"{% import "laravel::mail.components" as mail %}{{ mail.button("Go", "https://acme.test") }}"#,
    )
    .unwrap();
    let app = configure(&root).create();
    app.scope(async || {
        let email = mail::render(Message::new().view(view("mail.button", ()))).unwrap();

        assert_eq!(email.html(), Some(r#"<a class="mine" href="https://acme.test">Go</a>"#));
        assert_eq!(email.text(), Some("Go at https://acme.test"));
    })
    .await;
}

#[tokio::test]
async fn invalid_messages_fail_before_any_transport_runs() {
    let root = views();
    let app = configure(&root).create();
    app.scope(async || {
        let http = client::fake().prevent_stray_requests();
        let send = |message: Message| async move { mail::to("taylor@laravel.com").send(message).await };

        let failures = [
            (
                mail::to("not an address").send(Message::new().text("Hi")).await,
                "the recipient address `not an address` isn't a valid email address",
            ),
            (
                send(Message::new().subject("Hi\r\nBcc: victim@example.com")).await,
                "the subject `Hi\\r\\nBcc: victim@example.com` can't contain line breaks",
            ),
            (
                send(Message::new().header("From", "attacker@example.com")).await,
                "the `From` header comes from the message's own fields",
            ),
            (
                send(Message::new().header("X-Note", "a\nb")).await,
                "the `X-Note` header `a\\nb` can't contain line breaks",
            ),
            (
                send(Message::new().tag("category", "order shipped")).await,
                "the `category` tag's value `order shipped` must be 1 to 256 ASCII letters",
            ),
            (
                send(
                    Message::new()
                        .embed("logo", Attachment::from_bytes("a", "a.png"))
                        .embed("logo", Attachment::from_bytes("b", "b.png")),
                )
                .await,
                "the content ID `logo` is used by more than one inline image",
            ),
            (
                send(Message::new().attach(Attachment::from_bytes("", "a\r\nb.pdf"))).await,
                "an attachment's file name `a\\r\\nb.pdf` can't contain line breaks",
            ),
            (
                send(Message::new().attach(Attachment::from_bytes("", "a.pdf").content_type("text/plain\r\nX: y")))
                    .await,
                "an attachment's content type `text/plain\\r\\nX: y` can't contain line breaks",
            ),
            (
                send(Message::new().attach(Attachment::from_url("http://cdn.acme.test/a.pdf"))).await,
                "must use HTTPS",
            ),
            (
                mail::send(Message::new().text("Hi")).await,
                "the email has no recipients",
            ),
            (
                mail::mailer("missing")
                    .to("taylor@laravel.com")
                    .send(Message::new())
                    .await,
                "mailer `missing` isn't defined",
            ),
        ];
        for (result, message) in failures {
            let error = result.unwrap_err().to_string();
            assert!(error.contains(message), "{error:?} doesn't contain {message:?}");
        }

        http.assert_sent_count(0);
        let email = mail::render(Message::new().subject("Preview")).unwrap();
        assert_eq!((email.subject(), email.to().len()), ("Preview", 0));
    })
    .await;
}

#[tokio::test]
async fn resend_receives_every_field_with_the_email_id_as_its_idempotency_key() {
    let root = views();
    root.write("resources/logo.png", "logo bytes");
    let app = configure(&root).create();
    app.scope(async || {
        let disk = laravel::storage::fake("local").unwrap();
        disk.put("invoices/42.pdf", "pdf bytes").await.unwrap();
        let http = client::fake().with("api.resend.com/emails", resend_accepts("re_email_1"));

        let sent = mail::to(("taylor@laravel.com", "Taylor Otwell"))
            .bcc("audit@acme.test")
            .send(
                Message::new()
                    .from(("billing@acme.test", "Acme Billing"))
                    .reply_to(["help@acme.test", "billing@acme.test"])
                    .subject("Your invoice")
                    .html(r#"<img src="cid:logo"> Thanks!"#)
                    .text("Thanks!")
                    .header("List-Unsubscribe", "<https://acme.test/unsubscribe>")
                    .tag("category", "invoice")
                    .attach(Attachment::from_storage_disk("local", "invoices/42.pdf").name("Invoice.pdf"))
                    .attach(Attachment::from_url("https://cdn.acme.test/terms.pdf"))
                    .embed("logo", Attachment::from_path("resources/logo.png")),
            )
            .await
            .unwrap();

        assert_eq!(sent.id(), Some("re_email_1"));
        let request = &http.sent()[0];
        assert_eq!(request.header("authorization"), Some("Bearer re_test"));
        let key = request.header("idempotency-key").unwrap();
        assert_eq!(key.len(), 36);
        assert_eq!(
            resend_body(request),
            json!({
                "from": "Acme Billing <billing@acme.test>",
                "to": ["Taylor Otwell <taylor@laravel.com>"],
                "bcc": ["audit@acme.test"],
                "reply_to": ["help@acme.test", "billing@acme.test"],
                "subject": "Your invoice",
                "html": "<img src=\"cid:logo\"> Thanks!",
                "text": "Thanks!",
                "headers": { "List-Unsubscribe": "<https://acme.test/unsubscribe>" },
                "tags": [{ "name": "category", "value": "invoice" }],
                "attachments": [
                    {
                        "filename": "Invoice.pdf",
                        "content_type": "application/pdf",
                        "content": STANDARD.encode("pdf bytes"),
                    },
                    {
                        "filename": "terms.pdf",
                        "content_type": "application/pdf",
                        "path": "https://cdn.acme.test/terms.pdf",
                    },
                    {
                        "filename": "logo.png",
                        "content_type": "image/png",
                        "content": STANDARD.encode("logo bytes"),
                        "content_id": "logo",
                    },
                ],
            })
        );
    })
    .await;
}

#[tokio::test]
async fn resend_templates_and_topics_are_typed_options_other_transports_ignore() {
    let root = views();
    let app = configure(&root).create();
    app.scope(async || {
        let http = client::fake().with("api.resend.com/emails", resend_accepts("re_email_2"));
        let template = || {
            Message::new()
                .subject("Welcome")
                .with(
                    resend::Template::new("welcome")
                        .variable("CTA_LINK", "https://acme.test")
                        .variable("SEATS", 3),
                )
                .with(resend::Topic::new("onboarding"))
        };

        mail::to("taylor@laravel.com").send(template()).await.unwrap();
        mail::mailer("log")
            .to("taylor@laravel.com")
            .send(template())
            .await
            .unwrap();
        let error = mail::to("taylor@laravel.com")
            .send(template().html("<p>Hi</p>"))
            .await
            .unwrap_err();

        assert!(
            error
                .to_string()
                .contains("a Resend template supplies the email's body")
        );
        http.assert_sent_count(1);
        let body = resend_body(&http.sent()[0]);
        assert_eq!(
            body["template"],
            json!({ "id": "welcome", "variables": { "CTA_LINK": "https://acme.test", "SEATS": 3 } })
        );
        assert_eq!(body["topic_id"], "onboarding");
        assert!(body.get("html").is_none());
    })
    .await;
}

#[tokio::test]
async fn resend_rejections_report_the_providers_message() {
    let root = views();
    let app = configure(&root).create();
    app.scope(async || {
        let _http = client::fake().with(
            "api.resend.com/emails",
            client::response()
                .status(422)
                .json(json!({ "statusCode": 422, "name": "validation_error", "message": "Invalid `from` field." })),
        );

        let error = mail::to("taylor@laravel.com")
            .send(Message::new().text("Hi"))
            .await
            .unwrap_err();

        assert_eq!(error.status(), 500);
        assert!(
            error
                .to_string()
                .contains("Resend rejected the email with HTTP 422: Invalid `from` field."),
            "{error}"
        );
    })
    .await;
}

#[tokio::test]
async fn a_missing_resend_key_fails_the_send_not_the_startup() {
    let root = views();
    let app = configure(&root)
        .with_config(|config, _| {
            config.mail.add_mailer("resend", Resend::new(""));
        })
        .create();
    app.scope(async || {
        let http = client::fake();

        let error = mail::to("taylor@laravel.com")
            .send(Message::new().text("Hi"))
            .await
            .unwrap_err();

        assert!(error.to_string().contains("set `RESEND_API_KEY`"));
        http.assert_sent_count(0);
    })
    .await;
}

#[tokio::test]
async fn queued_email_is_rendered_by_the_sender_and_delivered_by_the_worker() {
    let root = views();
    let app = configure(&root)
        .with_config(|config, _| {
            config.mail.queue_connection = Some("sync".into());
        })
        .create();
    app.scope(async || {
        let http = client::fake().with("api.resend.com/emails", resend_accepts("re_queued"));

        mail::to("taylor@laravel.com")
            .queue(OrderShipped { order_id: 7 })
            .await
            .unwrap();
        mail::to("taylor@laravel.com")
            .queue(
                Message::new()
                    .text("Attached")
                    .attach(Attachment::from_bytes(vec![0, 159, 146, 150], "data.bin")),
            )
            .await
            .unwrap();

        let body = resend_body(&http.sent()[0]);
        assert_eq!(body["subject"], "Order #7 has shipped");
        assert_eq!(body["html"], "<p>Order #7 is on its way.</p>");
        let attachment = &resend_body(&http.sent()[1])["attachments"][0];
        assert_eq!(attachment["filename"], "data.bin");
        assert_eq!(attachment["content"], STANDARD.encode([0, 159, 146, 150]));
    })
    .await;
}

#[tokio::test]
async fn background_email_is_sent_after_the_caller_returns() {
    let root = views();
    let app = configure(&root).create();
    app.scope(async || {
        let http = client::fake().with("api.resend.com/emails", resend_accepts("re_background"));

        mail::to("taylor@laravel.com")
            .send_background(OrderShipped { order_id: 9 })
            .unwrap();
        let rendering = mail::to("taylor@laravel.com").send_background(Message::new().subject("a\nb"));

        assert!(rendering.is_err());
        tokio::time::timeout(Duration::from_secs(5), async {
            while http.sent().is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the background send reaches Resend");
        assert_eq!(resend_body(&http.sent()[0])["subject"], "Order #9 has shipped");

        let mail = mail::fake();
        mail::send_background(Welcome).unwrap();
        mail.assert_sent::<Welcome>();
    })
    .await;
}

#[tokio::test]
async fn failover_mailers_try_each_mailer_in_order() {
    let root = views();
    let app = configure(&root)
        .with_config(|config, _| {
            config
                .mail
                .add_mailer("backup", Resend::new("re_backup").endpoint("https://backup.acme.test"));
            config
                .mail
                .add_mailer("resilient", MailerConfig::failover(["resend", "backup"]));
            config.mail.default = "resilient".into();
        })
        .create();
    app.scope(async || {
        let http = client::fake()
            .with("api.resend.com/*", 503)
            .with("backup.acme.test/*", resend_accepts("re_backup_1"));

        let sent = mail::to("taylor@laravel.com")
            .send(Message::new().text("Hi"))
            .await
            .unwrap();

        assert_eq!(sent.id(), Some("re_backup_1"));
        let keys: Vec<_> = http
            .sent()
            .iter()
            .map(|request| request.header("idempotency-key").unwrap().to_owned())
            .collect();
        assert_eq!(keys.len(), 2);
        assert_eq!(keys[0], keys[1]);
    })
    .await;
}

#[derive(Debug)]
struct Inbox(&'static str);

struct Recording {
    inbox: &'static str,
    sent: Arc<std::sync::Mutex<Vec<(String, Email)>>>,
}

impl Transport for Recording {
    async fn send(&self, email: &Email) -> laravel::Result<SentMessage> {
        let attachment = match email.attachments().first() {
            Some(attachment) => String::from_utf8(attachment.bytes().await?.to_vec()).unwrap(),
            None => String::new(),
        };
        self.sent
            .lock()
            .unwrap()
            .push((format!("{}:{attachment}", self.inbox), email.clone()));

        Ok(SentMessage::new(format!("{}-1", self.inbox)))
    }
}

#[tokio::test]
async fn custom_drivers_create_transports_lazily_with_each_mailers_settings() {
    let root = views();
    let created = Arc::new(AtomicUsize::new(0));
    let sent = Arc::new(std::sync::Mutex::new(Vec::new()));
    let app = configure(&root)
        .with_config(|config, _| {
            config
                .mail
                .add_mailer("primary", MailerConfig::custom("Inbox").settings(Inbox("primary")));
            config
                .mail
                .add_mailer("secondary", MailerConfig::custom("inbox").settings(Inbox("secondary")));
            config.mail.default = "primary".into();
        })
        .with_services({
            let (created, sent) = (Arc::clone(&created), Arc::clone(&sent));
            move |app| {
                app.mail().extend("inbox", move |_app, definition: MailerDefinition| {
                    let (created, sent) = (Arc::clone(&created), Arc::clone(&sent));
                    async move {
                        created.fetch_add(1, Ordering::SeqCst);
                        let inbox = definition.settings::<Inbox>()?.0;
                        Ok(Recording { inbox, sent })
                    }
                });
            }
        })
        .create();
    assert_eq!(created.load(Ordering::SeqCst), 0);

    app.scope(async || {
        let disk = laravel::storage::fake("local").unwrap();
        disk.put("notes.txt", "from storage").await.unwrap();
        for _ in 0..2 {
            mail::to("taylor@laravel.com")
                .send(Message::new().attach(Attachment::from_storage("notes.txt")))
                .await
                .unwrap();
        }
        let sent_message = mail::mailer("secondary")
            .to("taylor@laravel.com")
            .send(Message::new().text("Hi"))
            .await
            .unwrap();
        assert_eq!(sent_message.id(), Some("secondary-1"));
    })
    .await;

    assert_eq!(created.load(Ordering::SeqCst), 2);
    let inboxes: Vec<String> = sent.lock().unwrap().iter().map(|(inbox, _)| inbox.clone()).collect();
    assert_eq!(inboxes, ["primary:from storage", "primary:from storage", "secondary:"]);
}

#[test]
fn startup_rejects_invalid_mailers() {
    let configure = || Application::configure().replace_env(Env::default());
    let cases: [(ApplicationBuilder, &str); 4] = [
        (
            configure().with_config(|config, _| config.mail.default = "missing".into()),
            "default mailer `missing` isn't defined",
        ),
        (
            configure().with_config(|config, _| {
                config.mail.add_mailer("postmark", MailerConfig::custom("postmark"));
            }),
            "mailer `postmark` uses driver `postmark`, which isn't registered",
        ),
        (
            configure().with_config(|config, _| {
                config.mail.add_mailer("a", MailerConfig::failover(["b"]));
                config.mail.add_mailer("b", MailerConfig::failover(["a"]));
            }),
            "fails over to itself",
        ),
        (
            configure().with_config(|config, _| config.mail.queue_connection = Some("missing".into())),
            "mail queue connection `missing` isn't configured",
        ),
    ];

    for (builder, message) in cases {
        let Err(StartupError::Mail(error)) = builder.try_create() else {
            panic!("expected a mail startup error containing {message:?}");
        };
        assert!(error.contains(message), "{error:?} doesn't contain {message:?}");
    }
}

#[cfg(not(feature = "ses"))]
#[tokio::test]
async fn failover_skips_ses_mailers_without_the_ses_feature() {
    let app = Application::configure()
        .replace_env(Env::default())
        .with_config(|config, _| {
            config.mail.add_mailer("backup", MailerConfig::failover(["ses", "log"]));
            config.mail.default = "backup".into();
        })
        .create();

    app.scope(async || {
        mail::to("taylor@laravel.com")
            .send(Message::new().text("Hi"))
            .await
            .expect("the log mailer sends after SES fails");
        let error = mail::mailer("ses")
            .to("taylor@laravel.com")
            .send(Message::new().text("Hi"))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("needs the `ses` feature"), "{error}");
    })
    .await;
}

#[tokio::test]
async fn uploads_attach_their_detected_content_type_and_client_name() {
    let root = views();
    let png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x01\0\0\0\x01\x08\x06\0\0\0\x1f\x15\xc4\x89".to_vec();
    let app = configure(&root)
        .with_routing(|routing, _| {
            routing.api(|route: &mut Router| {
                #[derive(serde::Deserialize, laravel::validation::Validate)]
                #[validate(anyone)]
                struct Feedback {
                    #[validate(required)]
                    screenshot: laravel::http::UploadedFile,
                }
                route.post("/feedback", |request: laravel::http::Request| async move {
                    let feedback: Feedback = request.validate().await?;
                    let screenshot = Attachment::from_upload(&feedback.screenshot).await?;
                    mail::to("support@acme.test")
                        .send(Message::new().text("New feedback").attach(screenshot))
                        .await?;
                    Ok::<_, laravel::Error>("sent")
                });
            });
        })
        .create();
    let mail = app.scope(async || mail::fake()).await;

    app.post("/api/feedback")
        .attach(
            "screenshot",
            client::Attachment::from_data(png.clone(), "screen.jpg").mime("text/plain"),
        )
        .await
        .assert_ok();

    let email = &mail.sent::<Message>()[0];
    let attachment = &email.attachments()[0];
    assert_eq!(
        (attachment.file_name(), attachment.mime_type()),
        ("screen.jpg", "image/png")
    );
    assert_eq!(app.scope(async || { attachment.bytes().await.unwrap() }).await, png);
}

#[tokio::test]
async fn mime_messages_relate_inline_images_and_leave_out_bcc() {
    let root = views();
    let app = configure(&root).create();
    app.scope(async || {
        let email = mail::render(
            Message::new()
                .to("taylor@laravel.com")
                .bcc("audit@acme.test")
                .subject("Résumé attached")
                .text("Plain")
                .html(r#"<img src="cid:logo">"#)
                .embed("logo", Attachment::from_bytes("logo bytes", "logo.png"))
                .attach(Attachment::from_bytes("a,b", "data.csv"))
                .header("List-Unsubscribe", "<https://acme.test/u>"),
        )
        .unwrap();

        let mime = String::from_utf8(email.to_mime().await.unwrap()).unwrap();

        assert!(
            mime.contains(&format!("Message-ID: <{}@acme.test>", email.id())),
            "{mime}"
        );
        assert!(mime.contains("From: \"Acme\" <orders@acme.test>"), "{mime}");
        assert!(mime.contains("To: <taylor@laravel.com>"), "{mime}");
        assert!(!mime.contains("audit@acme.test"), "{mime}");
        assert!(mime.contains("Subject: =?utf-8?"), "{mime}");
        assert!(mime.contains("List-Unsubscribe: <https://acme.test/u>"), "{mime}");
        let mixed = mime.find("multipart/mixed").unwrap();
        let alternative = mime.find("multipart/alternative").unwrap();
        let related = mime.find("multipart/related").unwrap();
        let content_id = mime.find("Content-ID: <logo>").unwrap();
        let csv = mime.find("filename=\"data.csv\"").unwrap();
        assert!(mixed < alternative && alternative < related && related < content_id && content_id < csv);
    })
    .await;
}

#[tokio::test]
async fn attachments_over_25_mib_fail_the_send() {
    let root = views();
    let app = configure(&root).create();
    app.scope(async || {
        let disk = laravel::storage::fake("local").unwrap();
        disk.put("big.bin", vec![0_u8; 20 * 1024 * 1024]).await.unwrap();
        let http = client::fake();

        let error = mail::to("taylor@laravel.com")
            .send(
                Message::new()
                    .attach(Attachment::from_bytes(vec![0_u8; 10 * 1024 * 1024], "a.bin"))
                    .attach(Attachment::from_storage("big.bin")),
            )
            .await
            .unwrap_err();

        assert!(error.to_string().contains("over 25 MiB"), "{error}");
        http.assert_sent_count(0);
    })
    .await;
}

#[tokio::test]
async fn the_fake_fails_sends_and_queues_whose_attachment_files_are_missing() {
    let root = views();
    root.write("resources/terms.pdf", "terms");
    let app = configure(&root).create();
    app.scope(async || {
        let disk = laravel::storage::fake("local").unwrap();
        disk.put("invoices/42.pdf", "invoice").await.unwrap();
        let mail = mail::fake();
        let message = |attachment: Attachment| Message::new().text("Hi").attach(attachment);

        for (attachment, missing) in [
            (
                Attachment::from_path("resources/does-not-exist.pdf"),
                "does-not-exist.pdf",
            ),
            (Attachment::from_storage("invoices/43.pdf"), "invoices/43.pdf"),
        ] {
            let sent = mail::to("taylor@laravel.com")
                .send(message(attachment.clone()))
                .await
                .unwrap_err();
            let queued = mail::to("taylor@laravel.com")
                .queue(message(attachment))
                .await
                .unwrap_err();
            assert!(sent.to_string().contains(missing), "{sent}");
            assert_eq!(sent.to_string(), queued.to_string());
        }
        mail.assert_nothing_sent();

        mail::to("taylor@laravel.com")
            .send(message(Attachment::from_path("resources/terms.pdf")))
            .await
            .unwrap();
        mail::to("taylor@laravel.com")
            .queue(message(Attachment::from_storage("invoices/42.pdf")))
            .await
            .unwrap();
        mail.assert_sent_times::<Message>(1);
        mail.assert_queued_times::<Message>(1);
    })
    .await;
}

#[tokio::test]
async fn downloaded_url_attachments_count_toward_the_25_mib_total() {
    let root = views();
    let app = configure(&root).create();
    app.scope(async || {
        let ten_mib = vec![0_u8; 10 * 1024 * 1024];
        let _http = client::fake().with("cdn.acme.test/*", client::response().body(ten_mib.clone()));
        let email = |urls: &[&str]| {
            let message = urls.iter().fold(
                Message::new()
                    .to("taylor@laravel.com")
                    .text("Hi")
                    .attach(Attachment::from_bytes(ten_mib.clone(), "a.bin")),
                |message, url| message.attach(Attachment::from_url(*url)),
            );
            mail::render(message).unwrap()
        };

        email(&["https://cdn.acme.test/b.bin"]).to_mime().await.unwrap();
        let error = email(&["https://cdn.acme.test/b.bin", "https://cdn.acme.test/c.bin"])
            .to_mime()
            .await
            .unwrap_err();

        assert_eq!(error.status(), 413, "{error}");
        assert!(error.to_string().contains("over 25 MiB"), "{error}");
    })
    .await;
}

#[tokio::test]
async fn url_attachment_errors_never_show_the_urls_credentials_or_query() {
    let root = views();
    let app = configure(&root).create();
    app.scope(async || {
        let _http = client::fake().with("cdn.acme.test/*", client::response().body(vec![0_u8; 26 * 1024 * 1024]));
        let message = |url: &str| {
            Message::new()
                .to("taylor@laravel.com")
                .text("Hi")
                .attach(Attachment::from_url(url))
        };

        let insecure = mail::render(message("https://user:hunter2@cdn.acme.test/a.pdf")).unwrap_err();
        let oversized = mail::render(message("https://cdn.acme.test/big.bin?X-Amz-Signature=s3cr3t"))
            .unwrap()
            .to_mime()
            .await
            .unwrap_err();

        assert!(insecure.to_string().contains("`a.pdf`"), "{insecure}");
        assert!(!insecure.to_string().contains("hunter2"), "{insecure}");
        assert!(oversized.to_string().contains("`big.bin`"), "{oversized}");
        assert!(!oversized.to_string().contains("s3cr3t"), "{oversized}");
    })
    .await;
}

#[tokio::test]
async fn oversized_in_memory_attachments_fail_the_caller_of_queue_and_send_background() {
    let root = views();
    let app = configure(&root).create();
    app.scope(async || {
        let _queue = laravel::queue::fake();
        let message = || {
            Message::new()
                .text("Hi")
                .attach(Attachment::from_bytes(vec![0_u8; 26 * 1024 * 1024], "big.bin"))
        };

        let queued = mail::to("taylor@laravel.com").queue(message()).await.unwrap_err();
        let background = mail::to("taylor@laravel.com").send_background(message()).unwrap_err();

        assert_eq!((queued.status().as_u16(), background.status().as_u16()), (413, 413));
        assert!(queued.to_string().contains("over 25 MiB"), "{queued}");
    })
    .await;
}

#[tokio::test]
async fn text_only_mime_messages_keep_inline_images_as_attachments() {
    let root = views();
    let app = configure(&root).create();
    app.scope(async || {
        let email = mail::render(
            Message::new()
                .to("taylor@laravel.com")
                .text("Plain")
                .embed("logo", Attachment::from_bytes("logo bytes", "logo.png")),
        )
        .unwrap();

        let mime = String::from_utf8(email.to_mime().await.unwrap()).unwrap();

        assert!(mime.contains("multipart/mixed"), "{mime}");
        assert!(mime.contains("filename=\"logo.png\""), "{mime}");
    })
    .await;
}

#[cfg(feature = "ses")]
#[tokio::test]
async fn ses_sends_raw_mime_with_every_recipient_in_the_envelope() {
    use laravel::config::mail::Ses;

    let received = Arc::new(std::sync::Mutex::new(Vec::<(String, Value)>::new()));
    let server = axum::Router::new().fallback({
        let received = Arc::clone(&received);
        move |uri: axum::http::Uri, axum::Json(body): axum::Json<Value>| {
            let received = Arc::clone(&received);
            async move {
                received.lock().unwrap().push((uri.path().to_owned(), body));
                axum::Json(json!({ "MessageId": "ses-message-1" }))
            }
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, server).await.unwrap() });

    let root = views();
    let app = configure(&root)
        .with_config(move |config, _| {
            config.mail.add_mailer(
                "ses",
                Ses::new()
                    .region("us-east-1")
                    .endpoint(endpoint)
                    .credentials("AKIDEXAMPLE", "secret")
                    .configuration_set("transactional"),
            );
            config.mail.default = "ses".into();
        })
        .create();
    let sent = app
        .scope(async || {
            mail::to("taylor@laravel.com")
                .cc("ops@acme.test")
                .bcc("audit@acme.test")
                .send(
                    Message::new()
                        .from(("orders@acme.test", "Café Zoë"))
                        .to("user@bücher.de")
                        .subject("Hi")
                        .text("Hello")
                        .tag("category", "welcome"),
                )
                .await
                .unwrap()
        })
        .await;

    assert_eq!(sent.id(), Some("ses-message-1"));
    let (path, body) = received.lock().unwrap()[0].clone();
    assert_eq!(path, "/v2/email/outbound-emails");
    // SES would put a `FromEmailAddress` over the raw `From` header and drop the display name...
    assert_eq!(body.get("FromEmailAddress"), None);
    assert_eq!(
        body["Destination"],
        json!({
            "ToAddresses": ["user@xn--bcher-kva.de", "taylor@laravel.com"],
            "CcAddresses": ["ops@acme.test"],
            "BccAddresses": ["audit@acme.test"],
        })
    );
    assert_eq!(body["EmailTags"], json!([{ "Name": "category", "Value": "welcome" }]));
    assert_eq!(body["ConfigurationSetName"], "transactional");
    let raw = String::from_utf8(
        STANDARD
            .decode(body["Content"]["Raw"]["Data"].as_str().unwrap())
            .unwrap(),
    )
    .unwrap();
    assert!(raw.contains("Subject: Hi") && raw.contains("Hello"), "{raw}");
    // "Café Zoë", encoded...
    assert!(
        raw.contains("From: =?utf-8?B?Q2Fmw6kgWm/Dqw==?= <orders@acme.test>"),
        "{raw}"
    );
    assert!(!raw.contains("audit@acme.test"), "{raw}");
    assert!(raw.contains("xn--bcher-kva.de") && !raw.contains("bücher"), "{raw}");
}

#[cfg(feature = "database-sqlite")]
#[tokio::test]
async fn queued_and_background_email_waits_for_the_commit_and_rollbacks_discard_it() {
    use laravel::config::database::ConnectionConfig;
    use laravel::db;

    async fn transaction(work: impl AsyncFnOnce() -> laravel::Result<()>, commit: bool) {
        let result = db::default_connection()
            .unwrap()
            .transaction(async |_| {
                work().await?;
                if commit {
                    Ok(())
                } else {
                    Err(laravel::abort_with(409, "Roll back"))
                }
            })
            .await;
        assert_eq!(result.is_ok(), commit, "{result:?}");
    }

    let root = views();
    let app = configure(&root)
        .with_config(|config, _| {
            config.mail.queue_connection = Some("sync".into());
            let mut connection = ConnectionConfig::new("sqlite::memory:");
            connection.max_connections = 1;
            config.database.default = "primary".into();
            config.database.connections.insert("primary".into(), connection);
        })
        .create();
    app.scope(async || {
        let http = client::fake().with("api.resend.com/emails", resend_accepts("re_committed"));
        let message = || Message::new().text("Hi");

        transaction(async || mail::to("taylor@laravel.com").queue(message()).await, false).await;
        transaction(
            async || mail::to("taylor@laravel.com").send_background(message()),
            false,
        )
        .await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        http.assert_sent_count(0);

        transaction(
            async || {
                mail::to("taylor@laravel.com").queue(message()).await?;
                http.assert_sent_count(0);
                Ok(())
            },
            true,
        )
        .await;
        http.assert_sent_count(1);

        let mail = mail::fake();
        transaction(async || mail::to("taylor@laravel.com").queue(message()).await, false).await;
        transaction(
            async || mail::to("taylor@laravel.com").send_background(message()),
            false,
        )
        .await;
        mail.assert_nothing_sent();
        transaction(async || mail::to("taylor@laravel.com").queue(message()).await, true).await;
        transaction(async || mail::to("taylor@laravel.com").send_background(message()), true).await;
        mail.assert_queued_times::<Message>(1).assert_sent_times::<Message>(1);
    })
    .await;
}

/// An application whose jobs go to a database queue, which records how each attempt ends.
#[cfg(feature = "database-sqlite")]
fn configure_worker(views: &TempDir, database: &TempDir) -> ApplicationBuilder {
    use laravel::config::database::ConnectionConfig;
    use laravel::config::queue::DatabaseQueue;
    use laravel::event::Event;
    use laravel::queue::events::JobProcessed;

    use crate::queue::Records;

    let url = format!("sqlite://{}?mode=rwc", database.join("queue.sqlite").display());
    configure(views)
        .with_config(move |config, _| {
            config.database.default = "primary".into();
            config
                .database
                .connections
                .insert("primary".into(), ConnectionConfig::new(url));
            config.queue.add_connection("database", DatabaseQueue::new());
            config.queue.default = "database".into();
        })
        .with_services(|services| {
            services.instance(Records::default());
        })
        .with_events(|events, _| {
            events.listen(
                |event: Event<JobProcessed>, seen: laravel::container::Inject<Records>| async move {
                    seen.push(format!("attempt {} {}", event.job.attempt, event.outcome));
                },
            );
        })
}

#[cfg(feature = "database-sqlite")]
async fn create_queue_tables() -> laravel::Result<()> {
    use crate::queue::database::{create_failed_table, create_table};

    let connection = laravel::db::default_connection()?;
    connection.query(create_table(connection.driver())).statement().await?;
    connection
        .query(create_failed_table(connection.driver()))
        .statement()
        .await?;

    Ok(())
}

#[cfg(feature = "database-sqlite")]
#[tokio::test]
async fn queued_email_a_provider_refuses_fails_for_good_and_a_transient_error_retries() {
    use laravel::testing::MakesConsoleRequests;

    use crate::queue::Records;

    let root = views();
    let database = TempDir::new("mail-queue");
    let app = configure_worker(&root, &database).create();
    app.scope(async || {
        create_queue_tables().await?;
        let _http = client::fake()
            .with("api.resend.com/emails", client::sequence().push(422).push(503))
            .prevent_stray_requests();

        mail::to("taylor@laravel.com").queue(Message::new().text("Hi")).await?;
        mail::to("abigail@laravel.com").queue(Message::new().text("Hi")).await?;
        // Each delivery shows as the mailable it sends, not as the framework's delivery job...
        let worked = tokio::time::timeout(Duration::from_secs(30), app.command("queue:work --stop-when-empty"))
            .await
            .unwrap();
        worked
            .assert_successful()
            .assert_error_output_contains("laravel::mail::");
        assert!(!worked.error_output().contains("laravel.mail.deliver.v1"));
        app.command("queue:failed")
            .await
            .assert_output_contains("laravel::mail::");
        Ok::<_, laravel::Error>(())
    })
    .await
    .unwrap();

    assert_eq!(
        app.resolve::<Records>().await.all(),
        ["attempt 1 failed", "attempt 1 retrying"]
    );
}

#[cfg(feature = "database-sqlite")]
#[tokio::test]
async fn queued_email_retries_as_its_own_tries_and_backoff_or_the_configured_ones_say() {
    use laravel::testing::MakesConsoleRequests;
    use laravel::time::ToSpan;

    use crate::queue::Records;

    let root = views();
    let database = TempDir::new("mail-retries");
    let app = configure_worker(&root, &database)
        .with_config(|config, _| {
            config.mail.tries = 2;
            config.mail.backoff = vec![5.seconds().into()];
        })
        .create();
    app.scope(async || {
        create_queue_tables().await?;
        let _http = client::fake().with("api.resend.com/emails", 503);
        let attempts = app.resolve::<Records>().await;
        app.travel_to(laravel::now());

        mail::to("taylor@laravel.com").queue(Message::new().text("Hi")).await?;
        app.command("queue:work --stop-when-empty").await;
        app.travel(4.seconds());
        app.command("queue:work --stop-when-empty").await;
        assert_eq!(attempts.all(), ["attempt 1 retrying"]);
        app.travel(1.seconds());
        app.command("queue:work --stop-when-empty").await;
        assert_eq!(attempts.all(), ["attempt 1 retrying", "attempt 2 failed"]);

        mail::to("taylor@laravel.com")
            .queue(Message::new().text("Hi"))
            .tries(4)
            .backoff([10.seconds(), 1.minutes()])
            .await?;
        for wait in [0, 10, 60, 60] {
            app.travel(wait.seconds());
            app.command("queue:work --stop-when-empty").await;
        }
        assert_eq!(
            attempts.all()[2..],
            [
                "attempt 1 retrying",
                "attempt 2 retrying",
                "attempt 3 retrying",
                "attempt 4 failed"
            ]
        );
        Ok::<_, laravel::Error>(())
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn mailables_messages_and_rendered_emails_preview_as_http_responses() {
    let root = views();
    let app = configure(&root)
        .with_routing(|routing, _| {
            routing.web(|route| {
                route.get("/preview/derived", || async {
                    Announcement {
                        topic: "Release".into(),
                        price: 12.0,
                        audit: "audit@acme.test".into(),
                    }
                });
                route.get("/preview/text", || async { Deployed { topic: "API".into() } });
                route.get("/preview/message", || async {
                    Message::new().subject("Preview").html("<h1>Hello</h1>")
                });
                route.get("/preview/manual", || async { mail::render(Welcome) });
            });
        })
        .create();

    let html = app.get("/preview/derived").await;
    html.assert_ok().assert_see("Release");
    assert!(
        html.header("content-type")
            .is_some_and(|value| value.contains("text/html"))
    );

    let text = app.get("/preview/text").await;
    text.assert_ok().assert_see("Acme & Co: API");
    assert!(
        text.header("content-type")
            .is_some_and(|value| value.contains("text/plain"))
    );

    app.get("/preview/message")
        .await
        .assert_ok()
        .assert_see("<h1>Hello</h1>");
    app.get("/preview/manual").await.assert_ok().assert_see("Hi");
}

#[cfg(feature = "database-sqlite")]
#[laravel::model::model]
struct MailTeam {
    pub id: i64,
    pub name: String,
    #[has_many(foreign_key = "mail_team_id")]
    pub members: laravel::model::HasMany<MailMember>,
}

#[cfg(feature = "database-sqlite")]
#[laravel::model::model]
struct MailMember {
    pub id: i64,
    pub mail_team_id: i64,
    pub email: String,
    #[belongs_to(foreign_key = "mail_team_id")]
    pub team: laravel::model::BelongsTo<MailTeam>,
}

#[cfg(feature = "database-sqlite")]
#[laravel::model::model]
struct MailOrder {
    pub id: i64,
    pub mail_member_id: i64,
    #[belongs_to(foreign_key = "mail_member_id")]
    pub member: laravel::model::BelongsTo<MailMember>,
}

#[cfg(feature = "database-sqlite")]
impl From<&MailMember> for Address {
    fn from(member: &MailMember) -> Self {
        Address::new(&member.email)
    }
}

#[cfg(feature = "database-sqlite")]
#[tokio::test]
async fn loaded_relationships_work_directly_as_mail_recipients() -> laravel::Result<()> {
    let root = views();
    let app = configure(&root)
        .with_config(|config, _| {
            config.database.default = "app".into();
            config.database.connections.insert(
                "app".into(),
                laravel::config::database::ConnectionConfig::new("sqlite::memory:"),
            );
        })
        .create();

    app.scope(async || {
        let connection = laravel::db::default_connection()?;
        connection
            .schema()
            .create("mail_teams", |table| {
                table.id();
                table.string("name");
            })
            .await?;
        connection
            .schema()
            .create("mail_members", |table| {
                table.id();
                table.big_integer("mail_team_id");
                table.string("email");
            })
            .await?;
        connection
            .schema()
            .create("mail_orders", |table| {
                table.id();
                table.big_integer("mail_member_id");
            })
            .await?;

        let team = laravel::model::create!(MailTeam { name: "Core" }).await?;
        let taylor = laravel::model::create!(MailMember {
            mail_team_id: team.id,
            email: "taylor@laravel.com",
        })
        .await?;
        let abigail = laravel::model::create!(MailMember {
            mail_team_id: team.id,
            email: "abigail@laravel.com",
        })
        .await?;
        let order = laravel::model::create!(MailOrder {
            mail_member_id: taylor.id,
        })
        .await?;
        let _ = abigail;

        let loaded_order = MailOrder::query()
            .with(MailOrder::member)
            .find_or_fail(order.id)
            .await?;
        let loaded_team = MailTeam::query().with(MailTeam::members).find_or_fail(team.id).await?;

        let fake = mail::fake();
        mail::to(&loaded_order.member)
            .send(Message::new().subject("Order").text("Shipped"))
            .await?;
        mail::to(&loaded_team.members)
            .send(Message::new().subject("Team").text("Update"))
            .await?;

        let sent = fake.sent::<Message>();
        assert_eq!(sent.len(), 2);
        assert!(sent[0].has_to("taylor@laravel.com"));
        assert!(sent[1].has_to("taylor@laravel.com"));
        assert!(sent[1].has_to("abigail@laravel.com"));

        Ok(())
    })
    .await
}

#[tokio::test]
async fn log_mailer_logs_text_body_at_info() -> laravel::Result<()> {
    let app = Application::configure().create();
    let (lines, _guard) = Lines::capture();

    app.scope(async || {
        mail::to("taylor@laravel.com")
            .send(
                Message::new()
                    .subject("Reset password")
                    .html("<p>Click https://example.test/reset</p>")
                    .text("Visit https://example.test/reset to reset your password."),
            )
            .await
    })
    .await?;

    let info_line = lines.find("Mail logged");
    assert_eq!(info_line["level"], "INFO");
    assert_eq!(
        info_line["fields"]["text"],
        "Visit https://example.test/reset to reset your password."
    );
    assert!(info_line["fields"].get("html").is_none());

    let html_line = lines.find("Mail logged HTML");
    assert_eq!(html_line["level"], "DEBUG");
    assert_eq!(html_line["fields"]["html"], "<p>Click https://example.test/reset</p>");

    Ok(())
}
