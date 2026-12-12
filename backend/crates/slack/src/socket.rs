//! Slack's Socket Mode: one outbound WebSocket, opened with the app-level token, over which Slack delivers what people
//! do with the app (shortcuts, buttons, subscribed events), so the service needs no public address and polls nothing.

use crate::app::{FORM, send};
use crate::client::{CALL_TIMEOUT, read_answer};
use erris::prelude::*;
use futures_util::{SinkExt, StreamExt};
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, HeaderValue};
use serde::Deserialize;
use serde_json::Value;
use std::collections::BTreeMap;
use std::result::Result as StdResult;
use std::time::Duration;
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::{self, Message};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

/// What a person did in Slack, as Socket Mode delivered it. No message text other than `MessageShortcut::text` is kept.
///
/// `Debug` leaves out every `response_url` (whoever holds one can write to the person for half an hour), every
/// `trigger_id`, the message's text and what was typed into a window (it prints counts instead), so an item can be
/// logged as it is.
#[derive(Clone, PartialEq, Eq)]
pub enum Incoming {
    /// A message shortcut (the message's "More actions" menu). `response_url` answers the person privately.
    MessageShortcut {
        callback_id: String,
        user_id: String,
        team_id: String,
        channel_id: String,
        message_ts: String,
        text: String,
        response_url: String,
    },
    /// A global shortcut: no message, no channel, no response_url.
    GlobalShortcut { callback_id: String, user_id: String, team_id: String },
    /// A button of a message the app sent or of its Home tab.
    Button {
        action_id: String,
        value: String,
        user_id: String,
        team_id: String,
        response_url: Option<String>,
        /// The click's `trigger_id`: [`crate::App::open_modal`] takes it for three seconds.
        trigger_id: Option<String>,
        /// The click was on the Home tab (`container.type == "view"`, or a `view` of type `home` in the payload). Such
        /// a click carries no `response_url`.
        on_home: bool,
    },
    /// The person saved a message (the event `star_added` with an item of type `message`), in the workspace
    /// `team_id`.
    StarAdded { user_id: String, team_id: String, channel_id: String, message_ts: String },
    /// The person opened the app's Home tab (the event `app_home_opened` with `tab == "home"`; the `messages` tab is
    /// [`Incoming::Other`]), in the workspace `team_id`.
    HomeOpened { user_id: String, team_id: String },
    /// A window was submitted (an `interactive` payload of type `view_submission`). Slack keeps it waiting until
    /// [`Socket::answer_view`] acknowledges `envelope_id`, within three seconds: [`Socket::next`] does not.
    ViewSubmitted {
        /// The window's `view.callback_id`.
        callback_id: String,
        user_id: String,
        team_id: String,
        /// The window's `view.private_metadata`, empty when absent.
        private_metadata: String,
        /// Every plain text input's value by `block_id`, then `action_id`; nothing typed is an empty string. Inputs of
        /// other kinds are left out.
        values: BTreeMap<String, BTreeMap<String, String>>,
        /// The id of the Socket Mode envelope, for [`Socket::answer_view`].
        envelope_id: String,
    },
    /// Anything else, acknowledged and named for the log (`events_api:reaction_added`, `interactive:view_closed`,
    /// …). A frame that is no JSON is `unreadable frame`.
    Other { kind: String },
}

impl std::fmt::Debug for Incoming {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MessageShortcut { callback_id, user_id, team_id, channel_id, message_ts, text, response_url: _ } => {
                f.debug_struct("MessageShortcut")
                    .field("callback_id", callback_id)
                    .field("user_id", user_id)
                    .field("team_id", team_id)
                    .field("channel_id", channel_id)
                    .field("message_ts", message_ts)
                    .field("text_chars", &text.chars().count())
                    .finish_non_exhaustive()
            }
            Self::GlobalShortcut { callback_id, user_id, team_id } => {
                f.debug_struct("GlobalShortcut")
                    .field("callback_id", callback_id)
                    .field("user_id", user_id)
                    .field("team_id", team_id)
                    .finish()
            }
            Self::Button { action_id, value, user_id, team_id, response_url, trigger_id, on_home } => {
                f.debug_struct("Button")
                    .field("action_id", action_id)
                    .field("value", value)
                    .field("user_id", user_id)
                    .field("team_id", team_id)
                    .field("response_url", &response_url.as_ref().map(|_| "…"))
                    .field("trigger_id", &trigger_id.as_ref().map(|_| "…"))
                    .field("on_home", on_home)
                    .finish()
            }
            Self::StarAdded { user_id, team_id, channel_id, message_ts } => {
                f.debug_struct("StarAdded")
                    .field("user_id", user_id)
                    .field("team_id", team_id)
                    .field("channel_id", channel_id)
                    .field("message_ts", message_ts)
                    .finish()
            }
            Self::HomeOpened { user_id, team_id } => {
                f.debug_struct("HomeOpened").field("user_id", user_id).field("team_id", team_id).finish()
            }
            Self::ViewSubmitted { callback_id, user_id, team_id, private_metadata, values, envelope_id } => {
                let value_count: usize = values.values().map(BTreeMap::len).sum();
                f.debug_struct("ViewSubmitted")
                    .field("callback_id", callback_id)
                    .field("user_id", user_id)
                    .field("team_id", team_id)
                    .field("private_metadata_chars", &private_metadata.chars().count())
                    .field("value_count", &value_count)
                    .field("envelope_id", envelope_id)
                    .finish_non_exhaustive()
            }
            Self::Other { kind } => f.debug_struct("Other").field("kind", kind).finish(),
        }
    }
}

/// How long a connection may stay silent, pings included, before it counts as gone. Slack pings an open connection
/// every few seconds, so this much silence is a half-open connection, which would otherwise look alive for good.
const IDLE_LIMIT: Duration = Duration::from_secs(120);

/// An open Socket Mode connection. `Debug` names nothing: the address it was opened at carries a ticket.
pub struct Socket {
    stream: WebSocketStream<MaybeTlsStream<TcpStream>>,
    /// Silence after which [`Socket::next`] gives the connection up.
    idle_limit: Duration,
}

impl std::fmt::Debug for Socket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Socket").finish_non_exhaustive()
    }
}

impl Socket {
    /// Asks `apps.connections.open` (POST `{api_base}/apps.connections.open`, `Authorization: Bearer <app token
    /// xapp-…>`) for an address and connects to it. `api_base` tolerates a trailing slash. Each of the two steps may
    /// take 20 s.
    ///
    /// Slack's refusal is an error naming the method and its code; neither the token nor the address Slack handed
    /// over appears in any error.
    pub async fn connect(api_base: &str, app_token: &str) -> erris::Result<Self> {
        const METHOD: &str = "apps.connections.open";
        let mut authorization = HeaderValue::from_str(&format!("Bearer {app_token}"))
            .wrap_report("the Slack app-level token cannot travel in an HTTP header")?;
        authorization.set_sensitive(true);
        // The Web API does not redirect; a hop followed would carry the token to wherever it points.
        let http = reqwest::Client::builder()
            .timeout(CALL_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .wrap_report("building the Slack Socket Mode HTTP client")?;
        let url = format!("{}/{METHOD}", api_base.trim_end_matches('/'));
        let request = http.post(url).header(AUTHORIZATION, authorization).header(CONTENT_TYPE, FORM);
        let body = send(METHOD, request).await?;
        let answer: OpenAnswer = read_answer(METHOD, &body)?;
        let websocket = answer.url.starts_with("wss://") || answer.url.starts_with("ws://");
        if !websocket {
            return Err(erris::report!("{METHOD} handed over an address that is no WebSocket address"));
        }
        let connecting =
            tokio::time::timeout(CALL_TIMEOUT, tokio_tungstenite::connect_async(answer.url.as_str())).await;
        let connected = connecting.wrap_report("opening the Socket Mode connection timed out")?;
        let (stream, _response) = connected.wrap_report("opening the Socket Mode connection")?;
        Ok(Self { stream, idle_limit: IDLE_LIMIT })
    }

    /// The silence after which [`Socket::next`] gives the connection up, in place of 120 s, so a test need not wait.
    #[cfg(test)]
    pub(crate) fn set_idle_limit(&mut self, limit: Duration) {
        self.idle_limit = limit;
    }

    /// The next thing a person did. Every envelope that carries an `envelope_id` is acknowledged before this returns
    /// it, whatever its type, so Slack never retries it and the person never sees a timeout; the one exception is
    /// [`Incoming::ViewSubmitted`], which the caller answers with [`Socket::answer_view`]. `Ok(None)`: Slack closed
    /// the socket or asked to reconnect, or nothing at all (not even a ping) arrived for 120 s — the caller connects
    /// again. `hello` and pings are handled inside.
    ///
    /// A payload this build cannot read is [`Incoming::Other`], never an error: one odd payload must not take the
    /// socket down. An error is the connection itself failing.
    pub async fn next(&mut self) -> erris::Result<Option<Incoming>> {
        while let Some(read) = self.read().await {
            let message = match read {
                StdResult::Err(tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed) => {
                    return Ok(None);
                }
                read => read.wrap_report("reading the Socket Mode connection")?,
            };
            let frame = match message {
                Message::Text(text) => read_frame(text.as_str()),
                Message::Binary(_) => Frame::Item { acknowledge: None, incoming: other("binary frame") },
                Message::Close(_) => Frame::Closed,
                Message::Ping(_) | Message::Pong(_) | Message::Frame(_) => Frame::Skip,
            };
            match frame {
                Frame::Skip => {}
                Frame::Closed => return Ok(None),
                Frame::Item { acknowledge, incoming } => {
                    if let Some(envelope_id) = acknowledge {
                        self.acknowledge(&envelope_id).await?;
                    }
                    return Ok(Some(incoming));
                }
            }
        }
        Ok(None)
    }

    /// Acknowledges a submitted window, the `envelope_id` of [`Incoming::ViewSubmitted`]: with no `errors` the window
    /// closes; with errors (a message by input `block_id`) it stays open and shows each under its input. Slack waits
    /// three seconds for this. An error is the connection failing.
    pub async fn answer_view(&mut self, envelope_id: &str, errors: &BTreeMap<String, String>) -> erris::Result<()> {
        let answer = if errors.is_empty() {
            serde_json::json!({ "envelope_id": envelope_id })
        } else {
            serde_json::json!({
                "envelope_id": envelope_id,
                "payload": { "response_action": "errors", "errors": errors },
            })
        };
        let sent = self.stream.send(Message::text(answer.to_string())).await;
        sent.wrap_report("answering a submitted window over Socket Mode")
    }

    /// The next frame, or `None` when the stream ended or stayed silent past the idle limit.
    async fn read(&mut self) -> Option<StdResult<Message, tungstenite::Error>> {
        let waited = tokio::time::timeout(self.idle_limit, self.stream.next()).await;
        let Some(read) = waited.ok() else {
            let seconds = self.idle_limit.as_secs();
            tracing::info!(seconds, "Socket Mode stayed silent, pings included; giving the connection up");
            return None;
        };
        read
    }

    async fn acknowledge(&mut self, envelope_id: &str) -> erris::Result<()> {
        let ack = serde_json::json!({ "envelope_id": envelope_id }).to_string();
        let sent = self.stream.send(Message::text(ack)).await;
        sent.wrap_report("acknowledging a Socket Mode envelope")
    }
}

/// What one text frame asks of the reader.
enum Frame {
    /// `hello`: nothing to hand on.
    Skip,
    /// `disconnect`: Slack wants a new connection.
    Closed,
    /// Something to hand on, after acknowledging the envelope `acknowledge` names, if any.
    Item { acknowledge: Option<String>, incoming: Incoming },
}

/// Reads one text frame. Every member is looked up loosely, so an envelope id is found and acknowledged even when
/// the rest of the frame is not what this build expects. A submitted window is read only with its envelope id, and
/// left for [`Socket::answer_view`] to acknowledge.
fn read_frame(text: &str) -> Frame {
    let parsed: StdResult<Value, _> = serde_json::from_str(text);
    let StdResult::Ok(frame) = parsed else {
        return Frame::Item { acknowledge: None, incoming: other("unreadable frame") };
    };
    let envelope_id = frame.get("envelope_id").and_then(Value::as_str).map(str::to_owned);
    let kind = frame.get("type").and_then(Value::as_str);
    let payload = frame.get("payload").unwrap_or(&Value::Null);
    let incoming = match kind {
        Some("hello") if envelope_id.is_none() => return Frame::Skip,
        Some("disconnect") if envelope_id.is_none() => {
            let reason = frame.get("reason").and_then(Value::as_str).unwrap_or("none given");
            tracing::debug!(reason, "Slack asked to reconnect the Socket Mode connection");
            return Frame::Closed;
        }
        Some("interactive") => interactive(payload, envelope_id.as_deref()),
        Some("events_api") => event(payload),
        Some(kind) => other(kind),
        None => other("unreadable frame"),
    };
    let acknowledge = match incoming {
        Incoming::ViewSubmitted { .. } => None,
        _ => envelope_id,
    };
    Frame::Item { acknowledge, incoming }
}

fn other(kind: &str) -> Incoming {
    Incoming::Other { kind: kind.to_owned() }
}

/// An `interactive` payload: a shortcut, a button or a submitted window, anything else by its `type`. A submitted
/// window without `envelope_id` cannot be answered and is not read.
fn interactive(payload: &Value, envelope_id: Option<&str>) -> Incoming {
    let kind = payload.get("type").and_then(Value::as_str);
    let read = match (kind, envelope_id) {
        (Some("message_action"), _) => {
            MessageActionWire::deserialize(payload).ok().and_then(MessageActionWire::into_incoming)
        }
        (Some("shortcut"), _) => ShortcutWire::deserialize(payload).ok().map(ShortcutWire::into_incoming),
        (Some("block_actions"), _) => {
            BlockActionsWire::deserialize(payload).ok().and_then(BlockActionsWire::into_incoming)
        }
        (Some("view_submission"), Some(envelope_id)) => {
            ViewSubmissionWire::deserialize(payload).ok().map(|submission| submission.into_incoming(envelope_id))
        }
        _ => None,
    };
    read.unwrap_or_else(|| {
        match kind {
            Some(kind) => other(&format!("interactive:{kind}")),
            None => other("interactive"),
        }
    })
}

/// An `events_api` payload: a saved message or the Home tab opened, anything else by the event's `type`. The
/// workspace is the payload's `team_id`; an event without one is not read.
fn event(payload: &Value) -> Incoming {
    let event = payload.get("event").unwrap_or(&Value::Null);
    let kind = event.get("type").and_then(Value::as_str);
    let team_id = payload.get("team_id").and_then(Value::as_str);
    let read = match (kind, team_id) {
        (Some("star_added"), Some(team_id)) => {
            StarAddedWire::deserialize(event).ok().and_then(|star| star.into_incoming(team_id))
        }
        (Some("app_home_opened"), Some(team_id)) => {
            HomeOpenedWire::deserialize(event).ok().and_then(|opened| opened.into_incoming(team_id))
        }
        _ => None,
    };
    read.unwrap_or_else(|| {
        match kind {
            Some(kind) => other(&format!("events_api:{kind}")),
            None => other("events_api"),
        }
    })
}

/// The answer of `apps.connections.open`.
#[derive(Deserialize)]
struct OpenAnswer {
    url: String,
}

#[derive(Deserialize)]
struct IdWire {
    id: String,
}

#[derive(Deserialize)]
struct MessageActionWire {
    callback_id: String,
    response_url: String,
    user: IdWire,
    team: IdWire,
    channel: IdWire,
    #[serde(default)]
    message: Option<MessageWire>,
    #[serde(default)]
    message_ts: Option<String>,
}

#[derive(Deserialize)]
struct MessageWire {
    #[serde(default)]
    ts: Option<String>,
    #[serde(default)]
    text: Option<String>,
}

impl MessageActionWire {
    /// `None` without the message's timestamp, in `message.ts` or at the top.
    fn into_incoming(self) -> Option<Incoming> {
        let Self { callback_id, response_url, user, team, channel, message, message_ts } = self;
        let (ts, text) = match message {
            Some(MessageWire { ts, text }) => (ts, text),
            None => (None, None),
        };
        let message_ts = ts.or(message_ts)?;
        Some(Incoming::MessageShortcut {
            callback_id,
            user_id: user.id,
            team_id: team.id,
            channel_id: channel.id,
            message_ts,
            text: text.unwrap_or_default(),
            response_url,
        })
    }
}

#[derive(Deserialize)]
struct ShortcutWire {
    callback_id: String,
    user: IdWire,
    team: IdWire,
}

impl ShortcutWire {
    fn into_incoming(self) -> Incoming {
        Incoming::GlobalShortcut { callback_id: self.callback_id, user_id: self.user.id, team_id: self.team.id }
    }
}

#[derive(Deserialize)]
struct BlockActionsWire {
    user: IdWire,
    team: IdWire,
    #[serde(default)]
    response_url: Option<String>,
    #[serde(default)]
    trigger_id: Option<String>,
    #[serde(default)]
    container: Option<KindWire>,
    #[serde(default)]
    view: Option<KindWire>,
    #[serde(default)]
    actions: Vec<ActionWire>,
}

/// Any object read only for its `type`.
#[derive(Deserialize)]
struct KindWire {
    #[serde(rename = "type", default)]
    kind: Option<String>,
}

impl KindWire {
    fn is(wire: Option<&Self>, kind: &str) -> bool {
        wire.and_then(|wire| wire.kind.as_deref()) == Some(kind)
    }
}

#[derive(Deserialize)]
struct ActionWire {
    action_id: String,
    #[serde(default)]
    value: Option<String>,
}

impl BlockActionsWire {
    /// The first action; `None` without any.
    fn into_incoming(self) -> Option<Incoming> {
        let Self { user, team, response_url, trigger_id, container, view, actions } = self;
        let on_home = KindWire::is(container.as_ref(), "view") || KindWire::is(view.as_ref(), "home");
        let action = actions.into_iter().next()?;
        Some(Incoming::Button {
            action_id: action.action_id,
            value: action.value.unwrap_or_default(),
            user_id: user.id,
            team_id: team.id,
            response_url,
            trigger_id,
            on_home,
        })
    }
}

#[derive(Deserialize)]
struct ViewSubmissionWire {
    user: IdWire,
    team: IdWire,
    view: SubmittedViewWire,
}

#[derive(Deserialize)]
struct SubmittedViewWire {
    callback_id: String,
    #[serde(default)]
    private_metadata: Option<String>,
    #[serde(default)]
    state: Option<ViewStateWire>,
}

#[derive(Deserialize)]
struct ViewStateWire {
    /// Each input by `block_id`, then `action_id`, read loosely: one input of a kind this build does not read must not
    /// lose the others.
    #[serde(default)]
    values: BTreeMap<String, BTreeMap<String, Value>>,
}

impl ViewSubmissionWire {
    fn into_incoming(self, envelope_id: &str) -> Incoming {
        let Self { user, team, view } = self;
        let SubmittedViewWire { callback_id, private_metadata, state } = view;
        let blocks = state.map(|state| state.values).unwrap_or_default();
        let values = blocks
            .into_iter()
            .map(|(block_id, inputs)| {
                let typed: BTreeMap<String, String> = inputs
                    .into_iter()
                    .filter_map(|(action_id, input)| plain_text(&input).map(|value| (action_id, value)))
                    .collect();
                (block_id, typed)
            })
            .filter(|(_, typed)| !typed.is_empty())
            .collect();
        Incoming::ViewSubmitted {
            callback_id,
            user_id: user.id,
            team_id: team.id,
            private_metadata: private_metadata.unwrap_or_default(),
            values,
            envelope_id: envelope_id.to_owned(),
        }
    }
}

/// The value of a plain text input, empty when nothing was typed (Slack sends `null`); `None` for any other input.
fn plain_text(input: &Value) -> Option<String> {
    let kind = input.get("type").and_then(Value::as_str);
    if kind != Some("plain_text_input") {
        return None;
    }
    Some(input.get("value").and_then(Value::as_str).unwrap_or_default().to_owned())
}

#[derive(Deserialize)]
struct HomeOpenedWire {
    user: String,
    #[serde(default)]
    tab: Option<String>,
}

impl HomeOpenedWire {
    /// `None` for any tab but `home`.
    fn into_incoming(self, team_id: &str) -> Option<Incoming> {
        let Self { user, tab } = self;
        if tab.as_deref() != Some("home") {
            return None;
        }
        Some(Incoming::HomeOpened { user_id: user, team_id: team_id.to_owned() })
    }
}

#[derive(Deserialize)]
struct StarAddedWire {
    user: String,
    item: StarItemWire,
}

#[derive(Deserialize)]
struct StarItemWire {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    channel: Option<String>,
    #[serde(default)]
    message: Option<StarMessageWire>,
}

#[derive(Deserialize)]
struct StarMessageWire {
    ts: String,
}

impl StarAddedWire {
    /// `None` for an item that is not a message, or a message without its channel or timestamp.
    fn into_incoming(self, team_id: &str) -> Option<Incoming> {
        let Self { user, item } = self;
        if item.kind != "message" {
            return None;
        }
        Some(Incoming::StarAdded {
            user_id: user,
            team_id: team_id.to_owned(),
            channel_id: item.channel?,
            message_ts: item.message?.ts,
        })
    }
}
