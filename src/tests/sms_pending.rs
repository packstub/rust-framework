//! Tests of `sms::pending` that need an application.

use crate::config::Env;
use crate::config::sms::Telnyx;
use crate::crypt::{Cipher, Encrypter};
use crate::http::client;
use crate::queue::delivery;
use crate::sms::pending::{self, Deliver};

fn app() -> crate::Application {
    crate::Application::configure()
        .replace_env(Env::default())
        .with_config(|config, _| {
            config.app.key = Some(Encrypter::generate_key(Cipher::Aes256Cbc));
            config.sms.add_sender("telnyx", Telnyx::new("KEY_TEST"));
            config.sms.default = "telnyx".into();
            config.sms.from = Some("+15555550100".into());
        })
        .create()
}

#[tokio::test]
async fn queued_messages_are_encrypted_in_the_job_payload() {
    app()
        .scope(async || {
            let queue = crate::queue::fake();

            crate::sms::to("+15555550123")
                .queue("Your sign-in code is 913642")
                .on_queue("sms")
                .await
                .unwrap();

            let pushed = queue.pushed::<Deliver>();
            assert_eq!((pushed.len(), pushed[0].queue()), (1, "sms"));
            let job = pushed[0].job();
            assert!(!serde_json::to_string(job).unwrap().contains("913642"));
            let sms = pending::decrypt(&job.sms).unwrap();
            assert_eq!(
                (job.sender.as_str(), sms.to().as_str(), sms.text()),
                ("telnyx", "+15555550123", "Your sign-in code is 913642")
            );
        })
        .await;
}

#[tokio::test]
async fn only_permanent_provider_rejections_skip_retries() {
    app()
        .scope(async || {
            let error = |code: &str| serde_json::json!({ "errors": [{ "code": code, "title": "Conflict" }] });
            for (status, body, permanent) in [
                (422, error("40002"), true),
                (401, error("10009"), true),
                (409, error("40321"), true),
                (409, error("10036"), false),
                (429, error("10011"), false),
                (503, error("10016"), false),
            ] {
                let _http = client::fake().with("api.telnyx.com/*", client::response().status(status).json(body));

                let error = crate::sms::to("+15555550123").send("Hi").await.unwrap_err();

                assert_eq!(delivery::refused(&error), permanent, "HTTP {status}");
            }

            let _http = client::fake().with("api.telnyx.com/*", client::failed_connection());
            let error = crate::sms::to("+15555550123").send("Hi").await.unwrap_err();
            assert!(!delivery::refused(&error));
        })
        .await;
}
