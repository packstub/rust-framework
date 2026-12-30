//! The HTTP API that applications publish events through and read channel details from. Each
//! request carries a signature made with the application's secret.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{FromRequest, FromRequestParts, Path, Request};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use indexmap::IndexMap;
use md5::{Digest, Md5};
use serde_json::{Map, Value, json};

use super::Shared;
use super::app::{App, UsersError};
use super::channel::Info;
use crate::crypt::hmac;

/// How far a request's `auth_timestamp` may be from the server's clock, in seconds.
const SIGNATURE_TOLERANCE: i64 = 600;

/// A request whose signature matches its application's secret.
pub(super) struct Signed {
    app: Arc<App>,
    query: BTreeMap<String, String>,
    body: Bytes,
}

impl FromRequest<Arc<Shared>> for Signed {
    type Rejection = Response;

    async fn from_request(request: Request, shared: &Arc<Shared>) -> Result<Self, Self::Rejection> {
        let (mut parts, body) = request.into_parts();
        let Path(params) = Path::<HashMap<String, String>>::from_request_parts(&mut parts, shared)
            .await
            .map_err(IntoResponse::into_response)?;
        let id = params.get("app").map(String::as_str).unwrap_or_default();
        let app = shared
            .app_by_id(id)
            .ok_or_else(|| failure(StatusCode::NOT_FOUND, format!("No matching application for ID [{id}].")))?;
        let method = parts.method.clone();
        let uri = parts.uri.clone();
        let body = Bytes::from_request(Request::from_parts(parts, body), shared)
            .await
            .map_err(IntoResponse::into_response)?;
        let query: BTreeMap<String, String> = url::form_urlencoded::parse(uri.query().unwrap_or_default().as_bytes())
            .into_owned()
            .collect();

        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX));
        if !verify(&app.settings.secret, method.as_str(), uri.path(), &query, &body, now) {
            return Err(failure(StatusCode::UNAUTHORIZED, "Authentication signature invalid."));
        }

        Ok(Self { app, query, body })
    }
}

/// Whether the request's `auth_signature` signs its method, path, and query, with the body's MD5
/// standing in for the body, and its `auth_timestamp` is recent.
fn verify(secret: &str, method: &str, path: &str, query: &BTreeMap<String, String>, body: &[u8], now: i64) -> bool {
    let mut params = query.clone();
    for key in ["auth_signature", "body_md5", "appId", "appKey", "channelName"] {
        params.remove(key);
    }
    if !body.is_empty() {
        params.insert("body_md5".into(), hex::encode(Md5::digest(body)));
    }
    let canonical = params
        .iter()
        .map(|(key, value)| format!("{key}={value}"))
        .collect::<Vec<_>>()
        .join("&");
    let signature = query.get("auth_signature").map(String::as_str).unwrap_or_default();
    let recent = query
        .get("auth_timestamp")
        .and_then(|timestamp| timestamp.parse::<i64>().ok())
        .is_some_and(|timestamp| (now - timestamp).abs() <= SIGNATURE_TOLERANCE);

    hmac::verify(
        secret.as_bytes(),
        [method, "\n", path, "\n", canonical.as_str()],
        signature,
    ) && recent
}

fn failure(status: StatusCode, message: impl Into<String>) -> Response {
    (status, message.into()).into_response()
}

/// Why the API refuses a published event.
pub(super) enum Refusal {
    /// The body isn't a JSON object.
    NotAnObject,
    /// The event's fields are missing or have the wrong types.
    Invalid(IndexMap<String, Vec<String>>),
}

impl IntoResponse for Refusal {
    fn into_response(self) -> Response {
        match self {
            Self::NotAnObject => failure(StatusCode::BAD_REQUEST, "The request body must be a JSON object."),
            Self::Invalid(errors) => (StatusCode::UNPROCESSABLE_ENTITY, Json(errors)).into_response(),
        }
    }
}

fn json_body(body: &[u8]) -> Result<Map<String, Value>, Refusal> {
    match serde_json::from_slice(body) {
        Ok(Value::Object(body)) => Ok(body),
        _ => Err(Refusal::NotAnObject),
    }
}

/// `POST /apps/{app}/events`: publishes an event to one or more channels.
pub(super) async fn events(signed: Signed) -> Result<Response, Refusal> {
    let body = json_body(&signed.body)?;
    let mut errors = Errors::default();
    errors.require_string(&body, "name", "name");
    errors.require_string(&body, "data", "data");
    let channels = errors.channels(&body);
    errors.optional_string(&body, "socket_id", "socket_id");
    errors.optional_string(&body, "info", "info");
    errors.respond()?;

    signed.app.publish(
        body["name"].as_str().unwrap_or_default(),
        body["data"].as_str().unwrap_or_default(),
        &channels,
        body.get("socket_id").and_then(Value::as_str),
    );

    Ok(match body.get("info").and_then(Value::as_str) {
        Some(info) => Json(json!({ "channels": signed.app.info(&channels, &Info::parse(info)) })).into_response(),
        None => Json(json!({})).into_response(),
    })
}

/// `POST /apps/{app}/batch_events`: publishes several events, each to one channel.
pub(super) async fn batch_events(signed: Signed) -> Result<Response, Refusal> {
    let body = json_body(&signed.body)?;
    let mut errors = Errors::default();
    let batch = match body.get("batch") {
        Some(Value::Array(batch)) => batch.as_slice(),
        Some(_) => {
            errors.add("batch", "The batch field must be an array.");
            &[]
        }
        None => {
            errors.add("batch", "The batch field is required.");
            &[]
        }
    };
    let empty = Map::new();
    for (index, item) in batch.iter().enumerate() {
        let item = item.as_object().unwrap_or(&empty);
        let prefix = format!("batch.{index}");
        errors.require_string(item, "name", &format!("{prefix}.name"));
        errors.require_string(item, "data", &format!("{prefix}.data"));
        match item.get("channel") {
            Some(Value::String(_)) => {}
            None | Some(Value::Null) => errors.add(
                &format!("{prefix}.channel"),
                format!("The {prefix}.channel field is required when channels is not present."),
            ),
            Some(_) => errors.add(
                &format!("{prefix}.channel"),
                format!("The {prefix}.channel field must be a string."),
            ),
        }
        errors.optional_string(item, "socket_id", &format!("{prefix}.socket_id"));
        errors.optional_string(item, "info", &format!("{prefix}.info"));
    }
    errors.respond()?;

    let mut results = Vec::new();
    for item in batch {
        let channel = item["channel"].as_str().unwrap_or_default().to_owned();
        signed.app.publish(
            item["name"].as_str().unwrap_or_default(),
            item["data"].as_str().unwrap_or_default(),
            std::slice::from_ref(&channel),
            item.get("socket_id").and_then(Value::as_str),
        );
        let info = item.get("info").and_then(Value::as_str);
        results.push(info.map(|info| signed.app.channel_info(&channel, &Info::parse(info))));
    }

    if results.iter().all(Option::is_none) {
        return Ok(Json(json!({ "batch": {} })).into_response());
    }
    let batch: Vec<Value> = results
        .into_iter()
        .map(|details| details.unwrap_or_else(|| json!({})))
        .collect();

    Ok(Json(json!({ "batch": batch })).into_response())
}

/// `GET /apps/{app}/channels`: the channels with subscribers, optionally those whose names start
/// with `filter_by_prefix`.
pub(super) async fn channels(signed: Signed) -> Response {
    let prefix = signed
        .query
        .get("filter_by_prefix")
        .map(String::as_str)
        .unwrap_or_default();
    let info = Info::parse(signed.query.get("info").map(String::as_str).unwrap_or_default());

    Json(json!({ "channels": signed.app.channels(prefix, &info) })).into_response()
}

/// `GET /apps/{app}/channels/{channel}`: one channel's details.
pub(super) async fn channel(Path((_, channel)): Path<(String, String)>, signed: Signed) -> Response {
    let info = Info::parse(signed.query.get("info").map(String::as_str).unwrap_or_default()).with("occupied");
    Json(signed.app.channel_info(&channel, &info)).into_response()
}

/// `GET /apps/{app}/channels/{channel}/users`: the user IDs subscribed to a presence channel.
pub(super) async fn channel_users(Path((_, channel)): Path<(String, String)>, signed: Signed) -> Response {
    match signed.app.users(&channel) {
        Ok(ids) => {
            let users: Vec<Value> = ids.into_iter().map(|id| json!({ "id": id })).collect();

            Json(json!({ "users": users })).into_response()
        }
        Err(UsersError::NotFound) => (StatusCode::NOT_FOUND, Json(json!({}))).into_response(),
        Err(UsersError::NotPresence) => (StatusCode::BAD_REQUEST, Json(json!({}))).into_response(),
    }
}

/// `GET /apps/{app}/connections`: how many connections are subscribed to a channel.
pub(super) async fn connections(signed: Signed) -> Response {
    Json(json!({ "connections": signed.app.subscribed_connections() })).into_response()
}

/// `POST /apps/{app}/users/{user}/terminate_connections`: closes every connection of a presence
/// member.
pub(super) async fn terminate_user(Path((_, user)): Path<(String, String)>, signed: Signed) -> Response {
    signed.app.terminate_user(&user);

    Json(json!({})).into_response()
}

/// `GET /up`: answers as long as the server runs.
pub(super) async fn health() -> Response {
    Json(json!({ "health": "OK" })).into_response()
}

/// Validation errors for an event's fields, in the shape and wording of a `422` response from
/// Laravel's validator.
#[derive(Default)]
struct Errors(IndexMap<String, Vec<String>>);

impl Errors {
    fn add(&mut self, field: &str, message: impl Into<String>) {
        self.0.entry(field.to_owned()).or_default().push(message.into());
    }

    fn require_string(&mut self, body: &Map<String, Value>, key: &str, field: &str) {
        match body.get(key) {
            Some(Value::String(value)) if !value.is_empty() => {}
            None | Some(Value::Null | Value::String(_)) => {
                self.add(field, format!("The {} field is required.", label(field)));
            }
            Some(_) => self.add(field, format!("The {} field must be a string.", label(field))),
        }
    }

    fn optional_string(&mut self, body: &Map<String, Value>, key: &str, field: &str) {
        if body.get(key).is_some_and(|value| !value.is_string()) {
            self.add(field, format!("The {} field must be a string.", label(field)));
        }
    }

    /// The event's `channels` list, or its single `channel`.
    fn channels(&mut self, body: &Map<String, Value>) -> Vec<String> {
        match (body.get("channels"), body.get("channel")) {
            (Some(Value::Array(channels)), _) => {
                let mut names = Vec::new();
                for (index, channel) in channels.iter().enumerate() {
                    match channel.as_str() {
                        Some(name) => names.push(name.to_owned()),
                        None => self.add(
                            &format!("channels.{index}"),
                            format!("The channels.{index} field must be a string."),
                        ),
                    }
                }

                names
            }
            (Some(_), _) => {
                self.add("channels", "The channels field must be an array.");
                Vec::new()
            }
            (None, Some(Value::String(channel))) => vec![channel.clone()],
            (None, Some(_)) => {
                self.add("channel", "The channel field must be a string.");
                Vec::new()
            }
            (None, None) => {
                self.add(
                    "channels",
                    "The channels field is required when channel is not present.",
                );
                self.add("channel", "The channel field is required when channels is not present.");
                Vec::new()
            }
        }
    }

    fn respond(self) -> Result<(), Refusal> {
        if self.0.is_empty() {
            return Ok(());
        }

        Err(Refusal::Invalid(self.0))
    }
}

/// A field's name as a validation message says it, with spaces for underscores.
fn label(field: &str) -> String {
    field.replace('_', " ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reverb::tests::signed_query;

    #[test]
    fn verifies_the_signature_and_its_timestamp() {
        let body = br#"{"name":"OrderShipped"}"#;
        let query = signed_query("secret", "POST", "/apps/app/events", body, 1_000);

        assert!(verify("secret", "POST", "/apps/app/events", &query, body, 1_000));
        assert!(verify("secret", "POST", "/apps/app/events", &query, body, 1_600));
        assert!(!verify("secret", "POST", "/apps/app/events", &query, body, 1_601));
        assert!(!verify("other", "POST", "/apps/app/events", &query, body, 1_000));
        assert!(!verify("secret", "POST", "/apps/app/events", &query, b"{}", 1_000));
        assert!(!verify("secret", "GET", "/apps/app/events", &query, body, 1_000));
    }
}
