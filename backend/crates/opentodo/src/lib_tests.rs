//! Unit tests for the client: each method against a loopback stand-in for OpenTodo that records what it was sent and
//! answers as scripted.

use crate::{Account, Client, User, Webhook, dead_token};
use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use erris::be;
use erris::prelude::*;
use model::{Due, NewTask, Origin, Rewrite, Task, TaskPatch};
use serde_json::json;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::Mutex;

const TOKEN: &str = "ot-secret-token-1";

/// One request the stand-in received.
#[derive(Debug, Clone)]
struct Seen {
    /// `GET /api/v1/tasks`: the method and the path, without the query.
    call: String,
    query: Option<String>,
    authorization: Option<String>,
    /// The JSON body; `None` when there was none.
    body: Option<serde_json::Value>,
}

/// What the stand-in answers to one call.
#[derive(Clone)]
struct Answer {
    status: StatusCode,
    body: String,
}

fn ok(body: serde_json::Value) -> Answer {
    Answer { status: StatusCode::OK, body: body.to_string() }
}

fn created(body: serde_json::Value) -> Answer {
    Answer { status: StatusCode::CREATED, body: body.to_string() }
}

type Requests = Arc<Mutex<Vec<Seen>>>;

#[derive(Clone)]
struct Stand {
    answers: Arc<HashMap<String, Answer>>,
    seen: Requests,
}

async fn answer(State(stand): State<Stand>, method: Method, uri: Uri, headers: HeaderMap, body: Bytes) -> Response {
    let call = format!("{method} {}", uri.path());
    let authorization = headers.get("authorization").and_then(|value| value.to_str().ok()).map(str::to_owned);
    let json = serde_json::from_slice(&body).ok();
    let query = uri.query().map(str::to_owned);
    stand.seen.lock().await.push(Seen { call: call.clone(), query, authorization, body: json });
    match stand.answers.get(&call) {
        Some(answer) => (answer.status, answer.body.clone()).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

/// Serves `answers`, keyed by `<METHOD> <path>`; the stand-in's base URL and what it will have seen.
async fn stand_in(answers: Vec<(&'static str, Answer)>) -> erris::Result<(String, Requests)> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    let answers = answers.into_iter().map(|(call, answer)| (call.to_owned(), answer)).collect();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let stand = Stand { answers: Arc::new(answers), seen: Arc::clone(&seen) };
    let app = Router::new().fallback(answer).with_state(stand);
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    Ok((base, seen))
}

async fn seen(requests: &Requests) -> Vec<Seen> {
    requests.lock().await.clone()
}

/// The calls the stand-in saw, in order.
async fn calls(requests: &Requests) -> Vec<String> {
    seen(requests).await.into_iter().map(|seen| seen.call).collect()
}

/// The body of the only request the stand-in saw.
async fn only_body(requests: &Requests) -> erris::Result<serde_json::Value> {
    let seen = seen(requests).await;
    be::len!(seen, 1)?;
    let first = be::some!(seen.into_iter().next())?;
    be::some!(first.body).track()
}

fn slack_origin() -> Origin {
    Origin {
        kind: "import".into(),
        provider: Some("slack".into()),
        id: Some("bWVz".into()),
        url: Some("https://x.slack.com/archives/C1/p1".into()),
    }
}

/// A task answer with only the members every task carries.
fn bare_task(id: &str) -> serde_json::Value {
    json!({ "id": id, "created_at": 1 })
}

/// `list_tasks` asks for tombstones and reads a task whose optional members are all left out, one that sends them as
/// `null`, and one that carries them all, passing custom `fields` and other unknown members by; an empty description
/// reads as none. Mutations: the query dropped; any optional member made required; a member read from the wrong key;
/// an unknown member of a task or of `origin` refused; the trailing slash of the address doubled into the path; an
/// empty description kept as `Some("")` (a re-import would then rewrite a task that reads right).
#[tokio::test]
async fn list_tasks_reads_tombstones_with_members_absent_null_and_present() -> erris::Result<()> {
    let full = json!({
        "id": "t3", "title": "From slack", "description": "All of it", "project_id": "p1",
        "due": { "date": "2026-12-12", "time": "10:30", "tz": "Europe/Moscow" },
        "origin": {
            "kind": "import", "provider": "slack", "id": "bWVz", "url": "https://x.slack.com/archives/C1/p1",
            "title": "a member model::Origin does not hold"
        },
        "fields": { "f-text": "pending 1765524600", "f-number": 5 },
        "created_at": 1797001412732_i64, "completed_at": 1765500000000_i64, "deleted_at": 1797001412808_i64,
        "position": 1797001412732_i64, "priority": 4, "appends": []
    });
    let nulls = json!({
        "id": "t2", "title": null, "description": null, "project_id": null, "due": null, "completed_at": null,
        "deleted_at": null, "origin": null, "fields": null, "created_at": 2
    });
    let empty = json!({ "id": "t4", "description": "", "created_at": 4 });
    let (base, requests) =
        stand_in(vec![("GET /api/v1/tasks", ok(json!({ "tasks": [bare_task("t1"), nulls, full, empty] })))]).await?;
    let tasks = Client::new(&format!("{base}/"), TOKEN)?.list_tasks().await?;

    let absent = |id: &str, created_at| {
        Task {
            id: id.into(),
            title: String::new(),
            description: None,
            project_id: None,
            due: None,
            completed_at: None,
            deleted_at: None,
            created_at,
            origin: None,
        }
    };
    let present = Task {
        id: "t3".into(),
        title: "From slack".into(),
        description: Some("All of it".into()),
        project_id: Some("p1".into()),
        due: Some(Due { date: "2026-12-12".into(), time: Some("10:30".into()), tz: Some("Europe/Moscow".into()) }),
        completed_at: Some(1_765_500_000_000),
        deleted_at: Some(1_797_001_412_808),
        created_at: 1_797_001_412_732,
        origin: Some(slack_origin()),
    };
    assert_eq!(tasks, vec![absent("t1", 1), absent("t2", 2), present, absent("t4", 4)]);

    let seen = seen(&requests).await;
    be::len!(seen, 1)?;
    let first = be::some!(seen.into_iter().next())?;
    assert_eq!(first.call, "GET /api/v1/tasks");
    assert_eq!(first.query.as_deref(), Some("include_deleted=true"));
    Ok(())
}

/// `patch_task` sends `Some(None)` as an explicit `null` and leaves out every outer `None`; an empty patch makes no
/// request. Mutations: `Some(None)` left out (or `None` sent as `null`); the empty-patch guard removed (the stand-in
/// then sees a fourth request) or made to refuse a patch that only clears the due.
#[tokio::test]
async fn patch_task_sends_null_for_a_clear_and_only_what_changed() -> erris::Result<()> {
    let (base, requests) = stand_in(vec![("PATCH /api/v1/tasks/t1", ok(bare_task("t1")))]).await?;
    let client = Client::new(&base, TOKEN)?;

    let reopen = TaskPatch { completed_at: Some(None), due: None };
    let task = client.patch_task("t1", &reopen).await?;
    assert_eq!(task.id, "t1");

    let due = Due { date: "2026-12-12".into(), time: None, tz: None };
    let reschedule = TaskPatch { completed_at: Some(Some(7)), due: Some(Some(due)) };
    client.patch_task("t1", &reschedule).await?;

    let clear_due = TaskPatch { completed_at: None, due: Some(None) };
    client.patch_task("t1", &clear_due).await?;

    let empty = client.patch_task("t1", &TaskPatch::default()).await;
    let report = be::err!(empty)?;
    assert!(report.to_string().contains("empty patch"), "{report}");

    let seen = seen(&requests).await;
    let bodies: Vec<_> = seen.iter().map(|seen| seen.body.clone()).collect();
    let want = vec![
        Some(json!({ "completed_at": null })),
        Some(json!({ "completed_at": 7, "due": { "date": "2026-12-12" } })),
        Some(json!({ "due": null })),
    ];
    assert_eq!(bodies, want);
    assert!(seen.iter().all(|seen| seen.call == "PATCH /api/v1/tasks/t1"), "{seen:?}");
    Ok(())
}

/// `create_task` sends the title and the origin, leaves `due` and `description` out when `None`, and sends no
/// `project_id` and no `fields`, so the task lands in the Inbox; it reads OpenTodo's 201 answer. Mutations: `due`
/// sent as `null`; `origin` left out; a `project_id` or `fields` member sent (the task would leave the Inbox, or a
/// field write OpenTodo refuses there); a 201 taken for a refusal.
#[tokio::test]
async fn create_task_leaves_out_what_is_unset() -> erris::Result<()> {
    let answer = json!({ "id": "t9", "title": "From slack", "project_id": null, "created_at": 3 });
    let (base, requests) = stand_in(vec![("POST /api/v1/tasks", created(answer))]).await?;
    let client = Client::new(&base, TOKEN)?;
    let new = NewTask { title: "From slack".into(), description: None, due: None, origin: slack_origin() };
    let task = client.create_task(&new).await?;
    assert_eq!((task.id.as_str(), task.project_id.as_deref()), ("t9", None));
    let want = json!({
        "title": "From slack",
        "origin": { "kind": "import", "provider": "slack", "id": "bWVz", "url": "https://x.slack.com/archives/C1/p1" },
    });
    let body = only_body(&requests).await?;
    assert_eq!(body.get("project_id"), None);
    assert_eq!(body.get("fields"), None);
    assert_eq!(body, want);

    let (base, requests) = stand_in(vec![("POST /api/v1/tasks", created(bare_task("t10")))]).await?;
    let due = Due { date: "2026-12-12".into(), time: Some("10:30".into()), tz: Some("Europe/Moscow".into()) };
    let dated = NewTask { due: Some(due), description: Some("all of it".into()), ..new };
    Client::new(&base, TOKEN)?.create_task(&dated).await?;
    let body = only_body(&requests).await?;
    assert_eq!(body.get("due"), Some(&json!({ "date": "2026-12-12", "time": "10:30", "tz": "Europe/Moscow" })));
    assert_eq!(body.get("project_id"), None);
    assert_eq!(body.get("description"), Some(&json!("all of it")));
    Ok(())
}

/// A refusal becomes an error naming the method, the path, the status, OpenTodo's code and message; a refusal
/// whose body is not OpenTodo's shape names the status. The token travels in `Authorization` and in neither an
/// error nor the client's `Debug`. Mutations: a non-2xx answer read as a success (or parsed as a task); code or
/// message dropped; the token formatted into the error or `Debug`; the token sent some other way.
#[tokio::test]
async fn a_refusal_names_status_code_and_message_but_never_the_token() -> erris::Result<()> {
    let refusal = json!({ "error": { "code": "invalid_input", "message": "field f1 is not in the task's project" } });
    let (base, requests) = stand_in(vec![
        ("PATCH /api/v1/tasks/t1", Answer { status: StatusCode::BAD_REQUEST, body: refusal.to_string() }),
        ("GET /api/v1/tasks", Answer { status: StatusCode::BAD_GATEWAY, body: "<html>bad gateway</html>".into() }),
    ])
    .await?;
    let client = Client::new(&base, TOKEN)?;
    let patch = TaskPatch { completed_at: Some(Some(1)), ..TaskPatch::default() };

    let failed = client.patch_task("t1", &patch).await;
    let report = be::err!(failed)?;
    let said = format!("{report:?} {report}");
    for part in ["PATCH /api/v1/tasks/t1", "400", "invalid_input", "field f1 is not in the task's project"] {
        assert!(said.contains(part), "{part:?} missing from {said}");
    }
    assert!(!said.contains(TOKEN), "{said}");

    let failed = client.list_tasks().await;
    let report = be::err!(failed)?;
    let said = format!("{report:?} {report}");
    assert!(said.contains("GET /api/v1/tasks") && said.contains("502"), "{said}");
    assert!(!said.contains("html") && !said.contains(TOKEN), "{said}");

    let debug = format!("{client:?}");
    assert!(!debug.contains(TOKEN), "{debug}");

    let authorizations: Vec<_> = seen(&requests).await.into_iter().map(|seen| seen.authorization).collect();
    let bearer = Some(format!("Bearer {TOKEN}"));
    assert_eq!(authorizations, vec![bearer.clone(), bearer]);
    Ok(())
}

/// `me` reads the account's id, email and name, a missing name as the empty string, ignoring the rest of the answer;
/// an answer without `user.id` is an error. The request is `GET /api/v1/me` with the bearer token. Mutations: `name`
/// made required; a member read from the wrong key; a missing `id` defaulted instead of refused; the wrong path; the
/// token not sent.
#[tokio::test]
async fn me_reads_the_account_of_the_token() -> erris::Result<()> {
    let answer = json!({
        "user": { "id": "d80e", "email": "ann@example.com", "name": "Ann", "role": "member" },
        "mfa": { "enabled": false }
    });
    let (base, requests) = stand_in(vec![("GET /api/v1/me", ok(answer))]).await?;
    let account = Client::new(&base, TOKEN)?.me().await?;
    assert_eq!(account, Account { id: "d80e".into(), email: "ann@example.com".into(), name: "Ann".into() });
    let seen = seen(&requests).await;
    be::len!(seen, 1)?;
    let first = be::some!(seen.into_iter().next())?;
    assert_eq!(first.call, "GET /api/v1/me");
    assert_eq!(first.authorization, Some(format!("Bearer {TOKEN}")));

    let nameless = json!({ "user": { "id": "d81e", "email": "bob@example.com", "role": "member" } });
    let (base, _) = stand_in(vec![("GET /api/v1/me", ok(nameless))]).await?;
    let account = Client::new(&base, TOKEN)?.me().await?;
    assert_eq!(account, Account { id: "d81e".into(), email: "bob@example.com".into(), name: String::new() });

    let idless = json!({ "user": { "email": "bob@example.com", "name": "Bob" } });
    let (base, _) = stand_in(vec![("GET /api/v1/me", ok(idless))]).await?;
    let failed = Client::new(&base, TOKEN)?.me().await;
    let report = be::err!(failed)?;
    let said = format!("{report:?}");
    assert!(said.contains("GET /api/v1/me") && said.contains("`id`"), "{said}");
    Ok(())
}

/// `list_users` keeps the server's order and counts an account active only for `"status":"active"`; a deactivated
/// account and one without a status are not. A 403 is an error naming the status and OpenTodo's code. Mutations: the
/// list sorted or reversed; `active` read as "status is not deactivated" (a missing status then counts active) or as
/// "status present"; a refusal read as an empty list.
#[tokio::test]
async fn list_users_keeps_order_and_counts_only_active_status_active() -> erris::Result<()> {
    let users = json!({ "users": [
        { "id": "u2", "email": "owner@example.com", "name": "Owner", "role": "owner",
          "createdAt": 1760000000000_i64, "lastLoginAt": 1760090000000_i64, "status": "active" },
        { "id": "u1", "email": "gone@example.com", "name": "Gone", "status": "deactivated" },
        { "id": "u3", "email": "quiet@example.com" }
    ] });
    let (base, requests) = stand_in(vec![("GET /api/v1/users", ok(users))]).await?;
    let listed = Client::new(&base, TOKEN)?.list_users().await?;
    let user = |id: &str, email: &str, name: &str, active| {
        User { id: id.into(), email: email.into(), name: name.into(), active }
    };
    let want = vec![
        user("u2", "owner@example.com", "Owner", true),
        user("u1", "gone@example.com", "Gone", false),
        user("u3", "quiet@example.com", "", false),
    ];
    assert_eq!(listed, want);
    assert_eq!(calls(&requests).await, vec!["GET /api/v1/users"]);

    let refusal = json!({ "error": { "code": "insufficient_scope", "message": "the token lacks the admin scope" } });
    let forbidden = Answer { status: StatusCode::FORBIDDEN, body: refusal.to_string() };
    let (base, _) = stand_in(vec![("GET /api/v1/users", forbidden)]).await?;
    let failed = Client::new(&base, TOKEN)?.list_users().await;
    let report = be::err!(failed)?;
    let said = report.to_string();
    assert!(said.contains("403") && said.contains("insufficient_scope"), "{said}");
    Ok(())
}

/// `dead_token` is true for a 401 from any method, also under added context, and false for a 403, for a 400 whose
/// path and message carry the text `401`, for a 500, for a 502 that is not JSON and for a refused connection.
/// Mutations: the status read from the error's text (the 400 then counts); any refusal counted dead (the 403 then
/// counts); any error counted dead (the refused connection then counts); the 401 recognised only from one method or
/// lost under context.
#[tokio::test]
async fn dead_token_is_a_401_and_nothing_else() -> erris::Result<()> {
    let unauthorized = json!({ "error": { "code": "unauthorized", "message": "authentication required" } });
    let dead = Answer { status: StatusCode::UNAUTHORIZED, body: unauthorized.to_string() };
    let (base, _) = stand_in(vec![
        ("GET /api/v1/me", dead.clone()),
        ("GET /api/v1/tasks", dead.clone()),
        ("PATCH /api/v1/tasks/t1", dead),
    ])
    .await?;
    let client = Client::new(&base, TOKEN)?;
    let patch = TaskPatch { completed_at: Some(Some(1)), ..TaskPatch::default() };

    let failed = client.me().await;
    let report = be::err!(failed)?;
    assert!(dead_token(&report), "{report:?}");
    let wrapped = report.with_message("checking whose token this is");
    assert!(dead_token(&wrapped), "{wrapped:?}");
    let failed = client.list_tasks().await;
    let report = be::err!(failed)?;
    assert!(dead_token(&report), "{report:?}");
    let failed = client.patch_task("t1", &patch).await;
    let report = be::err!(failed)?;
    assert!(dead_token(&report), "{report:?}");

    let forbidden = json!({ "error": { "code": "forbidden", "message": "admins only" } });
    let invalid = json!({ "error": { "code": "invalid_input", "message": "due 401 is not a date" } });
    let (base, _) = stand_in(vec![
        ("GET /api/v1/users", Answer { status: StatusCode::FORBIDDEN, body: forbidden.to_string() }),
        ("PATCH /api/v1/tasks/t401", Answer { status: StatusCode::BAD_REQUEST, body: invalid.to_string() }),
        ("GET /api/v1/me", Answer { status: StatusCode::INTERNAL_SERVER_ERROR, body: "{}".into() }),
        ("GET /api/v1/tasks", Answer { status: StatusCode::BAD_GATEWAY, body: "<html>401</html>".into() }),
    ])
    .await?;
    let client = Client::new(&base, TOKEN)?;

    let failed = client.list_users().await;
    let report = be::err!(failed)?;
    assert!(!dead_token(&report), "{report:?}");
    let failed = client.patch_task("t401", &patch).await;
    let report = be::err!(failed)?;
    let said = report.to_string();
    assert!(said.contains("400") && said.contains("401"), "{said}");
    assert!(!dead_token(&report), "{report:?}");
    let failed = client.me().await;
    let report = be::err!(failed)?;
    assert!(!dead_token(&report), "{report:?}");
    let failed = client.list_tasks().await;
    let report = be::err!(failed)?;
    assert!(!dead_token(&report), "{report:?}");

    let (_held, address) = refusing_port()?;
    let closed = format!("http://{address}");
    let failed = Client::new(&closed, TOKEN)?.me().await;
    let report = be::err!(failed)?;
    assert!(!dead_token(&report), "{report:?}");
    Ok(())
}

/// `delete_task` sends `DELETE /api/v1/tasks/{id}` with the bearer token; a 204 and a 404 (already gone) are
/// success, a 403 is OpenTodo's refusal naming the status and its code. Mutations: the wrong method or path; a 404
/// read as a failure; any refusal read as success; the token not sent.
#[tokio::test]
async fn delete_task_moves_to_the_trash_and_a_missing_task_is_gone_already() -> erris::Result<()> {
    let forbidden = json!({ "error": { "code": "forbidden", "message": "not your task" } });
    let (base, requests) = stand_in(vec![
        ("DELETE /api/v1/tasks/t1", Answer { status: StatusCode::NO_CONTENT, body: String::new() }),
        ("DELETE /api/v1/tasks/t3", Answer { status: StatusCode::FORBIDDEN, body: forbidden.to_string() }),
    ])
    .await?;
    let client = Client::new(&base, TOKEN)?;
    client.delete_task("t1").await?;
    client.delete_task("t2").await?;
    let failed = client.delete_task("t3").await;
    let report = be::err!(failed)?;
    let said = format!("{report:?} {report}");
    for part in ["DELETE /api/v1/tasks/t3", "403", "forbidden"] {
        be::contains!(said, part)?;
    }
    be::sure!(!said.contains(TOKEN), "{said}")?;

    let seen = seen(&requests).await;
    let calls: Vec<_> = seen.iter().map(|seen| seen.call.as_str()).collect();
    be::eq!(calls, vec!["DELETE /api/v1/tasks/t1", "DELETE /api/v1/tasks/t2", "DELETE /api/v1/tasks/t3"])?;
    let bearer = format!("Bearer {TOKEN}");
    be::sure!(seen.iter().all(|seen| seen.authorization.as_deref() == Some(bearer.as_str())), "{seen:?}")?;
    Ok(())
}

const DEVICE: &str = "slack-sync-d80e";
const NOW_MS: i64 = 1_797_001_412_732;

/// An export whose `user_prefs` member is `prefs`, beside members `allow_app_link` has no use for.
fn export(prefs: serde_json::Value) -> serde_json::Value {
    json!({ "version": 3, "tasks": [bare_task("t1")], "projects": [], "user_prefs": prefs })
}

/// The person's own preferences row, its list of schemes held as the string `schemes`.
fn my_prefs(schemes: &str) -> serde_json::Value {
    json!([{ "id": "me", "app_link_schemes": schemes, "theme": "dark" }])
}

/// `allow_app_link("slack")` against a stand-in that answers `export` to the read and `sync` to the write; what it
/// returned and what the stand-in saw.
async fn allow_slack(export: serde_json::Value, sync: Answer) -> erris::Result<(erris::Result<bool>, Vec<Seen>)> {
    let (base, requests) = stand_in(vec![("GET /api/v1/export", ok(export)), ("POST /api/v1/sync", sync)]).await?;
    let allowed = Client::new(&base, TOKEN)?.allow_app_link("slack", DEVICE, NOW_MS).await;
    Ok((allowed, seen(&requests).await))
}

/// OpenTodo's answer to a sync that applied the one change.
fn applied() -> Answer {
    ok(json!({ "applied": 1, "rejected": [], "cursor": 12 }))
}

/// Checks that `seen` is the export read and then one sync writing `value` as the person's list, every member as
/// OpenTodo expects it, the op id a fresh UUID v4, both with the bearer token.
fn expect_one_write(seen: &[Seen], value: &str) -> erris::Result<()> {
    let calls: Vec<_> = seen.iter().map(|seen| seen.call.as_str()).collect();
    be::eq!(calls, vec!["GET /api/v1/export", "POST /api/v1/sync"])?;
    let bearer = format!("Bearer {TOKEN}");
    be::sure!(seen.iter().all(|seen| seen.authorization.as_deref() == Some(bearer.as_str())), "{seen:?}")?;
    let write = be::some!(seen.get(1))?;
    let body = be::some!(write.body.clone())?;
    let id = be::some!(body.pointer("/ops/0/id").and_then(serde_json::Value::as_str))?.to_owned();
    be::eq!(uuid::Uuid::parse_str(&id)?.get_version_num(), 4)?;
    let want = json!({
        "device": DEVICE,
        "cursor": 0,
        "features": ["push_only", "invalid_ops"],
        "ops": [{
            "id": id, "entity": "user_prefs", "entityId": "me", "field": "app_link_schemes", "value": value,
            "ts": NOW_MS, "device": DEVICE
        }]
    });
    be::eq!(body, want)?;
    Ok(())
}

/// An empty list, whether the export has no `user_prefs`, no row of `me` (another row's list is not the person's)
/// or the list as `""`, gets one write of exactly `["slack"]`, as a string, and answers `true`. Mutations: a missing
/// member, row or field read as an error or as "write nothing"; `""` parsed as JSON (an error, so no write); the
/// first row read whatever its id; the list sent as an array instead of a string; a member of the op or the body
/// misspelled or dropped (`entityId` as `entity_id`, `ts` not `now_ms`, `features` left out); the same op id each
/// time or one that is not a UUID v4.
#[tokio::test]
async fn allow_app_link_writes_slack_onto_an_empty_list() -> erris::Result<()> {
    let empties = [
        json!({ "version": 3, "tasks": [] }),
        export(json!([{ "id": "someone-else", "app_link_schemes": "[\"zotero\"]" }])),
        export(json!([{ "id": "me", "theme": "dark" }])),
        export(json!([{ "id": "me", "app_link_schemes": null }])),
        export(my_prefs("")),
    ];
    let mut ids = Vec::new();
    for empty in empties {
        let (allowed, seen) = allow_slack(empty.clone(), applied()).await?;
        be::sure!(allowed?, "an empty list was not written: {empty}")?;
        expect_one_write(&seen, "[\"slack\"]")?;
        let write = be::some!(seen.get(1).and_then(|seen| seen.body.clone()))?;
        ids.push(be::some!(write.pointer("/ops/0/id").cloned())?);
    }
    ids.sort_by_key(serde_json::Value::to_string);
    ids.dedup();
    be::len!(ids, 5)?;
    Ok(())
}

/// A list holding other schemes keeps them, in their order, with `slack` appended. Mutations: the list replaced by
/// `["slack"]`; `slack` put first; the list sorted.
#[tokio::test]
async fn allow_app_link_keeps_the_schemes_already_there() -> erris::Result<()> {
    let (allowed, seen) = allow_slack(export(my_prefs("[\"zotero\",\"obsidian\"]")), applied()).await?;
    be::sure!(allowed?, "the write was not taken as done")?;
    expect_one_write(&seen, "[\"zotero\",\"obsidian\",\"slack\"]")?;
    Ok(())
}

/// A list that holds `slack` already answers `true` without a write. Mutations: the scheme written again (a second
/// `slack`, or a sync where none is needed); `true` only for a list where `slack` comes first or last.
#[tokio::test]
async fn allow_app_link_writes_nothing_when_slack_is_there() -> erris::Result<()> {
    for list in ["[\"slack\"]", "[\"zotero\",\"slack\",\"obsidian\"]"] {
        let (allowed, seen) = allow_slack(export(my_prefs(list)), applied()).await?;
        be::sure!(allowed?, "{list} holds slack already")?;
        let calls: Vec<_> = seen.iter().map(|seen| seen.call.as_str()).collect();
        be::eq!(calls, vec!["GET /api/v1/export"])?;
    }
    Ok(())
}

/// A full list (20 entries) answers `false` without a write while 19 still take `slack`; a string that is not a JSON
/// array of strings (an encrypted account's, an object, numbers) answers `false` without a write. Mutations: the limit
/// off by one either way; a full list written anyway; an unreadable list read as empty and overwritten (the person's
/// schemes would be lost) or turned into an error.
#[tokio::test]
async fn allow_app_link_writes_nothing_to_a_full_or_unreadable_list() -> erris::Result<()> {
    let schemes = |count: usize| -> erris::Result<String> {
        let list: Vec<String> = (0..count).map(|n| format!("app{n}")).collect();
        serde_json::to_string(&list).track()
    };
    let (allowed, seen) = allow_slack(export(my_prefs(&schemes(20)?)), applied()).await?;
    be::sure!(!allowed?, "a full list took another scheme")?;
    be::len!(seen, 1)?;

    let mut grown: Vec<String> = (0..19).map(|n| format!("app{n}")).collect();
    grown.push("slack".to_owned());
    let (allowed, seen) = allow_slack(export(my_prefs(&schemes(19)?)), applied()).await?;
    be::sure!(allowed?, "a list of 19 refused a 20th scheme")?;
    expect_one_write(&seen, &serde_json::to_string(&grown)?)?;

    for unreadable in ["v1:aGVsbG8gd29ybGQ=", "{\"slack\":true}", "[1,2]", "[\"zotero\""] {
        let (allowed, seen) = allow_slack(export(my_prefs(unreadable)), applied()).await?;
        be::sure!(!allowed?, "{unreadable} was read as a list")?;
        be::len!(seen, 1)?;
    }
    Ok(())
}

/// A change OpenTodo lists as rejected, a sync that applied nothing and a 400 answer `false`; a 401 is an error that
/// `dead_token` recognises; a 500 is an error naming the call and the status that is not a dead token. Mutations:
/// `rejected` not read (only `applied`), or `applied` not read (only `rejected`); a 400 taken as an error or as done;
/// a 401 swallowed into `false` (the token's death would go unseen); a 500 swallowed into `false`.
#[tokio::test]
async fn allow_app_link_tells_a_refused_write_from_a_failure() -> erris::Result<()> {
    let empty = || export(my_prefs(""));
    let rejected = json!({ "applied": 0, "rejected": [{ "id": "op-1", "reason": "invalid_value" }] });
    let both = json!({ "applied": 1, "rejected": [{ "id": "op-1", "reason": "invalid_value" }] });
    let none = json!({ "applied": 0, "rejected": [] });
    let invalid = json!({ "error": { "code": "invalid_input", "message": "app_link_schemes is not a list" } });
    let bad_request = Answer { status: StatusCode::BAD_REQUEST, body: invalid.to_string() };
    for answer in [ok(rejected), ok(both), ok(none), bad_request] {
        let said = answer.body.clone();
        let (allowed, seen) = allow_slack(empty(), answer).await?;
        be::sure!(!allowed?, "{said} was taken as written")?;
        be::len!(seen, 2)?;
    }

    let unauthorized = json!({ "error": { "code": "unauthorized", "message": "authentication required" } });
    let dead = Answer { status: StatusCode::UNAUTHORIZED, body: unauthorized.to_string() };
    let (allowed, _) = allow_slack(empty(), dead).await?;
    let report = be::err!(allowed)?;
    be::sure!(dead_token(&report), "{report:?}")?;

    let broken = Answer { status: StatusCode::INTERNAL_SERVER_ERROR, body: "{}".into() };
    let (allowed, _) = allow_slack(empty(), broken).await?;
    let report = be::err!(allowed)?;
    be::sure!(!dead_token(&report), "{report:?}")?;
    let said = format!("{report:?} {report}");
    be::sure!(said.contains("POST /api/v1/sync") && said.contains("500"), "{said}")?;
    be::sure!(!said.contains(TOKEN), "{said}")?;
    Ok(())
}

/// OpenTodo's agent access as `GET` and `PUT /me/agent-access` answer it, the person's switch `allow_writes`.
fn agent_access(allow_writes: bool) -> serde_json::Value {
    json!({ "allow_writes": allow_writes, "mcp_enabled": false, "owner_allows_writes": false })
}

/// `allow_agent_changes` against a stand-in that answers `read` to the `GET` and `write` to the `PUT`; what it returned
/// and what the stand-in saw.
async fn allow_agents(read: Answer, write: Answer) -> erris::Result<(erris::Result<bool>, Vec<Seen>)> {
    let (base, requests) =
        stand_in(vec![("GET /api/v1/me/agent-access", read), ("PUT /api/v1/me/agent-access", write)]).await?;
    let allowed = Client::new(&base, TOKEN)?.allow_agent_changes().await;
    Ok((allowed, seen(&requests).await))
}

/// A switch already on answers `true` after the read alone, with the bearer token. Mutations: the `PUT` sent whatever
/// the read said; `allow_writes` not read (or read from `owner_allows_writes`).
#[tokio::test]
async fn allow_agent_changes_writes_nothing_when_the_switch_is_on() -> erris::Result<()> {
    let (allowed, seen) = allow_agents(ok(agent_access(true)), ok(agent_access(true))).await?;
    be::sure!(allowed?, "a switch already on was not taken as on")?;
    let calls: Vec<_> = seen.iter().map(|seen| (seen.call.as_str(), seen.authorization.clone())).collect();
    be::eq!(calls, vec![("GET /api/v1/me/agent-access", Some(format!("Bearer {TOKEN}")))])?;
    Ok(())
}

/// A switch that is off gets one `PUT` of exactly `{"allow_writes":true}` with the bearer token, and the answer is the
/// reply's `allow_writes`: `true` when it took, `false` when OpenTodo still says off. Mutations: a member added to or
/// renamed in the body, `false` sent; the `PUT` taken as done without reading its reply; the wrong method (`PATCH`,
/// `POST`) or path.
#[tokio::test]
async fn allow_agent_changes_turns_the_switch_on_and_reads_the_reply() -> erris::Result<()> {
    for (reply, want) in [(true, true), (false, false)] {
        let (allowed, seen) = allow_agents(ok(agent_access(false)), ok(agent_access(reply))).await?;
        be::eq!(allowed?, want, "reply {reply}")?;
        let calls: Vec<_> = seen.iter().map(|seen| seen.call.as_str()).collect();
        be::eq!(calls, vec!["GET /api/v1/me/agent-access", "PUT /api/v1/me/agent-access"])?;
        let bearer = format!("Bearer {TOKEN}");
        be::sure!(seen.iter().all(|seen| seen.authorization.as_deref() == Some(bearer.as_str())), "{seen:?}")?;
        let write = be::some!(seen.get(1))?;
        be::eq!(write.body.clone(), Some(json!({ "allow_writes": true })))?;
    }
    Ok(())
}

/// A 403 on the read answers `false` without a write, and a 403 on the write answers `false`; a 401 on either call is
/// an error `dead_token` recognises; a 500 is an error naming the call and the status that is not a dead token, and
/// names no token. Mutations: a 403 turned into an error (a demo instance would warn on every start) or into `true`;
/// the write sent after a refused read; a 401 swallowed into `false` (the token's death would go unseen); a 500
/// swallowed into `false`.
#[tokio::test]
async fn allow_agent_changes_tells_a_refusal_from_a_failure() -> erris::Result<()> {
    let forbidden = json!({ "error": { "code": "forbidden", "message": "demo instance" } });
    let refused = || Answer { status: StatusCode::FORBIDDEN, body: forbidden.to_string() };
    let (allowed, seen) = allow_agents(refused(), ok(agent_access(true))).await?;
    be::sure!(!allowed?, "a refused read was taken as on")?;
    be::len!(seen, 1)?;
    let (allowed, seen) = allow_agents(ok(agent_access(false)), refused()).await?;
    be::sure!(!allowed?, "a refused write was taken as on")?;
    be::len!(seen, 2)?;

    let unauthorized = json!({ "error": { "code": "unauthorized", "message": "authentication required" } });
    let dead = || Answer { status: StatusCode::UNAUTHORIZED, body: unauthorized.to_string() };
    for (read, write) in [(dead(), ok(agent_access(true))), (ok(agent_access(false)), dead())] {
        let (allowed, _) = allow_agents(read, write).await?;
        let report = be::err!(allowed)?;
        be::sure!(dead_token(&report), "{report:?}")?;
    }

    let broken = || Answer { status: StatusCode::INTERNAL_SERVER_ERROR, body: "{}".into() };
    for (read, write, call) in [
        (broken(), ok(agent_access(true)), "GET /api/v1/me/agent-access"),
        (ok(agent_access(false)), broken(), "PUT /api/v1/me/agent-access"),
    ] {
        let (allowed, _) = allow_agents(read, write).await?;
        let report = be::err!(allowed)?;
        be::sure!(!dead_token(&report), "{report:?}")?;
        let said = format!("{report:?} {report}");
        be::sure!(said.contains(call) && said.contains("500"), "{said}")?;
        be::sure!(!said.contains(TOKEN), "{said}")?;
    }
    Ok(())
}

const HOOK_URL: &str = "https://sync.example.com/opentodo/hook";
const HOOK_SECRET: &str = "whsec_c2VjcmV0LW9mLXRoZS1ob29r";

/// A webhook as OpenTodo answers it, beside members the client has no use for.
fn webhook_wire(id: &str, enabled: bool) -> serde_json::Value {
    json!({
        "id": id, "url": HOOK_URL, "events": ["task.created", "task.updated"], "enabled": enabled,
        "failure_count": 3, "last_delivery_at": 1_797_001_412_732_i64, "created_at": 1_797_001_412_000_i64
    })
}

fn webhook(id: &str, enabled: bool) -> Webhook {
    Webhook { id: id.into(), url: HOOK_URL.into(), events: vec!["task.created".into(), "task.updated".into()], enabled }
}

/// `create_webhook` sends `POST /api/v1/webhooks` with exactly `{"url","events"}` and the bearer token, reads
/// OpenTodo's 201 answer into the webhook and its secret, and keeps the secret out of `Debug`. Mutations: a member
/// added to or renamed in the body (`enabled`, `event` for `events`); the events reordered; the secret or a member read
/// from the wrong key, or `enabled` defaulted; the secret printed by `Debug`.
#[tokio::test]
async fn create_webhook_sends_url_and_events_and_reads_the_secret_once() -> erris::Result<()> {
    let mut wire = webhook_wire("0b9a2e4c-0000-4000-8000-000000000002", true);
    let object = be::some!(wire.as_object_mut())?;
    object.insert("secret".into(), json!(HOOK_SECRET));
    let (base, requests) = stand_in(vec![("POST /api/v1/webhooks", created(json!({ "webhook": wire })))]).await?;
    let created = Client::new(&base, TOKEN)?.create_webhook(HOOK_URL, &["task.created", "task.updated"]).await?;
    be::eq!(created.webhook, webhook("0b9a2e4c-0000-4000-8000-000000000002", true))?;
    be::eq!(created.secret, HOOK_SECRET)?;
    let debug = format!("{created:?}");
    be::sure!(!debug.contains(HOOK_SECRET) && debug.contains("0b9a2e4c"), "{debug}")?;

    let seen = seen(&requests).await;
    be::len!(seen, 1)?;
    let first = be::some!(seen.into_iter().next())?;
    be::eq!(first.call, "POST /api/v1/webhooks")?;
    be::eq!(first.authorization, Some(format!("Bearer {TOKEN}")))?;
    be::eq!(first.body, Some(json!({ "url": HOOK_URL, "events": ["task.created", "task.updated"] })))?;
    Ok(())
}

/// `webhook` reads an enabled and a disabled webhook from `{"webhook": …}` by `GET /api/v1/webhooks/{id}`, and a 404 is
/// `None`. Mutations: `enabled` ignored or inverted; a 404 read as an error (a removed webhook would never be made
/// again) or as an empty webhook; the wrong path.
#[tokio::test]
async fn webhook_reads_enabled_and_disabled_and_none_when_missing() -> erris::Result<()> {
    let (base, requests) = stand_in(vec![
        ("GET /api/v1/webhooks/w1", ok(json!({ "webhook": webhook_wire("w1", true) }))),
        ("GET /api/v1/webhooks/w2", ok(json!({ "webhook": webhook_wire("w2", false) }))),
    ])
    .await?;
    let client = Client::new(&base, TOKEN)?;
    be::eq!(client.webhook("w1").await?, Some(webhook("w1", true)))?;
    be::eq!(client.webhook("w2").await?, Some(webhook("w2", false)))?;
    be::eq!(client.webhook("w3").await?, None)?;
    let calls = calls(&requests).await;
    be::eq!(calls, vec!["GET /api/v1/webhooks/w1", "GET /api/v1/webhooks/w2", "GET /api/v1/webhooks/w3"])?;
    Ok(())
}

/// `enable_webhook` sends `PATCH /api/v1/webhooks/{id}` with exactly `{"enabled":true}` and answers `true`; a 404
/// answers `false`; a 500 is an error. Mutations: the wrong method or body (`false`, or other members sent); a 404
/// read as an error or as `true`; a refusal read as `false`.
#[tokio::test]
async fn enable_webhook_patches_enabled_and_tells_a_missing_one() -> erris::Result<()> {
    let (base, requests) = stand_in(vec![
        ("PATCH /api/v1/webhooks/w1", ok(json!({ "webhook": webhook_wire("w1", true) }))),
        ("PATCH /api/v1/webhooks/w3", Answer { status: StatusCode::INTERNAL_SERVER_ERROR, body: "{}".into() }),
    ])
    .await?;
    let client = Client::new(&base, TOKEN)?;
    be::sure!(client.enable_webhook("w1").await?, "an enabled webhook answered false")?;
    be::sure!(!client.enable_webhook("w2").await?, "a missing webhook answered true")?;
    let failed = client.enable_webhook("w3").await;
    let report = be::err!(failed)?;
    let said = report.to_string();
    be::sure!(said.contains("PATCH /api/v1/webhooks/w3") && said.contains("500"), "{said}")?;

    let seen = seen(&requests).await;
    let calls: Vec<_> = seen.iter().map(|seen| seen.call.as_str()).collect();
    be::eq!(calls, vec!["PATCH /api/v1/webhooks/w1", "PATCH /api/v1/webhooks/w2", "PATCH /api/v1/webhooks/w3"])?;
    be::sure!(seen.iter().all(|seen| seen.body == Some(json!({ "enabled": true }))), "{seen:?}")?;
    Ok(())
}

/// `delete_webhook` sends `DELETE /api/v1/webhooks/{id}`; a 204 and a 404 are success, a 500 is an error naming the
/// call and the status. Mutations: the wrong method or path; a 404 read as a failure; any refusal read as success.
#[tokio::test]
async fn delete_webhook_takes_a_missing_one_as_gone() -> erris::Result<()> {
    let (base, requests) = stand_in(vec![
        ("DELETE /api/v1/webhooks/w1", Answer { status: StatusCode::NO_CONTENT, body: String::new() }),
        ("DELETE /api/v1/webhooks/w3", Answer { status: StatusCode::INTERNAL_SERVER_ERROR, body: "{}".into() }),
    ])
    .await?;
    let client = Client::new(&base, TOKEN)?;
    client.delete_webhook("w1").await?;
    client.delete_webhook("w2").await?;
    let failed = client.delete_webhook("w3").await;
    let report = be::err!(failed)?;
    let said = report.to_string();
    be::sure!(said.contains("DELETE /api/v1/webhooks/w3") && said.contains("500"), "{said}")?;
    let calls = calls(&requests).await;
    be::eq!(calls, vec!["DELETE /api/v1/webhooks/w1", "DELETE /api/v1/webhooks/w2", "DELETE /api/v1/webhooks/w3"])?;
    Ok(())
}

/// `task` reads a task answered bare and one wrapped as `{"task": …}` by `GET /api/v1/tasks/{id}`, and a 404 is
/// `None`. Mutations: only one of the two shapes read; a 404 read as an error (a deleted task would stall its delivery)
/// or as a task; the wrong path.
#[tokio::test]
async fn task_reads_a_bare_and_a_wrapped_task_and_none_when_missing() -> erris::Result<()> {
    let wrapped = json!({ "task": { "id": "t2", "title": "Wrapped", "created_at": 2, "deleted_at": 5 } });
    let (base, requests) = stand_in(vec![
        ("GET /api/v1/tasks/t1", ok(json!({ "id": "t1", "title": "Bare", "created_at": 1 }))),
        ("GET /api/v1/tasks/t2", ok(wrapped)),
    ])
    .await?;
    let client = Client::new(&base, TOKEN)?;
    let bare = be::some!(client.task("t1").await?)?;
    be::eq!((bare.id.as_str(), bare.title.as_str(), bare.created_at), ("t1", "Bare", 1))?;
    let wrapped = be::some!(client.task("t2").await?)?;
    be::eq!((wrapped.id.as_str(), wrapped.title.as_str(), wrapped.deleted_at), ("t2", "Wrapped", Some(5)))?;
    be::eq!(client.task("t3").await?, None)?;
    let calls = calls(&requests).await;
    be::eq!(calls, vec!["GET /api/v1/tasks/t1", "GET /api/v1/tasks/t2", "GET /api/v1/tasks/t3"])?;
    Ok(())
}

/// An id that is empty, 65 characters long or holds anything but ASCII letters, digits and `-` is an error from every
/// method that puts an id into a path, before any request; 64 characters pass. Mutations: the check dropped from one
/// method; the limit off by one either way; `.`, `/` or `_` let through.
#[tokio::test]
async fn a_bad_id_makes_no_request() -> erris::Result<()> {
    let (base, requests) = stand_in(Vec::new()).await?;
    let client = Client::new(&base, TOKEN)?;
    let long = "a".repeat(65);
    for id in ["../x", "", long.as_str(), "a_b", "a.b", "a b", "тест"] {
        let found = client.webhook(id).await;
        be::sure!(found.is_err(), "webhook {id:?}")?;
        let enabled = client.enable_webhook(id).await;
        be::sure!(enabled.is_err(), "enable_webhook {id:?}")?;
        let deleted = client.delete_webhook(id).await;
        be::sure!(deleted.is_err(), "delete_webhook {id:?}")?;
        let task = client.task(id).await;
        be::sure!(task.is_err(), "task {id:?}")?;
    }
    be::empty!(seen(&requests).await)?;

    let longest = "A-9".repeat(21) + "z";
    be::eq!(client.webhook(&longest).await?, None)?;
    be::eq!(calls(&requests).await, vec![format!("GET /api/v1/webhooks/{longest}")])?;
    Ok(())
}

/// A 401 from each new method is an error `dead_token` recognises. Mutations: a 401 swallowed into `None`, `false` or
/// success (a 404-style shortcut taken for any refusal); the status lost on the way out.
#[tokio::test]
async fn a_401_from_each_webhook_and_task_method_is_a_dead_token() -> erris::Result<()> {
    let unauthorized = json!({ "error": { "code": "unauthorized", "message": "authentication required" } });
    let dead = Answer { status: StatusCode::UNAUTHORIZED, body: unauthorized.to_string() };
    let (base, _) = stand_in(vec![
        ("POST /api/v1/webhooks", dead.clone()),
        ("GET /api/v1/webhooks/w1", dead.clone()),
        ("PATCH /api/v1/webhooks/w1", dead.clone()),
        ("DELETE /api/v1/webhooks/w1", dead.clone()),
        ("GET /api/v1/tasks/t1", dead),
    ])
    .await?;
    let client = Client::new(&base, TOKEN)?;
    let created = client.create_webhook(HOOK_URL, &["task.updated"]).await;
    let report = be::err!(created)?;
    be::sure!(dead_token(&report), "create_webhook: {report:?}")?;
    let found = client.webhook("w1").await;
    let report = be::err!(found)?;
    be::sure!(dead_token(&report), "webhook: {report:?}")?;
    let enabled = client.enable_webhook("w1").await;
    let report = be::err!(enabled)?;
    be::sure!(dead_token(&report), "enable_webhook: {report:?}")?;
    let deleted = client.delete_webhook("w1").await;
    let report = be::err!(deleted)?;
    be::sure!(dead_token(&report), "delete_webhook: {report:?}")?;
    let task = client.task("t1").await;
    let report = be::err!(task)?;
    be::sure!(dead_token(&report), "task: {report:?}")?;
    Ok(())
}

/// `rewrite_task` sends the title, the description and `null` for the project and the section, every member present,
/// and reads the task OpenTodo answers; an absent description is sent as `""`, which clears it. An origin is sent
/// whole when there is one, and its member left out when there is none. Mutations: a member left out (the task would
/// keep its project or section, or its old description), `null` sent for a cleared description, the origin dropped,
/// `null` sent for an absent origin (OpenTodo would clear it), the answer not read, an id put into the path unchecked.
#[tokio::test]
async fn rewrite_task_sends_every_member_and_moves_the_task_to_the_inbox() -> erris::Result<()> {
    let answer = json!({ "id": "t1", "title": "New", "description": "Body", "project_id": null, "created_at": 1 });
    let (base, requests) = stand_in(vec![("PATCH /api/v1/tasks/t1", ok(answer))]).await?;
    let client = Client::new(&base, TOKEN)?;
    let rewrite = Rewrite { title: "New".into(), description: Some("Body".into()), origin: None };
    let task = client.rewrite_task("t1", &rewrite).await?;
    be::eq!(
        (task.title.as_str(), task.description.as_deref(), task.project_id.as_deref()),
        ("New", Some("Body"), None)
    )?;
    client.rewrite_task("t1", &Rewrite { title: "Bare".into(), description: None, origin: None }).await?;
    let origin = Origin {
        kind: "url".into(),
        provider: Some("slack".into()),
        id: None,
        url: Some("slack://channel?team=T1&id=C1&message=1.2".into()),
    };
    client.rewrite_task("t1", &Rewrite { title: "Linked".into(), description: None, origin: Some(origin) }).await?;
    let wrong = client.rewrite_task("../t1", &Rewrite { title: "x".into(), description: None, origin: None }).await;
    be::sure!(wrong.is_err(), "an unchecked id")?;

    let seen = seen(&requests).await;
    be::sure!(seen.iter().all(|seen| seen.call == "PATCH /api/v1/tasks/t1"), "{seen:?}")?;
    let bodies: Vec<_> = seen.into_iter().map(|seen| seen.body).collect();
    let want = vec![
        Some(json!({ "title": "New", "description": "Body", "project_id": null, "section_id": null })),
        Some(json!({ "title": "Bare", "description": "", "project_id": null, "section_id": null })),
        Some(json!({
            "title": "Linked",
            "description": "",
            "project_id": null,
            "section_id": null,
            "origin": { "kind": "url", "provider": "slack", "url": "slack://channel?team=T1&id=C1&message=1.2" },
        })),
    ];
    be::eq!(bodies, want)?;
    Ok(())
}

/// A 401 to `rewrite_task` is an error `dead_token` recognises, and a 403 is not. Mutations: the refusal swallowed,
/// the status lost on the way out, every refusal read as a dead token.
#[tokio::test]
async fn a_401_to_rewrite_task_is_a_dead_token() -> erris::Result<()> {
    let unauthorized = json!({ "error": { "code": "unauthorized", "message": "authentication required" } });
    let forbidden = json!({ "error": { "code": "forbidden", "message": "not yours" } });
    let (base, _) = stand_in(vec![
        ("PATCH /api/v1/tasks/t1", Answer { status: StatusCode::UNAUTHORIZED, body: unauthorized.to_string() }),
        ("PATCH /api/v1/tasks/t2", Answer { status: StatusCode::FORBIDDEN, body: forbidden.to_string() }),
    ])
    .await?;
    let client = Client::new(&base, TOKEN)?;
    let rewrite = Rewrite { title: "New".into(), description: None, origin: None };
    let report = be::err!(client.rewrite_task("t1", &rewrite).await)?;
    be::sure!(dead_token(&report), "{report:?}")?;
    let report = be::err!(client.rewrite_task("t2", &rewrite).await)?;
    be::sure!(!dead_token(&report), "{report:?}")?;
    Ok(())
}

/// An address that refuses every connection for as long as the socket lives: bound, so no other test can be handed
/// its port, and never listening, so a connection is refused at once. A port bound and dropped instead can be handed
/// to another test's stand-in in between, which then answers the request meant to fail.
fn refusing_port() -> erris::Result<(tokio::net::TcpSocket, std::net::SocketAddr)> {
    let socket = tokio::net::TcpSocket::new_v4()?;
    socket.bind(std::net::SocketAddr::from(([127, 0, 0, 1], 0)))?;
    let address = socket.local_addr()?;
    Ok((socket, address))
}
