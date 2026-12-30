use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::marker::PhantomData;
use std::sync::LazyLock;
use std::time::{Duration, UNIX_EPOCH};

use axum::body::Bytes;
use axum::http::{HeaderMap, StatusCode};
use futures_util::future::BoxFuture;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::Message;
use super::channel::CLIENT;
use crate::Result;
use crate::crypt::hmac;
use crate::queue::{Attempt, Job, JobOptions};

/// What a [button](super::Button) or menu does when someone uses it.
///
/// An action is a serializable struct with an async `handle` method. Implement it with
/// [`#[slack::action]`](macro@super::action).
///
/// The action's fields are stored inside the message, and Slack sends them back with each click.
/// Keep the fields to IDs, such as an invoice ID, because a button holds at most 2,000 characters
/// and a menu option holds at most 150. Anyone who can see the message can use the button or
/// menu, so check in `handle` that the [user](Interaction::user_id) is allowed to do what the
/// action does.
pub trait Action: Serialize + DeserializeOwned + Send + 'static {
    /// The name that Slack sends back and that the queue stores the action's jobs under.
    ///
    /// The name defaults to the type's path. If you rename it, the buttons and menus in messages
    /// that were already sent stop working.
    const NAME: &'static str;

    /// The queue, retries, and timeout of the job that runs the action.
    #[must_use]
    fn options() -> JobOptions {
        JobOptions::new()
    }

    /// Run the action for this interaction.
    ///
    /// # Errors
    ///
    /// Return any error that keeps the action from finishing. The job retries the action as
    /// [`options`](Self::options) allow.
    fn handle(self, interaction: &Interaction) -> impl Future<Output = Result<()>> + Send;
}

/// A use of a button or menu, with the person who used it and the message it was in.
///
/// An action receives the interaction in `handle`, and may reply through it. Replies go through
/// the interaction's response URL, which accepts up to 5 replies within 30 minutes.
#[derive(Clone, Serialize, Deserialize)]
pub struct Interaction {
    user_id: String,
    team_id: Option<String>,
    channel_id: String,
    message_ts: String,
    response_url: Option<String>,
    selected_user: Option<String>,
    selected_conversation: Option<String>,
}

impl Interaction {
    /// The Slack ID of the user who clicked, as in `U0123ABC`.
    #[must_use]
    pub fn user_id(&self) -> &str {
        &self.user_id
    }

    /// The Slack ID of the user's workspace, as in `T0123ABC`.
    #[must_use]
    pub fn team_id(&self) -> Option<&str> {
        self.team_id.as_deref()
    }

    /// The ID of the channel the message is in, as in `C0123ABC`.
    #[must_use]
    pub fn channel_id(&self) -> &str {
        &self.channel_id
    }

    /// The timestamp, or `ts`, of the message that holds the button or menu.
    ///
    /// Together with [`channel_id`](Self::channel_id), the timestamp identifies the message.
    #[must_use]
    pub fn message_ts(&self) -> &str {
        &self.message_ts
    }

    /// The user picked from a [`UsersSelect`](super::UsersSelect).
    #[must_use]
    pub fn selected_user(&self) -> Option<&str> {
        self.selected_user.as_deref()
    }

    /// The conversation picked from a [`ConversationsSelect`](super::ConversationsSelect).
    #[must_use]
    pub fn selected_conversation(&self) -> Option<&str> {
        self.selected_conversation.as_deref()
    }

    /// Reply with a message that only the user who clicked can see.
    ///
    /// # Errors
    ///
    /// Fails when the message breaks Slack's limits or Slack refuses the reply, such as after
    /// 30 minutes.
    pub async fn reply(&self, message: impl Into<Message>) -> Result<()> {
        let mut reply = message.into().checked()?;
        reply.insert("response_type".into(), "ephemeral".into());
        // Without this, Slack replaces the message holding the button with the reply...
        reply.insert("replace_original".into(), false.into());

        self.respond(reply.into()).await
    }

    /// Replace the message that holds the button or menu with this message.
    ///
    /// # Errors
    ///
    /// Fails when the message breaks Slack's limits or Slack refuses the update.
    pub async fn update(&self, message: impl Into<Message>) -> Result<()> {
        let mut update = message.into().checked()?;
        update.insert("replace_original".into(), true.into());

        self.respond(update.into()).await
    }

    /// Delete the message that holds the button or menu.
    ///
    /// # Errors
    ///
    /// Fails when Slack refuses to delete the message.
    pub async fn delete(&self) -> Result<()> {
        self.respond(json!({ "delete_original": true })).await
    }

    async fn respond(&self, body: Value) -> Result<()> {
        let url = self
            .response_url
            .as_deref()
            .ok_or_else(|| crate::error::fail("this Slack interaction has no response URL to reply to"))?;
        // The URL is a secret, so neither error holds the HTTP client's error, which names it...
        let response = CLIENT
            .post(url)
            .redact_url()
            .json(body)
            .timeout(crate::config().slack.timeout)
            .send()
            .await
            .map_err(|_| crate::error::fail("couldn't send the reply to Slack: no response arrived"))?;
        if !response.successful() {
            return Err(crate::error::fail(format!(
                "Slack refused the reply with HTTP {}: {}",
                response.status().as_u16(),
                response.text()
            )));
        }

        Ok(())
    }
}

impl fmt::Debug for Interaction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Interaction")
            .field("user_id", &self.user_id)
            .field("team_id", &self.team_id)
            .field("channel_id", &self.channel_id)
            .field("message_ts", &self.message_ts)
            .field("selected_user", &self.selected_user)
            .field("selected_conversation", &self.selected_conversation)
            .finish_non_exhaustive()
    }
}

impl Message {
    fn checked(self) -> Result<serde_json::Map<String, Value>> {
        self.check()?;

        Ok(self.to_json())
    }
}

/// Handle Slack's interaction requests.
///
/// Register this handler in your `api` routes, and point your Slack app's **Request URL** at the
/// route:
///
/// ```
/// use laravel::routing::Router;
/// use laravel::slack;
///
/// pub fn routes(route: &mut Router) {
///     route.post("/slack/interactions", slack::interactions);
/// }
/// ```
///
/// The handler checks each request's signature with `SLACK_SIGNING_SECRET` and refuses requests
/// that are more than five minutes old. It dispatches the [`Action`] behind the button or menu as
/// a queued job and answers right away, because Slack waits only three seconds for a response.
///
/// A click that has no action, such as a click on a link button, gets an answer and nothing else.
/// The handler answers the same way when the action is no longer registered or its fields no
/// longer decode, and also logs a warning.
///
/// # Errors
///
/// Returns a `401` for a request that Slack didn't sign and a `400` for a malformed request. It
/// returns a `500` when `SLACK_SIGNING_SECRET` isn't set or the job can't be dispatched.
pub async fn interactions(headers: HeaderMap, body: Bytes) -> Result<StatusCode> {
    let config = crate::config();
    // Anyone can sign with an empty secret, so it counts as no secret...
    let secret = config
        .slack
        .signing_secret
        .as_deref()
        .filter(|secret| !secret.is_empty())
        .ok_or_else(|| crate::error::fail("Slack interactions need a signing secret; set `SLACK_SIGNING_SECRET`"))?;
    verify(secret, &headers, &body)?;

    #[derive(Deserialize)]
    struct Form {
        payload: String,
    }
    let form: Form = serde_urlencoded::from_bytes(&body).map_err(|_| malformed())?;
    let payload: Payload = serde_json::from_str(&form.payload).map_err(|_| malformed())?;

    if let Some(dispatch) = payload.into_dispatch()? {
        dispatch.await?;
    }

    Ok(StatusCode::OK)
}

fn malformed() -> crate::Error {
    crate::abort_with(400, "the Slack interaction payload is malformed")
}

/// Check Slack's `v0` signature over the timestamp and the body.
fn verify(secret: &str, headers: &HeaderMap, body: &[u8]) -> Result<()> {
    let unsigned = || crate::abort_with(401, "the request isn't signed by Slack");
    let header = |name| headers.get(name).and_then(|value| value.to_str().ok());
    let timestamp = header("x-slack-request-timestamp").ok_or_else(unsigned)?;
    let seconds: u64 = timestamp.parse().map_err(|_| unsigned())?;
    let now = crate::clock::system_now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    if now.abs_diff(Duration::from_secs(seconds)) > Duration::from_secs(5 * 60) {
        return Err(crate::abort_with(
            401,
            "the Slack request is more than five minutes old",
        ));
    }
    let signature = header("x-slack-signature")
        .and_then(|signature| signature.strip_prefix("v0="))
        .ok_or_else(unsigned)?;
    let prefix = format!("v0:{timestamp}:");

    hmac::verify(secret.as_bytes(), [prefix.as_bytes(), body], signature)
        .then_some(())
        .ok_or_else(unsigned)
}

/// The parts of a `block_actions` payload that actions use.
#[derive(Deserialize)]
struct Payload {
    #[serde(rename = "type")]
    kind: String,
    user: Id,
    team: Option<Id>,
    container: Option<Container>,
    response_url: Option<String>,
    #[serde(default)]
    actions: Vec<Used>,
}

#[derive(Deserialize)]
struct Id {
    id: String,
    team_id: Option<String>,
}

/// Where the element is: a message, for every element a [`Message`] holds.
#[derive(Deserialize)]
struct Container {
    channel_id: Option<String>,
    message_ts: Option<String>,
}

#[derive(Deserialize)]
struct Used {
    #[serde(rename = "type")]
    kind: String,
    action_id: String,
    value: Option<String>,
    selected_option: Option<Picked>,
    selected_user: Option<String>,
    selected_conversation: Option<String>,
}

#[derive(Deserialize)]
struct Picked {
    value: String,
}

type Dispatch = BoxFuture<'static, Result<()>>;

impl Payload {
    fn into_dispatch(self) -> Result<Option<Dispatch>> {
        if self.kind != "block_actions" {
            return Ok(None);
        }

        let Some(used) = self.actions.into_iter().next() else {
            return Ok(None);
        };
        let Some((name, rest)) = used.action_id.split_once('#') else {
            return Ok(None);
        };
        let Some(registration) = registry().get(name) else {
            tracing::warn!(
                action = name,
                "a Slack interaction names an action that isn't registered"
            );
            return Ok(None);
        };

        let value = match used.kind.as_str() {
            "users_select" | "conversations_select" => Some(rest),
            "static_select" | "overflow" => used.selected_option.as_ref().map(|option| option.value.as_str()),
            _ => used.value.as_deref(),
        };
        let Some(value) = value else {
            return Ok(None);
        };

        let container = self.container.ok_or_else(malformed)?;
        let interaction = Interaction {
            team_id: self.team.map(|team| team.id).or(self.user.team_id),
            user_id: self.user.id,
            channel_id: container.channel_id.ok_or_else(malformed)?,
            message_ts: container.message_ts.ok_or_else(malformed)?,
            response_url: self.response_url,
            selected_user: used.selected_user,
            selected_conversation: used.selected_conversation,
        };

        Ok((registration.dispatch)(value, interaction))
    }
}

/// An action's name with its JSON, as a button or menu carries it.
#[derive(Debug, Clone)]
pub(super) struct Encoded {
    pub(super) name: &'static str,
    json: Result<String, String>,
}

impl Encoded {
    #[expect(
        clippy::needless_pass_by_value,
        reason = "buttons and menus take their actions by value, as they're written inline"
    )]
    pub(super) fn new<A: Action>(action: A) -> Self {
        Self {
            name: A::NAME,
            json: serde_json::to_string(&action).map_err(|error| error.to_string()),
        }
    }

    pub(super) fn json(&self) -> &str {
        self.json.as_deref().unwrap_or_default()
    }

    pub(super) fn error(&self) -> Option<&str> {
        self.json.as_ref().err().map(String::as_str)
    }

    /// An action ID that names the action and differs between elements in one block, which
    /// Slack requires, as an FNV-1a hash of the element's kind and what it carries.
    pub(super) fn id(name: &str, kind: &str, carried: &str) -> String {
        let hash = kind
            .bytes()
            .chain([0])
            .chain(carried.bytes())
            .fold(0x811c_9dc5_u32, |hash, byte| {
                (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193)
            });

        format!("{name}#{hash:08x}")
    }
}

/// The queued job that runs an action.
#[doc(hidden)]
#[derive(Debug, Serialize, Deserialize)]
#[serde(bound = "")]
pub struct __Handle<A> {
    payload: String,
    #[serde(skip)]
    action: PhantomData<fn() -> A>,
}

crate::queue::__queueable::serde_queueable!(__Handle<A>, A: Action);

impl<A: Action> Job for __Handle<A> {
    const NAME: &'static str = A::NAME;

    fn options() -> JobOptions {
        A::options()
    }

    async fn handle(self, _: &Attempt) -> Result<()> {
        let (action, interaction): (A, Interaction) = crate::crypt::decrypt(&self.payload)?;

        action.handle(&interaction).await
    }
}

#[doc(hidden)]
#[derive(Debug)]
pub struct __Registration {
    name: &'static str,
    dispatch: fn(&str, Interaction) -> Option<Dispatch>,
}

impl __Registration {
    #[must_use]
    pub const fn new<A: Action>() -> Self {
        Self {
            name: A::NAME,
            dispatch: dispatch::<A>,
        }
    }
}

inventory::collect!(__Registration);

fn dispatch<A: Action>(value: &str, interaction: Interaction) -> Option<Dispatch> {
    let action: A = match serde_json::from_str(value) {
        Ok(action) => action,
        Err(error) => {
            crate::foundation::telemetry::logging(&error, || {
                tracing::warn!(
                    action = A::NAME,
                    %error,
                    "a Slack interaction's action couldn't be decoded; did its fields change after the message was sent?"
                )
            });
            return None;
        }
    };

    Some(Box::pin(async move {
        let job = __Handle::<A> {
            payload: crate::crypt::encrypt((&action, &interaction))?,
            action: PhantomData,
        };

        crate::queue::dispatch(job).await.map(drop)
    }))
}

fn registry() -> &'static HashMap<&'static str, &'static __Registration> {
    static REGISTRY: LazyLock<HashMap<&'static str, &'static __Registration>> = LazyLock::new(|| {
        inventory::iter::<__Registration>
            .into_iter()
            .map(|registration| (registration.name, registration))
            .collect()
    });

    &REGISTRY
}
