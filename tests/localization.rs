use std::path::Path;
use std::sync::Mutex;

use laravel::Application;
use laravel::config::Env;
use laravel::container::Inject;
use laravel::crypt::{Cipher, Encrypter};
use laravel::foundation::StartupError;
use laravel::http::Request;
use laravel::lang;
use laravel::notification;
use laravel::notification::Receives;
use laravel::queue::{Queueable, job};
use laravel::routing::Router;
use laravel::testing::{MakesConsoleRequests, MakesHttpRequests};
use laravel::validation::{Field, RuleError, Validate, ValidationRule};
use laravel::workflow::{Run, workflow};
use serde::Deserialize;
use serde_json::json;

use crate::support::TempDir;

const SPANISH: (&str, &str) = (
    "lang/es.json",
    r#"{
        "Welcome back, :name!": "¡Bienvenido de nuevo, :name!",
        ":name is here.": ":Name está aquí.",
        "The :attribute field is required.": "El campo :attribute es obligatorio.",
        "The :attribute field must be a valid email address.": "El campo :attribute debe ser un correo válido.",
        "The :attribute field is required when :other is :value.": "El campo :attribute es obligatorio cuando :other es :value.",
        "Please choose a :attribute.": "Elige un :attribute.",
        "The :attribute field must be a slug.": "El campo :attribute debe ser un slug.",
        "email address": "correo electrónico",
        "delivery method": "método de entrega",
        "shipping address": "dirección de envío",
        "(and :count more errors)": {"one": "(y :count error más)", "other": "(y :count errores más)"},
        "Previous": "Anterior"
    }"#,
);

const PORTUGUESE: (&str, &str) = ("lang/pt_BR.json", r#"{"Dashboard": "Painel"}"#);

const SIMPLIFIED: (&str, &str) = ("lang/zh_Hans.json", r#"{"Dashboard": "仪表板"}"#);

const TRADITIONAL: (&str, &str) = ("lang/zh_Hant.json", r#"{"Dashboard": "儀表板"}"#);

const FRENCH: (&str, &str) = (
    "lang/fr.json",
    r#"{"Settings": "Paramètres", "Dashboard": "Tableau de bord"}"#,
);

fn root(name: &str, files: &[(&str, &str)]) -> TempDir {
    TempDir::with_files(&format!("localization-{name}"), files)
}

fn configure(root: &Path) -> laravel::foundation::ApplicationBuilder {
    Application::configure().replace_env(Env::from_iter([
        ("APP_BASE_PATH", root.to_str().unwrap()),
        ("APP_FALLBACK_LOCALE", "fr"),
    ]))
}

#[tokio::test]
async fn text_is_translated_into_the_chosen_locale_then_its_language_then_the_fallback() {
    let root = root("lookups", &[SPANISH, PORTUGUESE, FRENCH, SIMPLIFIED, TRADITIONAL]);

    configure(&root)
        .create()
        .scope(async || {
            assert_eq!(lang::locale(), "en");
            assert_eq!(
                lang::get!("Welcome back, :name!", name = "Taylor"),
                "Welcome back, Taylor!"
            );
            assert_eq!(lang::get!("Settings"), "Paramètres", "English falls back to French");

            lang::set_locale("es");
            assert_eq!(lang::locale(), "es");
            assert_eq!(
                lang::get!("Welcome back, :name!", name = "Taylor"),
                "¡Bienvenido de nuevo, Taylor!"
            );
            assert_eq!(lang::get!("Settings"), "Paramètres");
            assert_eq!(lang::get!("Not translated anywhere"), "Not translated anywhere");

            lang::set_locale("es_MX");
            assert_eq!(lang::get!(":name is here.", name = "abigail"), "Abigail está aquí.");
            lang::set_locale("pt-br");
            assert_eq!(lang::get!("Dashboard"), "Painel");
            for (locale, dashboard) in [("zh_Hant_TW", "儀表板"), ("zh_TW", "儀表板"), ("zh_Hans_CN", "仪表板")]
            {
                lang::set_locale(locale);
                assert_eq!(lang::get!("Dashboard"), dashboard, "{locale}");
            }
        })
        .await;
}

const CZECH: (&str, &str) = (
    "lang/cs.json",
    r#"{
        ":count comments": {
            "=0": "Žádné komentáře",
            "one": ":count komentář",
            "few": ":count komentáře",
            "other": ":count komentářů"
        },
        ":name left :count comments": ":name: :count"
    }"#,
);

#[tokio::test]
async fn a_count_chooses_the_plural_form() {
    let root = root("plurals", &[CZECH]);

    configure(&root)
        .create()
        .scope(async || {
            let comments = |count: f64| lang::choice!(count, ":count comment", ":count comments");

            assert_eq!([0.0, 1.0, 2.0].map(comments), ["0 comments", "1 comment", "2 comments"]);

            lang::set_locale("cs");
            assert_eq!(
                [0.0, 1.0, 3.0, 5.0].map(comments),
                ["Žádné komentáře", "1 komentář", "3 komentáře", "5 komentářů"]
            );
            assert_eq!(comments(1.5), "1.5 komentářů", "a missing form is `other`");
            assert_eq!(
                lang::choice!(
                    1204,
                    ":name left :count comment",
                    ":name left :count comments",
                    name = "Taylor",
                    count = "1,204",
                ),
                "Taylor: 1,204"
            );
        })
        .await;
}

#[tokio::test]
async fn a_fallback_translation_follows_its_own_languages_plurals() {
    let root = root(
        "plural-fallback",
        &[(
            "lang/fr.json",
            r#"{":count items": {"one": ":count article", "other": ":count articles"}}"#,
        )],
    );

    configure(&root)
        .create()
        .scope(async || {
            assert_eq!(lang::choice!(0, ":count item", ":count items"), "0 article");
        })
        .await;
}

#[derive(Debug, Deserialize, Validate)]
#[validate(anyone)]
struct Order {
    #[validate(required, email, label = "email address")]
    email: String,
    #[validate(required.message("Please choose a :attribute."))]
    size: String,
    #[validate(label = "delivery method")]
    delivery: Option<String>,
    #[validate(required_if(delivery, "ship"), label = "shipping address")]
    address: Option<String>,
    #[validate(Slug)]
    handle: Option<String>,
}

struct Slug;

impl ValidationRule for Slug {
    async fn validate(&self, field: &Field<'_>) -> Result<(), RuleError> {
        Err(field.reject("The :attribute field must be a slug."))
    }
}

fn shop(root: &Path) -> Application {
    configure(root)
        .with_routing(|routing, _| {
            routing.api(|route: &mut Router| {
                route.post("/orders", async |request: Request| -> laravel::Result<&'static str> {
                    lang::set_locale(request.preferred_locale());
                    request.validate::<Order>().await?;

                    Ok("ordered")
                });
            });
        })
        .create()
}

#[tokio::test]
async fn validation_messages_and_labels_are_translated() {
    let root = root("validation", &[SPANISH]);
    let input = json!({"email": "taylor", "delivery": "ship", "handle": "Not a slug"});

    let response = shop(&root)
        .post("/api/orders")
        .header("accept-language", "es-MX,es;q=0.9,en;q=0.5")
        .json(input.clone())
        .await;

    response.assert_status(422);
    assert_eq!(
        response.json()["message"],
        "El campo correo electrónico debe ser un correo válido. (y 3 errores más)"
    );
    assert_eq!(
        response.json()["errors"],
        json!({
            "email": ["El campo correo electrónico debe ser un correo válido."],
            "size": ["Elige un size."],
            "address": ["El campo dirección de envío es obligatorio cuando método de entrega es ship."],
            "handle": ["El campo handle debe ser un slug."]
        })
    );

    let response = shop(&root).post("/api/orders").json(input).await;

    assert_eq!(
        response.json()["errors"]["email"],
        json!(["The email address field must be a valid email address."])
    );
}

#[tokio::test]
async fn the_preferred_locale_is_the_best_match_among_the_applications_languages() {
    let root = root("negotiation", &[SPANISH, PORTUGUESE, SIMPLIFIED, TRADITIONAL]);
    let app = configure(&root)
        .with_routing(|routing, _| {
            routing.routes(|route: &mut Router| {
                route.get("/locale", async |request: Request| request.preferred_locale());
            });
        })
        .create();

    for (header, expected) in [
        (Some("fr, es-MX;q=0.8"), "es"),
        (Some("de;q=0.9, pt;q=0.8"), "pt_BR"),
        (Some("pt-BR"), "pt_BR"),
        (Some("zh-Hant-TW"), "zh_Hant"),
        (Some("es;q=0, en;q=0.5"), "en"),
        (Some("*"), "en"),
        (Some("de"), "en"),
        (None, "en"),
    ] {
        let request = app.get("/locale");
        let request = match header {
            Some(header) => request.header("accept-language", header),
            None => request,
        };

        assert_eq!(request.await.text(), expected, "{header:?}");
    }
}

#[tokio::test]
async fn the_preferred_locale_is_in_the_script_that_the_visitors_region_reads() {
    for (files, header, expected) in [
        (["zh_Hans", "zh_Hant"], "zh-TW,zh;q=0.9", "zh_Hant"),
        (["zh_Hans", "zh_Hant"], "zh-HK", "zh_Hant"),
        (["zh_Hans", "zh_Hant"], "zh-CN", "zh_Hans"),
        (["zh", "zh_Hant"], "zh-TW", "zh_Hant"),
        (["zh_CN", "zh_TW"], "zh-HK", "zh_TW"),
        (["zh_CN", "zh_TW"], "zh-SG", "zh_CN"),
        (["es", "es_AR"], "es-MX", "es"),
    ] {
        let paths = files.map(|locale| format!("lang/{locale}.json"));
        let root = root("scripts", &paths.each_ref().map(|path| (path.as_str(), "{}")));
        let app = configure(&root)
            .with_routing(|routing, _| {
                routing.routes(|route: &mut Router| {
                    route.get("/locale", async |request: Request| request.preferred_locale());
                });
            })
            .create();

        let response = app.get("/locale").header("accept-language", header).await;

        assert_eq!(response.text(), expected, "{header} with {files:?}");
    }
}

#[cfg(feature = "minijinja")]
#[tokio::test]
async fn templates_translate_text_and_escape_the_replacements() {
    let root = root(
        "views",
        &[
            SPANISH,
            (
                "resources/views/welcome.html",
                r#"<h1>{{ __("Welcome back, :name!", name=name) }}</h1>{{ trans_choice(1, ":count item", ":count items") }}"#,
            ),
        ],
    );

    let html = configure(&root)
        .create()
        .scope(async || {
            lang::set_locale("es");

            laravel::view::view("welcome", laravel::view::data! { name => "<b>Taylor</b>" }).render()
        })
        .await
        .unwrap();

    assert_eq!(
        html.into_string(),
        "<h1>¡Bienvenido de nuevo, &lt;b&gt;Taylor&lt;/b&gt;!</h1>1 item"
    );
}

#[cfg(feature = "minijinja")]
#[tokio::test]
async fn translation_placeholders_show_nothing_for_none() {
    let root = root(
        "nullable",
        &[(
            "resources/views/receipt.html",
            r#"{{ __("[:notes]", notes=notes) }} {{ trans_choice(2, "item", ":count items [:notes]", notes=notes) }}"#,
        )],
    );

    let html = configure(&root)
        .create()
        .scope(async || laravel::view::view("receipt", laravel::view::data! { notes => None::<&str> }).render())
        .await
        .unwrap();

    assert_eq!(html.into_string(), "[] 2 items []");
}

#[derive(Default)]
struct Locales(Mutex<Vec<String>>);

#[derive(Queueable)]
struct SendReceipt;

#[job]
impl SendReceipt {
    async fn handle(self, locales: Inject<Locales>) -> laravel::Result<()> {
        locales.0.lock().unwrap().push(format!(
            "{}: {}",
            lang::locale(),
            lang::get!("Welcome back, :name!", name = "Taylor")
        ));

        Ok(())
    }
}

#[derive(Queueable)]
struct Onboard;

#[workflow]
impl Onboard {
    async fn handle(self, run: &Run, locales: Inject<Locales>) -> laravel::Result<()> {
        run.step("greet", async {
            locales.0.lock().unwrap().push(lang::get!("Dashboard"));
            Ok(())
        })
        .await
    }
}

#[tokio::test]
async fn jobs_and_workflows_run_in_the_locale_they_were_started_in() {
    let root = root("jobs", &[SPANISH, PORTUGUESE]);
    let app = configure(&root)
        .with_config(|config, _| {
            config.queue.default = "sync".into();
            config.workflow.default = "memory".into();
        })
        .with_services(|services| {
            services.instance(Locales::default());
        })
        .create();

    app.scope(async || {
        SendReceipt.dispatch().await.unwrap();
        lang::set_locale("es");
        laravel::queue::chain((SendReceipt, SendReceipt)).await.unwrap();
        lang::set_locale("pt_BR");
        Onboard.start().await.unwrap();
    })
    .await;

    assert_eq!(
        *app.resolve::<Locales>().await.0.lock().unwrap(),
        [
            "en: Welcome back, Taylor!",
            "es: ¡Bienvenido de nuevo, Taylor!",
            "es: ¡Bienvenido de nuevo, Taylor!",
            "Painel"
        ]
    );
}

#[tokio::test]
async fn the_applications_translations_replace_a_packages() {
    let root = root("packages", &[("lang/es.json", r#"{"Dashboard": "Tablero"}"#)]);
    let app = configure(&root)
        .with_services(|services| {
            services.translations(laravel::embed!("tests/fixtures/package/lang"));
        })
        .create();

    app.scope(async || {
        lang::set_locale("es");

        assert_eq!(lang::get!("Dashboard"), "Tablero");
        assert_eq!(lang::get!("Greetings"), "Saludos");
    })
    .await;
}

#[tokio::test]
async fn the_preferred_locale_ignores_languages_that_only_a_package_speaks() {
    let root = root("package-negotiation", &[PORTUGUESE]);
    let app = configure(&root)
        .with_services(|services| {
            services.translations(laravel::embed!("tests/fixtures/package/lang"));
        })
        .with_routing(|routing, _| {
            routing.routes(|route: &mut Router| {
                route.get("/locale", async |request: Request| request.preferred_locale());
            });
        })
        .create();

    let response = app.get("/locale").header("accept-language", "es, pt;q=0.5").await;

    assert_eq!(response.text(), "pt_BR");
}

#[tokio::test]
async fn an_empty_translation_counts_as_missing() {
    let root = root(
        "empty",
        &[(
            "lang/es.json",
            r#"{
                "Settings": "",
                "Greetings": "",
                ":count items": {"one": "", "other": ""},
                ":count files": {"one": "", "other": ":count archivos"}
            }"#,
        )],
    );
    let app = configure(&root)
        .with_services(|services| {
            services.translations(laravel::embed!("tests/fixtures/package/lang"));
        })
        .create();

    app.scope(async || {
        lang::set_locale("es");

        assert_eq!(lang::get!("Settings"), "Settings");
        assert_eq!(lang::get!("Greetings"), "Saludos", "the package translates it");
        assert_eq!(lang::choice!(1, ":count item", ":count items"), "1 item");
        assert_eq!(lang::choice!(1, ":count file", ":count files"), "1 archivos");
    })
    .await;
}

#[cfg(feature = "minijinja")]
#[tokio::test]
async fn an_email_is_built_in_its_own_locale() {
    use laravel::mail::{self, Mailable, Message};
    use laravel::view::{data, view};

    struct Welcome;

    impl Mailable for Welcome {
        fn build(&self) -> laravel::Result<Message> {
            Ok(Message::new()
                .to("taylor@laravel.com")
                .subject(lang::get!("Welcome back, :name!", name = "Taylor"))
                .view(view("welcome", data! {})))
        }
    }

    /// Changes the language while it's built, and then fails.
    struct Broken;

    impl Mailable for Broken {
        fn build(&self) -> laravel::Result<Message> {
            lang::set_locale("fr");
            assert_eq!(lang::locale(), "fr");

            Err(laravel::abort_with(500, "broken"))
        }
    }

    let root = root(
        "mail",
        &[
            SPANISH,
            PORTUGUESE,
            (
                "resources/views/welcome.html",
                r#"{% extends "laravel::mail.message" %}{% block content %}{{ __("Dashboard") }}{% endblock %}"#,
            ),
        ],
    );

    configure(&root)
        .create()
        .scope(async || {
            let emails = mail::fake();
            lang::set_locale("pt_BR");

            mail::to("abigail@laravel.com")
                .locale("es")
                .send(Welcome)
                .await
                .unwrap();
            mail::to("abigail@laravel.com")
                .locale("es")
                .send_background(Welcome)
                .unwrap();
            mail::locale("es").queue(Welcome).await.unwrap();
            assert!(mail::to("abigail@laravel.com").locale("es").send(Broken).await.is_err());
            assert_eq!(lang::locale(), "pt_BR");
            mail::send(Welcome).await.unwrap();

            let sent = emails.sent::<Welcome>();
            let queued = emails.queued::<Welcome>();
            for email in [&*sent[0], &*sent[1], &*queued[0]] {
                assert_eq!(email.subject(), "¡Bienvenido de nuevo, Taylor!");
                assert!(email.html().unwrap().contains(r#"<html lang="es">"#));
            }
            assert_eq!(sent[2].subject(), "Welcome back, Taylor!");
            let html = sent[2].html().unwrap();
            assert!(
                html.contains(r#"<html lang="pt-BR">"#) && html.contains("Painel"),
                "{html}"
            );
        })
        .await;
}

struct Reader(Option<&'static str>);

impl Receives<Feed> for Reader {
    fn route(&self) -> Option<()> {
        Some(())
    }

    fn preferred_locale(&self) -> Option<String> {
        self.0.map(Into::into)
    }
}

/// Records the message with the language that delivers it.
#[derive(Clone, Copy)]
struct Feed;

#[notification::channel(name = "localization-feed")]
impl Feed {
    async fn send(_route: (), message: String) -> laravel::Result<()> {
        tokio::task::yield_now().await;
        let line = format!("{}: {message}", lang::locale());
        laravel::resolve::<Locales>().await?.0.lock().unwrap().push(line);

        Ok(())
    }
}

struct Greeting;

#[notification]
impl Greeting {
    #[via(Feed)]
    fn feed(&self, _reader: &Reader) -> String {
        lang::get!("Welcome back, :name!", name = "Taylor")
    }
}

#[tokio::test]
async fn a_notification_is_built_and_delivered_in_its_own_locale() {
    let root = root("notifications", &[SPANISH]);
    let app = configure(&root)
        .with_config(|config, _| {
            config.app.key = Some(Encrypter::generate_key(Cipher::Aes256Cbc));
            config.queue.default = "sync".into();
        })
        .with_services(|services| {
            services.instance(Locales::default());
        })
        .create();

    app.scope(async || {
        let (sent, locale) = tokio::join!(
            async { notification::to(&Reader(None)).locale("es").send(Greeting).await },
            async { lang::locale() },
        );
        sent.unwrap();
        assert_eq!(locale, "en", "work running alongside keeps its language");

        notification::to(&Reader(None))
            .locale("es")
            .queue(Greeting)
            .await
            .unwrap();
        notification::to(&Reader(None)).send(Greeting).await.unwrap();
    })
    .await;

    assert_eq!(
        *app.resolve::<Locales>().await.0.lock().unwrap(),
        [
            "es: ¡Bienvenido de nuevo, Taylor!",
            "es: ¡Bienvenido de nuevo, Taylor!",
            "en: Welcome back, Taylor!"
        ]
    );
}

#[tokio::test]
async fn each_notifiable_reads_a_notification_in_its_preferred_locale() {
    let root = root("preferences", &[SPANISH]);
    let app = configure(&root)
        .with_config(|config, _| {
            config.app.key = Some(Encrypter::generate_key(Cipher::Aes256Cbc));
            config.queue.default = "sync".into();
        })
        .with_services(|services| {
            services.instance(Locales::default());
        })
        .create();

    app.scope(async || {
        let team = [Reader(Some("es")), Reader(None)];

        notification::to(&team[..]).send(Greeting).await.unwrap();
        notification::to(&team[..]).queue(Greeting).await.unwrap();
        notification::to(&team[..]).locale("fr").send(Greeting).await.unwrap();
        assert_eq!(lang::locale(), "en");
    })
    .await;

    assert_eq!(
        *app.resolve::<Locales>().await.0.lock().unwrap(),
        [
            "es: ¡Bienvenido de nuevo, Taylor!",
            "en: Welcome back, Taylor!",
            "es: ¡Bienvenido de nuevo, Taylor!",
            "en: Welcome back, Taylor!",
            "fr: Welcome back, Taylor!",
            "fr: Welcome back, Taylor!",
        ]
    );
}

#[cfg(feature = "minijinja")]
#[tokio::test]
async fn an_email_is_in_the_locale_its_recipients_prefer_with_a_translated_subject() {
    use laravel::mail::{self, Address, Mailable};

    #[derive(Mailable)]
    #[mail(subject = "Order #{order_id} costs ${total:.2}")]
    struct OrderShipped {
        order_id: u32,
        total: f64,
    }

    #[derive(Mailable)]
    #[mail(view = "mail.order-shipped")]
    struct PlanChanged;

    #[derive(Mailable)]
    #[mail(view = "mail.order-shipped", subject = Self::subject)]
    struct CartReminder {
        items: u32,
    }

    impl CartReminder {
        fn subject(&self) -> String {
            lang::choice!(self.items, "You left :count item", "You left :count items")
        }
    }

    let root = root(
        "mail-preferences",
        &[
            (
                "lang/es.json",
                r#"{
                    "Order #{order_id} costs ${total:.2}": "Son ${total} por el pedido {order_id}",
                    "Plan Changed": "Plan cambiado",
                    "You left :count items": {"one": "Dejaste :count artículo", "other": "Dejaste :count artículos"}
                }"#,
            ),
            ("resources/views/mail/order-shipped.html", "Hi"),
        ],
    );

    configure(&root)
        .create()
        .scope(async || {
            let emails = mail::fake();
            let order = || OrderShipped {
                order_id: 7,
                total: 9.5,
            };
            let spanish = Address::new("abigail@laravel.com").with_locale("es");

            mail::to(&spanish).send(order()).await.unwrap();
            mail::to(&spanish).send_background(order()).unwrap();
            mail::to([&spanish, &spanish])
                .cc("james@laravel.com")
                .send(order())
                .await
                .unwrap();
            mail::to(&spanish).to("taylor@laravel.com").send(order()).await.unwrap();
            mail::to(&spanish).locale("en").send(order()).await.unwrap();
            mail::to(&spanish).send(PlanChanged).await.unwrap();
            mail::to(&spanish).send(CartReminder { items: 3 }).await.unwrap();
            mail::to("taylor@laravel.com")
                .send(CartReminder { items: 1 })
                .await
                .unwrap();

            let subjects: Vec<String> = emails
                .sent::<OrderShipped>()
                .iter()
                .map(|email| email.subject().to_owned())
                .collect();
            let (translated, english) = ("Son $9.50 por el pedido 7", "Order #7 costs $9.50");
            assert_eq!(subjects, [translated, translated, translated, english, english]);
            assert_eq!(emails.sent::<PlanChanged>()[0].subject(), "Plan cambiado");
            let reminders = emails.sent::<CartReminder>();
            assert_eq!(reminders[0].subject(), "Dejaste 3 artículos");
            assert_eq!(reminders[1].subject(), "You left 1 item");
        })
        .await;
}

#[test]
fn an_invalid_translation_stops_the_application() {
    for (json, problem) in [
        (r#"["Tablero"]"#, "isn't a JSON object"),
        (
            r#"{"Dashboard": ["Tablero"]}"#,
            "`Dashboard` with a value that isn't a string",
        ),
        (
            r#"{":count items": {"single": "1"}}"#,
            "the unknown plural form `single`",
        ),
        (
            r#"{":count items": {"one": "1"}}"#,
            "plural forms that don't include `other`",
        ),
    ] {
        let root = root("invalid", &[("lang/es.json", json)]);

        let Err(StartupError::Translations(error)) = configure(&root).try_create() else {
            panic!("the application started with {json}");
        };

        assert!(error.contains("es.json`") && error.contains(problem), "{error}");
    }
}

#[cfg(feature = "database")]
#[tokio::test]
async fn page_links_are_translated() {
    let root = root("pagination", &[SPANISH]);

    let links = configure(&root)
        .create()
        .scope(async || {
            lang::set_locale("es");

            serde_json::to_value(laravel::pagination::Paginator::new(vec![3, 4], 10, 2, 2)).unwrap()["links"].clone()
        })
        .await;

    assert_eq!(links[0]["label"], "&laquo; Anterior");
    assert_eq!(links[6]["label"], "Next &raquo;", "the files don't translate Next");
}

#[tokio::test]
async fn lang_publish_adds_the_missing_messages_and_keeps_the_translations() {
    let root = root(
        "publish",
        &[(
            "lang/pt_BR.json",
            r#"{
                "Zebra": "Zebra",
                "Next": "Próximo",
                "apple": "maçã",
                ":count items": {"other": ":count itens", "one": ":count item", "=0": "Nada"}
            }"#,
        )],
    );

    configure(&root)
        .create()
        .command("lang:publish pt-br")
        .await
        .assert_successful()
        .assert_error_output_contains("messages added to `lang/pt_BR.json`.");

    let json = std::fs::read_to_string(root.join("lang/pt_BR.json")).unwrap();
    let translations: serde_json::Map<String, serde_json::Value> = serde_json::from_str(&json).unwrap();
    assert_eq!(translations["Next"], "Próximo");
    assert_eq!(translations["Previous"], "");
    assert_eq!(translations["The :attribute field is required."], "");
    assert_eq!(
        translations["(and :count more errors)"],
        json!({"one": "", "many": "", "other": ""})
    );
    assert!(translations.keys().is_sorted_by_key(|text| text.to_lowercase()));
    assert!(
        json.contains(
            r#"    ":count items": {
        "=0": "Nada",
        "one": ":count item",
        "other": ":count itens"
    },"#
        ),
        "{json}"
    );

    // The published file loads, and its empty translations fall back...
    let app = configure(&root).create();
    app.scope(async || {
        lang::set_locale("pt_BR");
        assert_eq!(lang::get!("Next"), "Próximo");
        assert_eq!(lang::get!("Previous"), "Previous");
        assert_eq!(
            lang::choice!(2, "(and :count more error)", "(and :count more errors)"),
            "(and 2 more errors)"
        );
    })
    .await;

    app.command("lang:publish pt_BR")
        .await
        .assert_successful()
        .assert_error_output_contains("No messages to add to `lang/pt_BR.json`.");
    assert_eq!(std::fs::read_to_string(root.join("lang/pt_BR.json")).unwrap(), json);
}

#[tokio::test]
async fn lang_publish_creates_the_file_only_for_a_language_code() {
    let root = root("publish-new", &[]);
    let app = configure(&root).create();

    for name in ["spanish", "../es"] {
        app.command(&format!("lang:publish {name}"))
            .await
            .assert_exit_code(2)
            .assert_error_output_contains(&format!(
                "invalid value `{name}` for `<LOCALE>`\nexpected a language code, such as `es` or `pt_BR`"
            ));
    }
    assert!(!root.join("lang").exists());

    app.command("lang:publish es").await.assert_successful();
    assert!(root.join("lang/es.json").exists());
}
