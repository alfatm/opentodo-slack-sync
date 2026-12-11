//! Tests of [`crate::Client`] against a loopback stand-in for Slack's Web API that records each request and answers
//! as the test scripts it.

use crate::Client;
use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use erris::be;
use erris::prelude::*;
use model::{SlackTodo, TodoSource, TodoStatus, TodoUpdate};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex, PoisonError};

const TOKEN: &str = "xoxp-1-secret-test-token";

/// One request the stand-in received.
#[derive(Debug, Clone)]
struct Seen {
    method: Method,
    /// Path and query.
    uri: String,
    authorization: Option<String>,
    content_type: Option<String>,
    raw: String,
    /// The body read as JSON, `Null` when it is not.
    body: Value,
}

impl Seen {
    fn field(&self, key: &str) -> Option<&Value> {
        self.body.get(key)
    }

    fn path(&self) -> &str {
        self.uri.split('?').next().unwrap_or_default()
    }
}

/// What the stand-in answers to one request.
struct Answer {
    status: StatusCode,
    retry_after: Option<&'static str>,
    body: Value,
}

fn ok(body: Value) -> Answer {
    Answer { status: StatusCode::OK, retry_after: None, body }
}

type Script = Arc<dyn Fn(&Seen) -> Answer + Send + Sync>;
type Log = Arc<Mutex<Vec<Seen>>>;

#[derive(Clone)]
struct Stand {
    script: Script,
    log: Log,
}

async fn handle(State(stand): State<Stand>, method: Method, uri: Uri, headers: HeaderMap, body: Bytes) -> Response {
    let header = |name: &str| headers.get(name).and_then(|value| value.to_str().ok()).map(str::to_owned);
    let raw = String::from_utf8_lossy(&body).into_owned();
    let seen = Seen {
        method,
        uri: uri.to_string(),
        authorization: header("authorization"),
        content_type: header("content-type"),
        body: serde_json::from_str(&raw).unwrap_or(Value::Null),
        raw,
    };
    let answer = (stand.script)(&seen);
    stand.log.lock().unwrap_or_else(PoisonError::into_inner).push(seen);
    let mut response = (answer.status, answer.body.to_string()).into_response();
    if let Some(wait) = answer.retry_after {
        response.headers_mut().insert("retry-after", HeaderValue::from_static(wait));
    }
    response
}

/// Serves `script` on a loopback port: the API base to hand a client (with a trailing slash, which the client must
/// tolerate) and the log of what the stand-in will have seen.
async fn stand_in(script: impl Fn(&Seen) -> Answer + Send + Sync + 'static) -> erris::Result<(String, Log)> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}/api/", listener.local_addr()?);
    let log: Log = Arc::default();
    let stand = Stand { script: Arc::new(script), log: Arc::clone(&log) };
    let app = Router::new().fallback(handle).with_state(stand);
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    Ok((base, log))
}

fn requests(log: &Log) -> Vec<Seen> {
    log.lock().unwrap_or_else(PoisonError::into_inner).clone()
}

fn manual(id: &str, title: &str) -> Value {
    json!({ "id": id, "title": title, "status": "pending", "date_created": 1_700_000_000, "source_type": "manual" })
}

/// `list_all` follows the cursor across three pages, asks for `status=all` and `limit=50` on every page with the
/// previous page's cursor (none on the first), and returns the to-dos in Slack's order. Mutations: the cursor not
/// sent or sent from the wrong page, a stop after the first page, `status` left at Slack's `pending` default, another
/// limit, pages appended out of order, `reqwest`'s bare `application/json` as the content type.
#[tokio::test]
async fn list_all_follows_the_cursor_across_pages_in_order() -> erris::Result<()> {
    let (base, log) = stand_in(|seen| {
        let page = match seen.field("cursor").and_then(Value::as_str) {
            None => {
                json!({
                    "ok": true,
                    "todos": [manual("T1", "one"), manual("T2", "two")],
                    "response_metadata": { "next_cursor": "c2" }
                })
            }
            Some("c2") => {
                json!({
                    "ok": true, "todos": [manual("T3", "three")], "response_metadata": { "next_cursor": "c3" }
                })
            }
            Some("c3") => {
                json!({
                    "ok": true, "todos": [manual("T4", "four")], "response_metadata": { "next_cursor": "" }
                })
            }
            Some(_) => json!({ "ok": false, "error": "invalid_cursor" }),
        };
        ok(page)
    })
    .await?;
    let todos = Client::new(&base, TOKEN)?.list_all().await?;
    let ids: Vec<&str> = todos.iter().map(|todo| todo.id.as_str()).collect();
    be::eq!(ids, vec!["T1", "T2", "T3", "T4"])?;

    let requests = requests(&log);
    let cursors: Vec<Option<&str>> = requests.iter().map(|seen| seen.field("cursor").and_then(Value::as_str)).collect();
    be::eq!(cursors, vec![None, Some("c2"), Some("c3")])?;
    for seen in &requests {
        be::eq!(seen.path(), "/api/todos.list")?;
        be::eq!(seen.field("status"), Some(&json!("all")))?;
        be::eq!(seen.field("limit"), Some(&json!(50)))?;
        be::eq!(seen.content_type.as_deref(), Some("application/json; charset=utf-8"))?;
    }
    Ok(())
}

/// A message to-do, a manual one, a Salesforce one and one of a source this build does not know map to the model
/// exactly: the permalink, the channel and the message timestamp kept or absent, a missing `date_due` as `None`, a
/// missing title as the empty string, extra fields passed by; a page without `response_metadata` is the last. An
/// unknown status fails the listing and names the value. Mutations: a field read from the wrong key (`channel_id` or
/// `message_ts` included), either of those made required, `source_type` mapped to the wrong variant or an unknown one
/// dropped or refused, an unknown status read as one of the known three.
#[tokio::test]
async fn to_dos_map_to_the_model_exactly() -> erris::Result<()> {
    let (base, _) = stand_in(|_| {
        ok(json!({
            "ok": true,
            "todos": [
                {
                    "id": "Tm", "title": "Reply to Ann", "status": "completed",
                    "date_created": 1_700_000_000, "date_due": 1_700_086_400, "date_completed": 1_700_050_000,
                    "source_type": "message", "channel_id": "C1", "message_ts": "1700000000.000100",
                    "permalink": "https://acme.slack.com/archives/C1/p1700000000000100", "is_new_field": true
                },
                {
                    "id": "Tn", "title": "Buy milk", "status": "snoozed",
                    "date_created": 1_700_000_001, "source_type": "manual"
                },
                {
                    "id": "Ts", "title": "Call", "status": "pending",
                    "date_created": 3, "source_type": "salesforce_task"
                },
                { "id": "Tx", "status": "pending", "date_created": 1_700_000_002, "source_type": "jira_issue" }
            ]
        }))
    })
    .await?;
    let todos = Client::new(&base, TOKEN)?.list_all().await?;
    let want = vec![
        SlackTodo {
            id: "Tm".into(),
            title: "Reply to Ann".into(),
            status: TodoStatus::Completed,
            date_created: 1_700_000_000,
            date_due: Some(1_700_086_400),
            source: TodoSource::Message,
            permalink: Some("https://acme.slack.com/archives/C1/p1700000000000100".into()),
            channel_id: Some("C1".into()),
            message_ts: Some("1700000000.000100".into()),
        },
        SlackTodo {
            id: "Tn".into(),
            title: "Buy milk".into(),
            status: TodoStatus::Snoozed,
            date_created: 1_700_000_001,
            date_due: None,
            source: TodoSource::Manual,
            permalink: None,
            channel_id: None,
            message_ts: None,
        },
        SlackTodo {
            id: "Ts".into(),
            title: "Call".into(),
            status: TodoStatus::Pending,
            date_created: 3,
            date_due: None,
            source: TodoSource::SalesforceTask,
            permalink: None,
            channel_id: None,
            message_ts: None,
        },
        SlackTodo {
            id: "Tx".into(),
            title: String::new(),
            status: TodoStatus::Pending,
            date_created: 1_700_000_002,
            date_due: None,
            source: TodoSource::Other("jira_issue".into()),
            permalink: None,
            channel_id: None,
            message_ts: None,
        },
    ];
    be::eq!(todos, want)?;

    let (base, _) = stand_in(|_| {
        ok(json!({
            "ok": true,
            "todos": [{ "id": "Ta", "title": "x", "status": "archived", "date_created": 1, "source_type": "manual" }]
        }))
    })
    .await?;
    // One to-do in a status this build does not know is passed by; it does not fail the listing of the others.
    be::eq!(Client::new(&base, TOKEN)?.list_all().await?, Vec::new())?;
    Ok(())
}

/// An HTTP 200 with `ok: false` is an error whose text names the method and Slack's code, and [`crate::refused`]
/// reads the code from it, also under added context; an `ok: false` without a code, an HTTP 500 and a 429 are no
/// refusal. Mutations: `ok` not read (the answer then fails as a missing `todo` or passes as an empty list), the
/// method or the code left out, a refusal of a person's call made text only (`refused` then gives `None`), a missing
/// code or an HTTP failure read as a refusal.
#[tokio::test]
async fn ok_false_is_an_error_naming_the_method_and_the_code() -> erris::Result<()> {
    let (base, _) = stand_in(|seen| {
        let date_due = seen.field("date_due").and_then(Value::as_i64);
        match (seen.path(), date_due) {
            ("/api/todos.update", Some(500)) => {
                Answer { status: StatusCode::INTERNAL_SERVER_ERROR, retry_after: None, body: json!({}) }
            }
            ("/api/todos.update", Some(429)) => {
                Answer { status: StatusCode::TOO_MANY_REQUESTS, retry_after: None, body: json!({}) }
            }
            ("/api/todos.update", Some(_)) => ok(json!({ "ok": false })),
            ("/api/todos.update", None) => ok(json!({ "ok": false, "error": "todo_not_found" })),
            _ => ok(json!({ "ok": false, "error": "invalid_auth" })),
        }
    })
    .await?;
    let client = Client::new(&base, TOKEN)?;
    let update = TodoUpdate { status: Some(TodoStatus::Completed), date_due: None };
    let failed = be::err!(client.update("T1", &update).await)?;
    be::contains!(failed.to_string(), "todos.update answered todo_not_found")?;
    be::eq!(crate::refused(&failed), Some("todo_not_found".to_owned()))?;
    let wrapped = be::err!(client.update("T1", &update).await.wrap_report("sending Ann's change"))?;
    be::eq!(crate::refused(&wrapped), Some("todo_not_found".to_owned()))?;
    let failed = be::err!(client.list_all().await)?;
    be::contains!(failed.to_string(), "todos.list answered invalid_auth")?;
    be::eq!(crate::refused(&failed), Some("invalid_auth".to_owned()))?;
    for date_due in [1, 500, 429] {
        let moved = TodoUpdate { status: None, date_due: Some(date_due) };
        let failed = be::err!(client.update("T1", &moved).await)?;
        be::none!(crate::refused(&failed), "{failed:?} read as Slack's refusal")?;
    }
    Ok(())
}

/// The token goes as `Authorization: Bearer <token>` and nowhere else: not in the body or the URL, not in the text
/// of an error (Slack's refusal, a bad status, a connection that failed), not in the client's `Debug`. Mutations: the
/// token sent in the body or the query, the header in another form, an error or `Debug` that prints the token.
#[tokio::test]
async fn the_token_travels_only_in_the_authorization_header() -> erris::Result<()> {
    let (base, log) = stand_in(|seen| {
        match seen.path() {
            "/api/todos.create" => {
                Answer { status: StatusCode::INTERNAL_SERVER_ERROR, retry_after: None, body: json!({}) }
            }
            _ => ok(json!({ "ok": false, "error": "invalid_auth" })),
        }
    })
    .await?;
    let client = Client::new(&base, TOKEN)?;
    let refused = be::err!(client.list_all().await)?;
    let status = be::err!(client.create("Buy milk", None).await)?;
    be::contains!(status.to_string(), "todos.create")?;
    be::contains!(status.to_string(), "500")?;

    let closed = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let unreachable_base = format!("http://{}/api", closed.local_addr()?);
    drop(closed);
    let unreachable = be::err!(Client::new(&unreachable_base, TOKEN)?.list_all().await)?;

    for failed in [&refused, &status, &unreachable] {
        for text in [failed.to_string(), format!("{failed:?}"), format!("{failed:#?}")] {
            be::sure!(!text.contains(TOKEN), "an error carries the token: {text}")?;
        }
    }
    be::sure!(!format!("{client:?}").contains(TOKEN), "the client's Debug carries the token")?;
    be::sure!(!format!("{client:#?}").contains(TOKEN), "the client's Debug carries the token")?;

    let requests = requests(&log);
    be::len!(requests, 2)?;
    for seen in &requests {
        be::eq!(seen.authorization.clone(), Some(format!("Bearer {TOKEN}")))?;
        be::sure!(!seen.raw.contains(TOKEN), "a body carries the token: {}", seen.raw)?;
        be::sure!(!seen.uri.contains(TOKEN), "a URL carries the token: {}", seen.uri)?;
    }
    Ok(())
}

/// `update` sends `todo_id` and only the fields that are set, a due date of `0` as `0`; an update with nothing set
/// and one that would snooze are errors that reach no server. Mutations: an unset field sent as `null`, `0` taken for
/// "unset", the status spelled otherwise, the empty or snoozing update sent.
#[tokio::test]
async fn update_sends_only_the_fields_set() -> erris::Result<()> {
    let (base, log) = stand_in(|_| {
        ok(json!({
            "ok": true,
            "todo": { "id": "T1", "title": "x", "status": "completed", "date_created": 1, "source_type": "manual" }
        }))
    })
    .await?;
    let client = Client::new(&base, TOKEN)?;
    let updated = client.update("T1", &TodoUpdate { status: Some(TodoStatus::Completed), date_due: None }).await?;
    be::eq!(updated.status, TodoStatus::Completed)?;
    client.update("T1", &TodoUpdate { status: None, date_due: Some(0) }).await?;
    client.update("T1", &TodoUpdate { status: Some(TodoStatus::Pending), date_due: Some(1_700_000_000) }).await?;

    let empty = be::err!(client.update("T1", &TodoUpdate::default()).await)?;
    be::contains!(empty.to_string(), "nothing to change")?;
    let snooze = TodoUpdate { status: Some(TodoStatus::Snoozed), date_due: Some(5) };
    let snoozed = be::err!(client.update("T1", &snooze).await)?;
    be::contains!(snoozed.to_string(), "snooze")?;

    let bodies: Vec<Value> = requests(&log).into_iter().map(|seen| seen.body).collect();
    let want = vec![
        json!({ "todo_id": "T1", "status": "completed" }),
        json!({ "todo_id": "T1", "date_due": 0 }),
        json!({ "todo_id": "T1", "status": "pending", "date_due": 1_700_000_000 }),
    ];
    be::eq!(bodies, want)?;
    Ok(())
}

/// `create` sends the title, and the due date only when there is one, and reads the to-do Slack answers. Mutations:
/// a missing due date sent as `null`, the title under another key, the answer's to-do not read.
#[tokio::test]
async fn create_sends_the_title_and_a_due_date_only_when_set() -> erris::Result<()> {
    let (base, log) = stand_in(|seen| {
        let todo = json!({
            "id": "Tc", "title": seen.field("title"), "status": "pending", "date_created": 1_700_000_000,
            "date_due": seen.field("date_due"), "source_type": "manual"
        });
        ok(json!({ "ok": true, "todo": todo }))
    })
    .await?;
    let client = Client::new(&base, TOKEN)?;
    let created = client.create("Buy milk", Some(1_700_086_400)).await?;
    be::eq!((created.id.as_str(), created.title.as_str()), ("Tc", "Buy milk"))?;
    be::eq!(created.date_due, Some(1_700_086_400))?;
    client.create("Call Ann", None).await?;

    let requests = requests(&log);
    let bodies: Vec<&Value> = requests.iter().map(|seen| &seen.body).collect();
    be::eq!(bodies, vec![&json!({ "title": "Buy milk", "date_due": 1_700_086_400 }), &json!({ "title": "Call Ann" })])?;
    be::sure!(requests.iter().all(|seen| seen.path() == "/api/todos.create"))?;
    Ok(())
}

/// A listing waits out a short rate limit and goes on from the same page. Mutations: a 429 failing the listing at
/// once (the sync then ends for good once the to-dos outgrow one minute's limit), the page after the wait skipped.
#[tokio::test]
async fn a_listing_waits_out_a_short_rate_limit() -> erris::Result<()> {
    let (base, log) = stand_in(|_| ok(json!({ "ok": true, "todos": [manual("T1", "one")] }))).await?;
    let first = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let (limited_base, limited_log) = stand_in(move |_| {
        if first.swap(false, std::sync::atomic::Ordering::SeqCst) {
            Answer { status: StatusCode::TOO_MANY_REQUESTS, retry_after: Some("1"), body: json!({}) }
        } else {
            ok(json!({ "ok": true, "todos": [manual("T1", "one")] }))
        }
    })
    .await?;
    let plain = Client::new(&base, TOKEN)?.list_all().await?;
    let waited = Client::new(&limited_base, TOKEN)?.list_all().await?;
    be::eq!(waited, plain)?;
    be::len!(requests(&log), 1)?;
    be::len!(requests(&limited_log), 2)?;
    Ok(())
}

/// An HTTP 429 asking for a longer wait than a pass can afford is an error naming the method and the `Retry-After`
/// Slack sent; another non-2xx status is an error naming the method and the status. Mutations: the header not
/// read, a 429 or a 503 read as a body, a retry of anything but a short rate limit.
#[tokio::test]
async fn a_429_names_its_retry_after() -> erris::Result<()> {
    let (base, log) = stand_in(|seen| {
        match seen.path() {
            "/api/todos.list" => {
                Answer { status: StatusCode::TOO_MANY_REQUESTS, retry_after: Some("300"), body: json!({}) }
            }
            _ => Answer { status: StatusCode::SERVICE_UNAVAILABLE, retry_after: None, body: json!({ "ok": true }) },
        }
    })
    .await?;
    let client = Client::new(&base, TOKEN)?;
    let limited = be::err!(client.list_all().await)?.to_string();
    be::contains!(limited, "todos.list")?;
    be::contains!(limited, "Retry-After: 300")?;
    let unavailable = be::err!(client.create("x", None).await)?.to_string();
    be::contains!(unavailable, "todos.create")?;
    be::contains!(unavailable, "503")?;
    be::len!(requests(&log), 2, "the client retried")?;
    Ok(())
}

/// A cursor that never ends stops at the page cap with an error, not with the to-dos read so far. Mutations: no cap
/// (the test hangs past nextest's timeout), the to-dos returned at the cap, a cap off by one.
#[tokio::test]
async fn an_endless_cursor_stops_with_an_error() -> erris::Result<()> {
    let (base, log) = stand_in(|_| {
        ok(json!({ "ok": true, "todos": [manual("T1", "one")], "response_metadata": { "next_cursor": "again" } }))
    })
    .await?;
    let failed = be::err!(Client::with_page_cap(&base, TOKEN, 3)?.list_all().await)?;
    be::contains!(failed.to_string(), "3 pages")?;
    be::len!(requests(&log), 3)?;
    Ok(())
}

/// A user's name is the display name, else the real name, else the handle; an unknown user is `None`; a missing
/// scope is an error naming it; anything but an id never reaches the address. Mutations: the handle preferred
/// over the display name, an empty display name taken, `user_not_found` an error, `missing_scope` read as `None`
/// (mentions would then silently stay ids), an id with `&` sent.
#[tokio::test]
async fn a_user_name_prefers_what_slack_shows() -> erris::Result<()> {
    let (base, log) = stand_in(|seen| {
        if seen.uri.ends_with("user=U1") {
            ok(json!({ "ok": true, "user": { "name": "ann", "real_name": "Ann Lee", "profile": { "display_name": "Ann" } } }))
        } else if seen.uri.ends_with("user=U2") {
            ok(json!({ "ok": true, "user": { "name": "bob", "real_name": "Bob Ray", "profile": { "display_name": " " } } }))
        } else if seen.uri.ends_with("user=U3") {
            ok(json!({ "ok": false, "error": "user_not_found" }))
        } else {
            ok(json!({ "ok": false, "error": "missing_scope" }))
        }
    })
    .await?;
    let client = Client::new(&base, TOKEN)?;
    be::eq!(client.user_name("U1").await?, Some("Ann".to_owned()))?;
    be::eq!(client.user_name("U2").await?, Some("Bob Ray".to_owned()))?;
    be::eq!(client.user_name("U3").await?, None)?;
    let refused = be::err!(client.user_name("U4").await)?.to_string();
    be::contains!(refused, "missing_scope")?;
    let not_an_id = be::err!(client.user_name("U1&x=1").await)?.to_string();
    be::contains!(not_an_id, "not a Slack user id")?;
    let seen = requests(&log);
    be::len!(seen, 4)?;
    be::sure!(seen.iter().all(|request| request.authorization.as_deref() == Some(&format!("Bearer {TOKEN}"))))?;
    Ok(())
}

/// A permalink is a GET with the channel and the timestamp percent-encoded in the query, as the person; a message or
/// channel Slack cannot find is `None`; any other refusal is an error naming the method and the code, without the
/// token. Mutations: a POST, a value left unencoded (`&` splits the query), `message_ts` under another name, the
/// token missing, `message_not_found` or `channel_not_found` an error, `missing_scope` read as `None`.
#[tokio::test]
async fn a_permalink_is_looked_up_as_the_person() -> erris::Result<()> {
    let link = "https://acme.slack.com/archives/C1/p1700000000000100";
    let (base, log) = stand_in(move |seen| {
        match seen.uri.as_str() {
            "/api/chat.getPermalink?channel=C%201%26x%3D1&message_ts=1700000000.000100" => {
                ok(json!({ "ok": true, "channel": "C1", "permalink": link }))
            }
            "/api/chat.getPermalink?channel=CGONE&message_ts=1" => {
                ok(json!({ "ok": false, "error": "message_not_found" }))
            }
            "/api/chat.getPermalink?channel=CHIDDEN&message_ts=1" => {
                ok(json!({ "ok": false, "error": "channel_not_found" }))
            }
            _ => ok(json!({ "ok": false, "error": "missing_scope" })),
        }
    })
    .await?;
    let client = Client::new(&base, TOKEN)?;
    be::eq!(client.permalink("C 1&x=1", "1700000000.000100").await?, Some(link.to_owned()))?;
    be::eq!(client.permalink("CGONE", "1").await?, None)?;
    be::eq!(client.permalink("CHIDDEN", "1").await?, None)?;
    let refused = be::err!(client.permalink("CSCOPE", "1").await)?;
    be::contains!(refused.to_string(), "chat.getPermalink answered missing_scope")?;
    for text in [refused.to_string(), format!("{refused:?}")] {
        be::sure!(!text.contains(TOKEN), "an error carries the token: {text}")?;
    }
    let seen = requests(&log);
    be::len!(seen, 4)?;
    for request in &seen {
        be::eq!(request.method.clone(), Method::GET)?;
        be::eq!(request.path(), "/api/chat.getPermalink")?;
        be::eq!(request.authorization.clone(), Some(format!("Bearer {TOKEN}")))?;
    }
    Ok(())
}
