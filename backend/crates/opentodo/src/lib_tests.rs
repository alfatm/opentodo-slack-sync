//! Unit tests for the client: each method against a loopback stand-in for OpenTodo that records what it was sent and
//! answers as scripted.

use crate::{Account, Client, User, dead_token};
use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use erris::be;
use erris::prelude::*;
use model::{Due, NewTask, Origin, Task, TaskPatch};
use serde_json::json;
use std::collections::{BTreeMap, HashMap};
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
/// `null`, and one that carries them all, keeping only the string field. Mutations: the query dropped; any optional
/// member made required; a member read from the wrong key; a number field value kept (or stringified); an unknown
/// member of `origin` refused; the trailing slash of the address doubled into the path.
#[tokio::test]
async fn list_tasks_reads_tombstones_with_members_absent_null_and_present() -> erris::Result<()> {
    let full = json!({
        "id": "t3", "title": "From slack", "project_id": "p1",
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
        "id": "t2", "title": null, "project_id": null, "due": null, "completed_at": null, "deleted_at": null,
        "origin": null, "fields": null, "created_at": 2
    });
    let (base, requests) =
        stand_in(vec![("GET /api/v1/tasks", ok(json!({ "tasks": [bare_task("t1"), nulls, full] })))]).await?;
    let tasks = Client::new(&format!("{base}/"), TOKEN)?.list_tasks().await?;

    let absent = |id: &str, created_at| {
        Task {
            id: id.into(),
            title: String::new(),
            project_id: None,
            due: None,
            completed_at: None,
            deleted_at: None,
            created_at,
            origin: None,
            fields: BTreeMap::new(),
        }
    };
    let present = Task {
        id: "t3".into(),
        title: "From slack".into(),
        project_id: Some("p1".into()),
        due: Some(Due { date: "2026-12-12".into(), time: Some("10:30".into()), tz: Some("Europe/Moscow".into()) }),
        completed_at: Some(1_765_500_000_000),
        deleted_at: Some(1_797_001_412_808),
        created_at: 1_797_001_412_732,
        origin: Some(slack_origin()),
        fields: BTreeMap::from([("f-text".into(), "pending 1765524600".into())]),
    };
    assert_eq!(tasks, vec![absent("t1", 1), absent("t2", 2), present]);

    let seen = seen(&requests).await;
    be::len!(seen, 1)?;
    let first = be::some!(seen.into_iter().next())?;
    assert_eq!(first.call, "GET /api/v1/tasks");
    assert_eq!(first.query.as_deref(), Some("include_deleted=true"));
    Ok(())
}

/// `patch_task` sends `Some(None)` as an explicit `null`, leaves out every outer `None`, sends `fields` as the
/// partial object given and leaves it out when empty; an empty patch makes no request. Mutations: `Some(None)` left
/// out (or `None` sent as `null`); `fields` sent when empty; the empty-patch guard removed (the stand-in then sees a
/// third request) or made to refuse a patch that only sets `fields`.
#[tokio::test]
async fn patch_task_sends_null_for_a_clear_and_only_what_changed() -> erris::Result<()> {
    let (base, requests) = stand_in(vec![("PATCH /api/v1/tasks/t1", ok(bare_task("t1")))]).await?;
    let client = Client::new(&base, TOKEN)?;

    let reopen =
        TaskPatch { completed_at: Some(None), due: None, fields: BTreeMap::from([("f1".into(), "pending 5".into())]) };
    let task = client.patch_task("t1", &reopen).await?;
    assert_eq!(task.id, "t1");

    let due = Due { date: "2026-12-12".into(), time: None, tz: None };
    let reschedule = TaskPatch { completed_at: Some(Some(7)), due: Some(Some(due)), fields: BTreeMap::new() };
    client.patch_task("t1", &reschedule).await?;

    let clear_due = TaskPatch { completed_at: None, due: Some(None), fields: BTreeMap::new() };
    client.patch_task("t1", &clear_due).await?;

    let empty = client.patch_task("t1", &TaskPatch::default()).await;
    let report = be::err!(empty)?;
    assert!(report.to_string().contains("empty patch"), "{report}");

    let seen = seen(&requests).await;
    let bodies: Vec<_> = seen.iter().map(|seen| seen.body.clone()).collect();
    let want = vec![
        Some(json!({ "completed_at": null, "fields": { "f1": "pending 5" } })),
        Some(json!({ "completed_at": 7, "due": { "date": "2026-12-12" } })),
        Some(json!({ "due": null })),
    ];
    assert_eq!(bodies, want);
    assert!(seen.iter().all(|seen| seen.call == "PATCH /api/v1/tasks/t1"), "{seen:?}");
    Ok(())
}

/// `create_task` sends the title, the project, the origin and the fields, leaves `due` out when `None` and `fields`
/// out when empty, and reads OpenTodo's 201 answer. Mutations: `due` sent as `null`; `origin` or `fields` left out;
/// `fields` sent when empty; a 201 taken for a refusal.
#[tokio::test]
async fn create_task_leaves_out_what_is_unset() -> erris::Result<()> {
    let answer = json!({ "id": "t9", "title": "From slack", "project_id": "p1", "created_at": 3 });
    let (base, requests) = stand_in(vec![("POST /api/v1/tasks", created(answer))]).await?;
    let client = Client::new(&base, TOKEN)?;
    let new = NewTask {
        title: "From slack".into(),
        description: None,
        project_id: "p1".into(),
        due: None,
        origin: slack_origin(),
        fields: BTreeMap::from([("f1".into(), "pending 1".into())]),
    };
    let task = client.create_task(&new).await?;
    assert_eq!((task.id.as_str(), task.project_id.as_deref()), ("t9", Some("p1")));
    let want = json!({
        "title": "From slack", "project_id": "p1",
        "origin": { "kind": "import", "provider": "slack", "id": "bWVz", "url": "https://x.slack.com/archives/C1/p1" },
        "fields": { "f1": "pending 1" }
    });
    assert_eq!(only_body(&requests).await?, want);

    let (base, requests) = stand_in(vec![("POST /api/v1/tasks", created(bare_task("t10")))]).await?;
    let due = Due { date: "2026-12-12".into(), time: Some("10:30".into()), tz: Some("Europe/Moscow".into()) };
    let dated = NewTask { due: Some(due), description: Some("all of it".into()), fields: BTreeMap::new(), ..new };
    Client::new(&base, TOKEN)?.create_task(&dated).await?;
    let body = only_body(&requests).await?;
    assert_eq!(body.get("due"), Some(&json!({ "date": "2026-12-12", "time": "10:30", "tz": "Europe/Moscow" })));
    assert_eq!(body.get("fields"), None);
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
    let patch = TaskPatch { fields: BTreeMap::from([("f1".into(), "x".into())]), ..TaskPatch::default() };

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

/// `ensure_project` answers an existing live project of exactly that name without creating one, passes over a
/// project in the Trash and creates, and of two live ones takes the oldest. Mutations: a create although one exists;
/// a project in the Trash counted live; the name matched ignoring case; the first match (or the smallest id) taken
/// instead of the oldest.
#[tokio::test]
async fn ensure_project_reuses_the_oldest_live_one_and_creates_otherwise() -> erris::Result<()> {
    let create = ("POST /api/v1/projects", created(json!({ "id": "p-new", "name": "Slack" })));

    let projects = json!({ "projects": [
        { "id": "p-lower", "name": "slack", "created_at": 1 },
        { "id": "p1", "name": "Slack", "created_at": 5, "archived": false }
    ] });
    let (base, requests) = stand_in(vec![("GET /api/v1/projects", ok(projects)), create.clone()]).await?;
    assert_eq!(Client::new(&base, TOKEN)?.ensure_project("Slack").await?, "p1");
    assert_eq!(calls(&requests).await, vec!["GET /api/v1/projects"]);

    let projects = json!({ "projects": [{ "id": "p-gone", "name": "Slack", "created_at": 1, "deleted_at": 9 }] });
    let (base, requests) = stand_in(vec![("GET /api/v1/projects", ok(projects)), create.clone()]).await?;
    assert_eq!(Client::new(&base, TOKEN)?.ensure_project("Slack").await?, "p-new");
    let seen = seen(&requests).await;
    let bodies: Vec<_> = seen.iter().map(|seen| (seen.call.as_str(), seen.body.clone())).collect();
    assert_eq!(
        bodies,
        vec![("GET /api/v1/projects", None), ("POST /api/v1/projects", Some(json!({ "name": "Slack" })))]
    );

    let projects = json!({ "projects": [
        { "id": "a-younger", "name": "Slack", "created_at": 20 },
        { "id": "b-older", "name": "Slack", "created_at": 10 }
    ] });
    let (base, requests) = stand_in(vec![("GET /api/v1/projects", ok(projects)), create]).await?;
    assert_eq!(Client::new(&base, TOKEN)?.ensure_project("Slack").await?, "b-older");
    assert_eq!(calls(&requests).await, vec!["GET /api/v1/projects"]);
    Ok(())
}

/// `ensure_text_field` answers the live global text field of that name without creating one; creates a global text
/// field when no live field has the name, a field in the Trash not counting; and refuses, creating nothing, when the
/// live field of that name is project-scoped or of another type. Mutations: a create although one exists; the type
/// or the scope not checked (the foreign field reused); a foreign field passed over and a second one created; a field
/// in the Trash counted live; the create's body without `type` or `workspace_id`.
#[tokio::test]
async fn ensure_text_field_reuses_creates_and_refuses_a_foreign_one() -> erris::Result<()> {
    let name = "Slack sync";
    let create = ("POST /api/v1/fields", created(json!({ "id": "f-new", "name": name, "type": "text" })));
    let global_text = json!({ "id": "f1", "name": name, "type": "text", "workspace_id": "*", "created_at": 1 });

    let fields =
        json!({ "fields": [{ "id": "f0", "name": "Other", "type": "text", "workspace_id": "*" }, global_text] });
    let (base, requests) = stand_in(vec![("GET /api/v1/fields", ok(fields)), create.clone()]).await?;
    assert_eq!(Client::new(&base, TOKEN)?.ensure_text_field(name).await?, "f1");
    assert_eq!(calls(&requests).await, vec!["GET /api/v1/fields"]);

    let want_create = json!({ "name": name, "type": "text", "workspace_id": "*" });
    for fields in [
        json!({ "fields": [] }),
        json!({ "fields": [{ "id": "f-gone", "name": name, "type": "text", "workspace_id": "*", "deleted_at": 9 }] }),
    ] {
        let (base, requests) = stand_in(vec![("GET /api/v1/fields", ok(fields)), create.clone()]).await?;
        assert_eq!(Client::new(&base, TOKEN)?.ensure_text_field(name).await?, "f-new");
        let seen = seen(&requests).await;
        let bodies: Vec<_> = seen.iter().map(|seen| (seen.call.as_str(), seen.body.clone())).collect();
        assert_eq!(bodies, vec![("GET /api/v1/fields", None), ("POST /api/v1/fields", Some(want_create.clone()))]);
    }

    for foreign in [
        json!({ "id": "f-scoped", "name": name, "type": "text", "project_id": "p1" }),
        json!({ "id": "f-number", "name": name, "type": "number", "workspace_id": "*" }),
    ] {
        let fields = json!({ "fields": [foreign] });
        let (base, requests) = stand_in(vec![("GET /api/v1/fields", ok(fields)), create.clone()]).await?;
        let refused = Client::new(&base, TOKEN)?.ensure_text_field(name).await;
        let report = be::err!(refused)?;
        let said = report.to_string();
        assert!(said.contains(name) && said.contains("not a global text field"), "{said}");
        assert_eq!(calls(&requests).await, vec!["GET /api/v1/fields"]);
    }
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

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let closed = format!("http://{}", listener.local_addr()?);
    drop(listener);
    let failed = Client::new(&closed, TOKEN)?.me().await;
    let report = be::err!(failed)?;
    assert!(!dead_token(&report), "{report:?}");
    Ok(())
}
