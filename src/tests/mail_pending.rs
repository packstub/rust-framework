//! Tests of `mail::pending` that need an application.

use crate::config::Env;
use crate::config::mail::Resend;
use crate::crypt::{Cipher, Encrypter};
use crate::http::client;
use crate::mail::Message;
use crate::mail::pending::{self, Deliver};
use crate::queue::delivery;

fn app() -> crate::Application {
    crate::Application::configure()
        .replace_env(Env::default())
        .with_config(|config, _| {
            config.app.key = Some(Encrypter::generate_key(Cipher::Aes256Cbc));
            config.mail.add_mailer("resend", Resend::new("re_test"));
            config.mail.default = "resend".into();
        })
        .create()
}

#[tokio::test]
async fn queued_email_is_encrypted_in_the_job_payload() {
    app()
        .scope(async || {
            let queue = crate::queue::fake();

            crate::mail::to("taylor@laravel.com")
                .queue(Message::new().subject("Your sign-in code is 913642"))
                .on_queue("mail")
                .await
                .unwrap();

            let pushed = queue.pushed::<Deliver>();
            assert_eq!((pushed.len(), pushed[0].queue()), (1, "mail"));
            let job = pushed[0].job();
            assert!(!serde_json::to_string(job).unwrap().contains("913642"));
            let email = pending::decrypt(&job.email).unwrap();
            assert_eq!(
                (job.mailer.as_str(), email.subject()),
                ("resend", "Your sign-in code is 913642")
            );
        })
        .await;
}

#[tokio::test]
async fn only_permanent_provider_rejections_skip_retries() {
    app()
        .scope(async || {
            for (status, permanent) in [(422, true), (403, true), (409, false), (429, false), (503, false)] {
                let _http = client::fake().with("api.resend.com/*", client::response().status(status));

                let error = crate::mail::to("taylor@laravel.com")
                    .send(Message::new().text("Hi"))
                    .await
                    .unwrap_err();

                assert_eq!(delivery::refused(&error), permanent, "HTTP {status}");
            }

            let _http = client::fake().with("api.resend.com/*", client::failed_connection());
            let error = crate::mail::to("taylor@laravel.com")
                .send(Message::new().text("Hi"))
                .await
                .unwrap_err();
            assert!(!delivery::refused(&error));
        })
        .await;
}

#[cfg(feature = "ses")]
#[tokio::test]
async fn ses_rejections_skip_retries() {
    use crate::config::mail::Ses;

    for (status, error_type, permanent) in [(400, "MessageRejected", true), (503, "ServiceUnavailable", false)] {
        let server = axum::Router::new().fallback(move || async move {
            (
                axum::http::StatusCode::from_u16(status).unwrap(),
                [("x-amzn-ErrorType", error_type)],
                axum::Json(serde_json::json!({ "message": "Email address is not verified." })),
            )
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, server).await.unwrap() });
        let app = crate::Application::configure()
            .replace_env(Env::default())
            .with_config(move |config, _| {
                config.mail.add_mailer(
                    "ses",
                    Ses::new()
                        .region("us-east-1")
                        .endpoint(endpoint)
                        .credentials("AKIDEXAMPLE", "secret"),
                );
                config.mail.default = "ses".into();
            })
            .create();

        let error = app
            .scope(async || {
                crate::mail::to("taylor@laravel.com")
                    .send(Message::new().text("Hi"))
                    .await
                    .unwrap_err()
            })
            .await;

        assert_eq!(delivery::refused(&error), permanent, "HTTP {status}: {error}");
    }
}
