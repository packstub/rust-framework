use std::sync::LazyLock;

use serde::Deserialize;
use serde_json::{Value, json};

use super::{SentSms, Sms};
use crate::config::sms::Telnyx;
use crate::http::client::{self, Client};
use crate::queue::delivery::Rejection;
use crate::{Error, Result};

static CLIENT: LazyLock<Client> = LazyLock::new(Client::for_provider);

/// Send the message with Telnyx's `POST /v2/messages`.
pub(super) async fn send(settings: &Telnyx, sms: &Sms) -> Result<SentSms> {
    if settings.key.is_empty() {
        return Err(crate::error::fail(
            "the Telnyx sender has no API key; set `TELNYX_KEY` or `TELNYX_API_KEY`",
        ));
    }
    if sms.from().is_none() && settings.messaging_profile_id.is_none() {
        return Err(crate::error::fail(
            "the Telnyx sender needs a `from` number or a messaging profile; set `SMS_FROM` or \
             `TELNYX_MESSAGING_PROFILE_ID`",
        ));
    }

    let mut body = json!({ "to": sms.to().as_str(), "text": sms.text() });
    if let Some(from) = sms.from() {
        body["from"] = from.into();
    }
    if let Some(profile) = &settings.messaging_profile_id {
        body["messaging_profile_id"] = profile.as_str().into();
    }

    let response = CLIENT
        .post(format!("{}/v2/messages", settings.endpoint.trim_end_matches('/')))
        .token(&settings.key)
        .header("Idempotency-Key", sms.id())
        .json(body)
        .timeout(settings.timeout)
        .send()
        .await
        .map_err(|error| {
            use crate::error::ErrorInternals as _;

            Error::wrap(error, "couldn't send the SMS to Telnyx")
        })?;
    if !response.successful() {
        return Err(rejection(response));
    }

    #[derive(Deserialize)]
    struct Created {
        data: Data,
    }
    #[derive(Deserialize)]
    struct Data {
        id: String,
    }
    let created: Created = response.json()?;

    Ok(SentSms::new(created.data.id))
}

/// Telnyx's error, with the response as its source so a queued message can tell a rejection
/// from an outage. A conflict other than a request still in progress is [refused](Rejection::refused).
fn rejection(response: client::Response) -> Error {
    let body = response.json::<Value>().ok();
    let error = body.as_ref().and_then(|body| body.get("errors")?.get(0));
    let message = error
        .and_then(|error| error.get("detail").or_else(|| error.get("title")))
        .and_then(Value::as_str)
        .map_or_else(|| response.text().into_owned(), str::to_owned);
    let refused = response.status() == 409 && !in_progress(body.as_ref());
    let rejection = Rejection::new("Telnyx", "SMS", response, message);

    Error::new(500, if refused { rejection.refused() } else { rejection })
}

/// Whether a 409 from Telnyx says a request with the same idempotency key is still running,
/// which a retry can wait out, rather than a messaging profile that can't send.
fn in_progress(body: Option<&Value>) -> bool {
    body.and_then(|body| body["errors"].as_array())
        .is_some_and(|errors| errors.iter().any(|error| error["code"] == "10036"))
}
