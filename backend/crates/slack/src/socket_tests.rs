//! Tests of [`crate::Socket`] against a loopback stand-in for `apps.connections.open` and a WebSocket server the test
//! drives frame by frame, reading back what the client sends.

use crate::{Incoming, Socket};
use axum::Router;
use axum::extract::State;
use axum::http::{HeaderMap, Method, Uri};
use erris::be;
use erris::prelude::*;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;

const APP_TOKEN: &str = "xapp-1-secret-app-token";
const TICKET: &str = "secret-ticket-0123";
/// How long the test waits for a frame the client should already have sent.
const WAIT: Duration = Duration::from_secs(5);

/// One request the `apps.connections.open` stand-in received.
#[derive(Debug, Clone)]
struct Seen {
    method: Method,
    uri: String,
    authorization: Option<String>,
}

type Log = Arc<Mutex<Vec<Seen>>>;

#[derive(Clone)]
struct Stand {
    answer: Value,
    log: Log,
}

async fn handle(State(stand): State<Stand>, method: Method, uri: Uri, headers: HeaderMap) -> String {
    let authorization = headers.get("authorization").and_then(|value| value.to_str().ok()).map(str::to_owned);
    stand.log.lock().unwrap_or_else(PoisonError::into_inner).push(Seen { method, uri: uri.to_string(), authorization });
    stand.answer.to_string()
}

/// Serves `answer` to every request on a loopback port: the API base (with a trailing slash, which the client must
/// tolerate) and the log of what the stand-in will have seen.
async fn open_stand_in(answer: Value) -> erris::Result<(String, Log)> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}/api/", listener.local_addr()?);
    let log: Log = Arc::default();
    let app = Router::new().fallback(handle).with_state(Stand { answer, log: Arc::clone(&log) });
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    Ok((base, log))
}

fn requests(log: &Log) -> Vec<Seen> {
    log.lock().unwrap_or_else(PoisonError::into_inner).clone()
}

type Server = WebSocketStream<TcpStream>;

async fn accept(listener: &TcpListener) -> erris::Result<Server> {
    let (stream, _) = listener.accept().await?;
    Ok(tokio_tungstenite::accept_async(stream).await?)
}

/// A client connected through `apps.connections.open` to a WebSocket server the test holds, and the stand-in's log.
async fn connected() -> erris::Result<(Socket, Server, Log)> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("ws://{}/link/?ticket={TICKET}&app_id=A1", listener.local_addr()?);
    let (base, log) = open_stand_in(json!({ "ok": true, "url": url })).await?;
    let (socket, server) = tokio::join!(Socket::connect(&base, APP_TOKEN), accept(&listener));
    Ok((socket?, server?, log))
}

async fn send(server: &mut Server, frame: &Value) -> erris::Result<()> {
    server.send(Message::text(frame.to_string())).await?;
    Ok(())
}

fn envelope(id: &str, kind: &str, payload: &Value) -> Value {
    json!({ "envelope_id": id, "type": kind, "payload": payload, "accepts_response_payload": false })
}

fn hello() -> Value {
    json!({ "type": "hello", "num_connections": 1, "connection_info": { "app_id": "A1" }, "debug_info": {} })
}

/// The next frame the client sent, waiting at most [`WAIT`]: none by then fails the test.
async fn received(server: &mut Server) -> erris::Result<Message> {
    let read = tokio::time::timeout(WAIT, server.next()).await?;
    let message = be::some!(read, "the client closed the connection")?;
    Ok(message?)
}

/// The next frame the client sent, read as JSON text.
async fn received_json(server: &mut Server) -> erris::Result<Value> {
    let message = received(server).await?;
    let Message::Text(text) = message else {
        return Err(erris::report!("the client sent {message:?}, not a text frame"));
    };
    Ok(serde_json::from_str(text.as_str())?)
}

fn other(kind: &str) -> Incoming {
    Incoming::Other { kind: kind.to_owned() }
}

/// Sends `hello`, then the envelope `env-1` of `kind` with `payload`; what `next` hands back, once the envelope's
/// acknowledgement has arrived without another call of `next`.
async fn deliver(kind: &str, payload: &Value) -> erris::Result<Incoming> {
    let (mut socket, mut server, _) = connected().await?;
    send(&mut server, &hello()).await?;
    send(&mut server, &envelope("env-1", kind, payload)).await?;
    let incoming = be::some!(socket.next().await?)?;
    be::eq!(received_json(&mut server).await?, json!({ "envelope_id": "env-1" }))?;
    Ok(incoming)
}

/// Fails when any form of `failed` (its text, its debug chain, its full debug) holds one of `secrets`.
fn keeps_out(failed: &erris::Report, secrets: &[&str]) -> erris::Result<()> {
    for text in [failed.to_string(), format!("{failed:?}"), format!("{failed:#?}")] {
        for secret in secrets {
            be::sure!(!text.contains(secret), "an error carries {secret:?}: {text}")?;
        }
    }
    Ok(())
}

/// Connecting POSTs `apps.connections.open` with the app token as bearer and opens the address Slack handed over;
/// Slack's refusal names the method and the code; an address that is no WebSocket, or one nobody answers, is an
/// error; no error and no `Debug` carries the token or the ticket. Mutations: the token not sent or not as `Bearer`,
/// a GET, the trailing slash of the base kept, `ok: false` read as an address, the code dropped, an `https` address
/// dialled, the address or the token in an error or in `Debug`.
#[tokio::test]
async fn connect_opens_the_address_slack_hands_over() -> erris::Result<()> {
    let (socket, _server, log) = connected().await?;
    let seen = requests(&log);
    be::len!(seen, 1)?;
    let first = be::some!(seen.first())?;
    be::eq!(first.method.clone(), Method::POST)?;
    be::eq!(first.uri.as_str(), "/api/apps.connections.open")?;
    be::eq!(first.authorization.clone(), Some(format!("Bearer {APP_TOKEN}")))?;
    let printed = format!("{socket:?}{socket:#?}");
    for secret in [APP_TOKEN, TICKET] {
        be::sure!(!printed.contains(secret), "the socket's Debug carries {secret:?}: {printed}")?;
    }

    let (base, _) = open_stand_in(json!({ "ok": false, "error": "invalid_auth" })).await?;
    let refused = be::err!(Socket::connect(&base, APP_TOKEN).await)?;
    be::contains!(refused.to_string(), "apps.connections.open answered invalid_auth")?;
    be::sure!(crate::dead_token(&refused), "invalid_auth is no dead token: {refused:?}")?;

    let (base, _) =
        open_stand_in(json!({ "ok": true, "url": format!("https://slack.example/?ticket={TICKET}") })).await?;
    let not_websocket = be::err!(Socket::connect(&base, APP_TOKEN).await)?;
    be::contains!(not_websocket.to_string(), "apps.connections.open")?;

    let closed = TcpListener::bind("127.0.0.1:0").await?;
    let unanswered = format!("ws://{}/link/?ticket={TICKET}", closed.local_addr()?);
    drop(closed);
    let (base, _) = open_stand_in(json!({ "ok": true, "url": unanswered })).await?;
    let unreachable = be::err!(Socket::connect(&base, APP_TOKEN).await)?;

    for failed in [&refused, &not_websocket, &unreachable] {
        keeps_out(failed, &[APP_TOKEN, TICKET])?;
    }
    Ok(())
}

/// A message shortcut maps every member, `message.ts` before the top-level `message_ts`; the envelope is
/// acknowledged with its id before `next` returns and `hello` is passed by; `Debug` leaves out the `response_url`
/// and the text. Mutations: a member read from the wrong key, the top-level `message_ts` preferred, `hello` handed
/// on, the acknowledgement sent on the following `next` or not at all, the `response_url` or the text in `Debug`.
#[tokio::test]
async fn a_message_shortcut_is_read_whole() -> erris::Result<()> {
    let payload = json!({
        "type": "message_action", "callback_id": "make_task", "trigger_id": "13345224609.738474920.8088930838d88f008e0",
        "response_url": "https://hooks.slack.com/app/T1/B1/secret-hook",
        "user": { "id": "U1", "name": "ann" }, "team": { "id": "T1", "domain": "acme" },
        "channel": { "id": "C1", "name": "general" },
        "message": { "type": "message", "user": "U2", "ts": "1700000000.000100", "text": "Ship the *release*" },
        "message_ts": "1700000000.000999"
    });
    let incoming = deliver("interactive", &payload).await?;
    let want = Incoming::MessageShortcut {
        callback_id: "make_task".into(),
        user_id: "U1".into(),
        team_id: "T1".into(),
        channel_id: "C1".into(),
        message_ts: "1700000000.000100".into(),
        text: "Ship the *release*".into(),
        response_url: "https://hooks.slack.com/app/T1/B1/secret-hook".into(),
    };
    be::eq!(incoming.clone(), want)?;
    let printed = format!("{incoming:?}{incoming:#?}");
    for secret in ["secret-hook", "release"] {
        be::sure!(!printed.contains(secret), "Debug of a shortcut carries {secret:?}: {printed}")?;
    }

    // Without `message.ts` the top-level timestamp is taken; without the text it is empty.
    let bare = json!({
        "type": "message_action", "callback_id": "make_task", "response_url": "https://hooks.slack.com/app/T1/B1/x",
        "user": { "id": "U1" }, "team": { "id": "T1" }, "channel": { "id": "C1" },
        "message": { "type": "message" }, "message_ts": "1700000000.000999"
    });
    let incoming = deliver("interactive", &bare).await?;
    let Incoming::MessageShortcut { message_ts, text, .. } = incoming else {
        return Err(erris::report!("a shortcut without message.ts read as {incoming:?}"));
    };
    be::eq!(message_ts.as_str(), "1700000000.000999")?;
    be::eq!(text.as_str(), "")?;
    Ok(())
}

/// A global shortcut maps its callback, user and team. Mutations: a member read from the wrong key, the shortcut
/// read as `Other`.
#[tokio::test]
async fn a_global_shortcut_is_read() -> erris::Result<()> {
    let payload = json!({
        "type": "shortcut", "callback_id": "open_inbox", "trigger_id": "944799105734.773906753841.38b5894552",
        "user": { "id": "U1", "username": "ann" }, "team": { "id": "T1", "domain": "acme" }
    });
    let incoming = deliver("interactive", &payload).await?;
    be::eq!(
        incoming,
        Incoming::GlobalShortcut { callback_id: "open_inbox".into(), user_id: "U1".into(), team_id: "T1".into() }
    )?;
    Ok(())
}

/// A message's button maps its first action, the `response_url` and the `trigger_id`, and is not on the Home tab; a
/// missing `value`, `response_url` or `trigger_id` is empty or `None`. Mutations: the last action taken, `value` or
/// `action_id` from the wrong key, a missing `value` made an `Other`, the `response_url` or `trigger_id` dropped, a
/// message's container read as the Home tab, the `response_url` or `trigger_id` in `Debug`.
#[tokio::test]
async fn a_button_is_read_from_its_first_action() -> erris::Result<()> {
    let payload = json!({
        "type": "block_actions", "user": { "id": "U1" }, "team": { "id": "T1" },
        "trigger_id": "1.2.secret-trigger",
        "container": { "type": "message", "message_ts": "1700000000.000100", "channel_id": "D1" },
        "response_url": "https://hooks.slack.com/actions/T1/1/secret-hook",
        "actions": [
            { "action_id": "complete", "value": "task-7", "type": "button", "block_id": "b1" },
            { "action_id": "later", "value": "task-8", "type": "button" }
        ]
    });
    let incoming = deliver("interactive", &payload).await?;
    let want = Incoming::Button {
        action_id: "complete".into(),
        value: "task-7".into(),
        user_id: "U1".into(),
        team_id: "T1".into(),
        response_url: Some("https://hooks.slack.com/actions/T1/1/secret-hook".into()),
        trigger_id: Some("1.2.secret-trigger".into()),
        on_home: false,
    };
    be::eq!(incoming.clone(), want)?;
    let printed = format!("{incoming:?}");
    for secret in ["secret-hook", "secret-trigger"] {
        be::sure!(!printed.contains(secret), "Debug of a button carries {secret:?}: {printed}")?;
    }

    let bare = json!({
        "type": "block_actions", "user": { "id": "U1" }, "team": { "id": "T1" },
        "actions": [{ "action_id": "open", "type": "button" }]
    });
    let want = Incoming::Button {
        action_id: "open".into(),
        value: String::new(),
        user_id: "U1".into(),
        team_id: "T1".into(),
        response_url: None,
        trigger_id: None,
        on_home: false,
    };
    be::eq!(deliver("interactive", &bare).await?, want)?;
    Ok(())
}

/// A click on the Home tab reads as a button with its `trigger_id`, `on_home` and no `response_url`, whether Slack
/// marks it by the container of type `view` or by a `view` of type `home`. Mutations: `on_home` fixed or read from
/// only one of the two marks, the `trigger_id` dropped.
#[tokio::test]
async fn a_home_tab_button_carries_its_trigger() -> erris::Result<()> {
    let by_container = json!({
        "type": "block_actions", "user": { "id": "U1" }, "team": { "id": "T1" },
        "trigger_id": "1.2.home-trigger",
        "container": { "type": "view", "view_id": "V1" },
        "view": { "id": "V1", "type": "home", "callback_id": "" },
        "actions": [{ "action_id": "settings", "value": "open", "type": "button", "block_id": "b1" }]
    });
    let want = Incoming::Button {
        action_id: "settings".into(),
        value: "open".into(),
        user_id: "U1".into(),
        team_id: "T1".into(),
        response_url: None,
        trigger_id: Some("1.2.home-trigger".into()),
        on_home: true,
    };
    be::eq!(deliver("interactive", &by_container).await?, want.clone())?;

    for (drop, keep) in [("view", "container"), ("container", "view")] {
        let mut marked_once = by_container.clone();
        let fields = marked_once.as_object_mut();
        if let Some(fields) = fields {
            fields.remove(drop);
        }
        be::eq!(deliver("interactive", &marked_once).await?, want.clone(), "only the {keep} marks the Home tab")?;
    }
    Ok(())
}

/// The Home tab opened reads as `HomeOpened` with the payload's workspace; the `messages` tab and an event without its
/// workspace are `Other`. Mutations: the tab not compared, the user or workspace from the wrong key, the event read as
/// `Other`.
#[tokio::test]
async fn the_home_tab_opened_is_read() -> erris::Result<()> {
    let opened = |tab: &str| {
        json!({
            "team_id": "T1", "api_app_id": "A1", "type": "event_callback", "event_id": "Ev1",
            "event": {
                "type": "app_home_opened", "user": "U1", "channel": "D1", "tab": tab, "event_ts": "1700000100.000200"
            }
        })
    };
    let want = Incoming::HomeOpened { user_id: "U1".into(), team_id: "T1".into() };
    be::eq!(deliver("events_api", &opened("home")).await?, want)?;
    be::eq!(deliver("events_api", &opened("messages")).await?, other("events_api:app_home_opened"))?;

    let mut without_team = opened("home");
    let fields = without_team.as_object_mut();
    if let Some(fields) = fields {
        fields.remove("team_id");
    }
    be::eq!(deliver("events_api", &without_team).await?, other("events_api:app_home_opened"))?;
    Ok(())
}

/// A submitted window with a plain text input `typed` in block `token` and an empty one in block `name`, a select in
/// block `kind`, and metadata `meta`.
fn view_submission(meta: Option<&str>) -> Value {
    let mut view = json!({
        "id": "V1", "type": "modal", "callback_id": "settings",
        "state": {
            "values": {
                "token": { "token_input": { "type": "plain_text_input", "value": "typed-secret-token" } },
                "name": { "name_input": { "type": "plain_text_input", "value": null } },
                "kind": {
                    "kind_select": {
                        "type": "static_select", "selected_option": { "value": "selected-secret-option" }
                    }
                }
            }
        }
    });
    let fields = view.as_object_mut();
    if let (Some(fields), Some(meta)) = (fields, meta) {
        fields.insert("private_metadata".to_owned(), json!(meta));
    }
    json!({ "type": "view_submission", "user": { "id": "U1" }, "team": { "id": "T1" }, "view": view })
}

/// A submitted window maps its callback id, metadata and plain text inputs by block and action id (nothing typed as
/// empty, a select left out, absent metadata as empty); it is not acknowledged by `next` but by `answer_view`, which
/// closes the window without errors and keeps it open with them; `Debug` prints no typed value and no metadata.
/// Mutations: the submission acknowledged by `next` (before or after `answer_view`), a null value dropped or made an
/// error, a select's value read, the block and action ids swapped, the metadata from the wrong key, `answer_view`
/// sending a payload without errors or the errors under the wrong keys, a typed value or the metadata in `Debug`.
#[tokio::test]
async fn a_submitted_window_waits_for_its_answer() -> erris::Result<()> {
    let (mut socket, mut server, _) = connected().await?;
    send(&mut server, &hello()).await?;
    send(&mut server, &envelope("v1", "interactive", &view_submission(Some("secret-meta")))).await?;
    let incoming = be::some!(socket.next().await?)?;
    let values = [
        ("token".to_owned(), [("token_input".to_owned(), "typed-secret-token".to_owned())].into()),
        ("name".to_owned(), [("name_input".to_owned(), String::new())].into()),
    ]
    .into();
    let want = Incoming::ViewSubmitted {
        callback_id: "settings".into(),
        user_id: "U1".into(),
        team_id: "T1".into(),
        private_metadata: "secret-meta".into(),
        values,
        envelope_id: "v1".into(),
    };
    be::eq!(incoming.clone(), want)?;
    let printed = format!("{incoming:?}{incoming:#?}");
    for secret in ["typed-secret-token", "selected-secret-option", "secret-meta"] {
        be::sure!(!printed.contains(secret), "Debug of a submitted window carries {secret:?}: {printed}")?;
    }

    // Another envelope comes and is acknowledged first: `next` left the window's envelope alone.
    let shortcut = json!({ "type": "shortcut", "callback_id": "c", "user": { "id": "U1" }, "team": { "id": "T1" } });
    send(&mut server, &envelope("e2", "interactive", &shortcut)).await?;
    be::some!(socket.next().await?)?;
    be::eq!(received_json(&mut server).await?, json!({ "envelope_id": "e2" }))?;
    socket.answer_view("v1", &std::collections::BTreeMap::new()).await?;
    be::eq!(received_json(&mut server).await?, json!({ "envelope_id": "v1" }))?;

    send(&mut server, &envelope("v2", "interactive", &view_submission(None))).await?;
    let incoming = be::some!(socket.next().await?)?;
    let Incoming::ViewSubmitted { private_metadata, envelope_id, .. } = incoming else {
        return Err(erris::report!("a window without metadata read as {incoming:?}"));
    };
    be::eq!(private_metadata.as_str(), "")?;
    let errors = [("token".to_owned(), "This token does not work".to_owned())].into();
    socket.answer_view(&envelope_id, &errors).await?;
    let want = json!({
        "envelope_id": "v2",
        "payload": { "response_action": "errors", "errors": { "token": "This token does not work" } }
    });
    be::eq!(received_json(&mut server).await?, want)?;
    Ok(())
}

/// A saved message maps the user, the channel and the message's timestamp. Mutations: the event's `event_ts` taken
/// for the message's, the channel or user from the wrong key, the event read as `Other`.
#[tokio::test]
async fn a_saved_message_is_read() -> erris::Result<()> {
    let payload = json!({
        "team_id": "T1", "api_app_id": "A1", "type": "event_callback", "event_id": "Ev1",
        "event": {
            "type": "star_added", "user": "U1",
            "item": {
                "type": "message", "channel": "C1",
                "message": { "type": "message", "user": "U2", "text": "x", "ts": "1700000000.000100" },
                "date_create": 1_700_000_100
            },
            "event_ts": "1700000100.000200"
        }
    });
    let incoming = deliver("events_api", &payload.clone()).await?;
    let want = Incoming::StarAdded {
        user_id: "U1".into(),
        team_id: "T1".into(),
        channel_id: "C1".into(),
        message_ts: "1700000000.000100".into(),
    };
    be::eq!(incoming, want)?;

    // Without its workspace a saved message cannot be told apart from one of another workspace.
    let mut without_team = payload;
    let fields = without_team.as_object_mut();
    if let Some(fields) = fields {
        fields.remove("team_id");
    }
    be::eq!(deliver("events_api", &without_team).await?, other("events_api:star_added"))?;
    Ok(())
}

/// A connection silent past the idle limit, pings included, ends with `Ok(None)`; pings within the limit keep it
/// open, and what comes after them is still delivered. Mutations: no limit (a half-open connection waits for good),
/// pings not counted as life, the silence read as an error.
#[tokio::test]
async fn a_silent_connection_ends() -> erris::Result<()> {
    let limit = Duration::from_millis(300);
    let (mut socket, mut server, _) = connected().await?;
    socket.set_idle_limit(limit);
    send(&mut server, &hello()).await?;
    let pinging = async {
        for _ in 0..5 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            server.send(Message::Ping(b"are-you-there".to_vec().into())).await?;
        }
        let payload = json!({ "type": "shortcut", "callback_id": "c", "user": { "id": "U1" }, "team": { "id": "T1" } });
        send(&mut server, &envelope("e1", "interactive", &payload)).await?;
        erris::Result::Ok(())
    };
    let (read, pinged) = tokio::join!(socket.next(), pinging);
    pinged?;
    let want = Incoming::GlobalShortcut { callback_id: "c".into(), user_id: "U1".into(), team_id: "T1".into() };
    be::eq!(read?, Some(want))?;

    let silent = tokio::time::timeout(WAIT, socket.next()).await?;
    be::eq!(silent?, None)?;
    drop(server);
    Ok(())
}

/// What this build does not read is `Other`, named for the log, and acknowledged when it has an id: a submitted
/// window without its view, a slash command, another event, a saved file, a button payload without actions, a shortcut
/// without its `response_url`, a frame that is no JSON (no acknowledgement). A ping is answered and passed by. The
/// socket still delivers the next envelope after all of them. Mutations: an odd payload made an error or the end of
/// the socket, an `Other` left unacknowledged (an unread window too), an acknowledgement invented for a frame
/// without an id, a saved file read as a saved message, a ping handed on.
#[tokio::test]
async fn what_is_not_read_is_acknowledged_and_named() -> erris::Result<()> {
    let (mut socket, mut server, _) = connected().await?;
    send(&mut server, &hello()).await?;
    let file_star = json!({
        "event": {
            "type": "star_added", "user": "U1", "item": { "type": "file", "file": { "id": "F1" } }, "event_ts": "1"
        }
    });
    let odd = [
        (
            "e1",
            "interactive",
            json!({ "type": "view_submission", "user": { "id": "U1" } }),
            "interactive:view_submission",
        ),
        ("e2", "slash_commands", json!({ "command": "/todo", "text": "x" }), "slash_commands"),
        (
            "e3",
            "events_api",
            json!({ "event": { "type": "reaction_added", "user": "U1" } }),
            "events_api:reaction_added",
        ),
        ("e4", "events_api", file_star, "events_api:star_added"),
        (
            "e5",
            "interactive",
            json!({ "type": "block_actions", "user": { "id": "U1" }, "team": { "id": "T1" }, "actions": [] }),
            "interactive:block_actions",
        ),
        (
            "e6",
            "interactive",
            json!({
                "type": "message_action", "callback_id": "c", "user": { "id": "U1" }, "team": { "id": "T1" },
                "channel": { "id": "C1" }, "message": { "ts": "1" }
            }),
            "interactive:message_action",
        ),
    ];
    for (id, kind, payload, named) in &odd {
        send(&mut server, &envelope(id, kind, payload)).await?;
        be::eq!(socket.next().await?, Some(other(named)))?;
        be::eq!(received_json(&mut server).await?, json!({ "envelope_id": id }))?;
    }

    server.send(Message::text("not json {")).await?;
    be::eq!(socket.next().await?, Some(other("unreadable frame")))?;

    server.send(Message::Ping(b"are-you-there".to_vec().into())).await?;
    let payload = json!({ "type": "shortcut", "callback_id": "c", "user": { "id": "U1" }, "team": { "id": "T1" } });
    send(&mut server, &envelope("e7", "interactive", &payload)).await?;
    let want = Incoming::GlobalShortcut { callback_id: "c".into(), user_id: "U1".into(), team_id: "T1".into() };
    be::eq!(socket.next().await?, Some(want))?;
    be::eq!(received(&mut server).await?, Message::Pong(b"are-you-there".to_vec().into()))?;
    be::eq!(received_json(&mut server).await?, json!({ "envelope_id": "e7" }))?;
    Ok(())
}

/// Slack's `disconnect` and a close frame each end the socket with `Ok(None)`, not an error and not an item.
/// Mutations: `disconnect` handed on as `Other` or passed by, a close frame read as an error or waited past.
#[tokio::test]
async fn disconnect_and_close_end_the_socket() -> erris::Result<()> {
    let (mut socket, mut server, _) = connected().await?;
    send(&mut server, &hello()).await?;
    send(&mut server, &json!({ "type": "disconnect", "reason": "refresh_requested", "debug_info": {} })).await?;
    be::eq!(socket.next().await?, None)?;

    let (mut socket, mut server, _) = connected().await?;
    send(&mut server, &hello()).await?;
    server.send(Message::Close(None)).await?;
    be::eq!(socket.next().await?, None)?;
    Ok(())
}
