//! A world for the tests of the commands and the watch: stand-ins for Slack and OpenTodo that keep state between
//! requests (to-dos, tasks, what the next update is answered), a store of its own (`just test-db`), and the fleet and
//! commands under test against them.

use crate::commands::Commands;
use crate::config::Zone;
use crate::fleet::{Clock, Fleet, Settings};
use crate::test_support::{Log, Seen, fresh_store, paced_stand_in, requests};
use axum::http::{Method, StatusCode};
use erris::prelude::*;
use jiff::civil;
use jiff::tz::TimeZone;
use serde_json::{Value, json};
use slack::Incoming;
use sqlx::PgPool;
use std::sync::atomic::AtomicI64;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use store::{Connection, NewConnection, Store};

/// The origin people open OpenTodo at in these tests.
pub const ORIGIN: &str = "https://todo.example.com";

/// What Slack answers `todos.update`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateAnswer {
    Took,
    Refused(&'static str),
    Http500,
}

/// The stand-ins' state, changed by the requests and by the test.
pub struct World {
    /// Every to-do Slack lists, as Slack sends them.
    pub todos: Vec<Value>,
    /// Every task OpenTodo holds, as OpenTodo sends them.
    pub tasks: Vec<Value>,
    pub update: UpdateAnswer,
    /// Slack answers `todos.list` with HTTP 429.
    pub listing_limited: bool,
    /// Slack refuses every token as revoked.
    pub slack_dead: bool,
    /// OpenTodo refuses a `PATCH` or `DELETE` of a task with this status.
    pub task_refusal: Option<StatusCode>,
    created: i64,
}

type Shared = Arc<Mutex<World>>;

fn lock(world: &Shared) -> MutexGuard<'_, World> {
    world.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A to-do Slack lists; `message` is the channel and timestamp of a saved message.
pub fn todo(id: &str, status: &str, title: &str, message: Option<(&str, &str)>) -> Value {
    match message {
        Some((channel, ts)) => {
            json!({
                "id": id, "title": title, "status": status, "date_created": 1, "source_type": "message",
                "channel_id": channel, "message_ts": ts
            })
        }
        None => json!({ "id": id, "title": title, "status": status, "date_created": 1, "source_type": "manual" }),
    }
}

/// A task of this service's own whose origin names `origin_id`.
pub fn task(id: &str, title: &str, origin_id: &str, completed_at: Option<i64>) -> Value {
    json!({
        "id": id, "title": title, "created_at": 1, "completed_at": completed_at,
        "origin": { "kind": "import", "provider": "slack", "id": origin_id }
    })
}

fn slack_answer(world: &Shared, seen: &Seen) -> (StatusCode, Value) {
    let world = lock(world);
    let revoked = (StatusCode::OK, json!({ "ok": false, "error": "token_revoked" }));
    let method = seen.path.rsplit('/').next().unwrap_or_default();
    if seen.path.starts_with("/hooks/") {
        return (StatusCode::OK, json!({ "ok": true }));
    }
    if world.slack_dead && method != "chat.postMessage" {
        return revoked;
    }
    match method {
        "todos.list" if world.listing_limited => (StatusCode::TOO_MANY_REQUESTS, json!({ "ok": false })),
        "todos.list" => (StatusCode::OK, json!({ "ok": true, "todos": world.todos })),
        "todos.update" => {
            match world.update {
                UpdateAnswer::Took => {
                    let id = seen.body.get("todo_id").cloned().unwrap_or(Value::Null);
                    let todo = json!({ "id": id, "status": "completed", "date_created": 1, "source_type": "manual" });
                    (StatusCode::OK, json!({ "ok": true, "todo": todo }))
                }
                UpdateAnswer::Refused(code) => (StatusCode::OK, json!({ "ok": false, "error": code })),
                UpdateAnswer::Http500 => (StatusCode::INTERNAL_SERVER_ERROR, json!({ "ok": false })),
            }
        }
        "chat.getPermalink" => {
            let channel = seen.param("channel").unwrap_or_default();
            let ts = seen.param("message_ts").unwrap_or_default().replace('.', "");
            (
                StatusCode::OK,
                json!({ "ok": true, "permalink": format!("https://x.slack.com/archives/{channel}/p{ts}") }),
            )
        }
        "users.info" => (StatusCode::OK, json!({ "ok": false, "error": "user_not_found" })),
        "chat.postMessage" => (StatusCode::OK, json!({ "ok": true, "channel": "D1", "ts": "1.2" })),
        _ => (StatusCode::NOT_FOUND, json!({ "ok": false, "error": "unknown_method" })),
    }
}

fn opentodo_answer(world: &Shared, seen: &Seen) -> (StatusCode, Value) {
    let mut world = lock(world);
    let not_found = (StatusCode::NOT_FOUND, json!({ "error": { "code": "not_found", "message": "no such task" } }));
    if seen.path == "/api/v1/tasks" && seen.method == Method::GET {
        return (StatusCode::OK, json!({ "tasks": world.tasks }));
    }
    if seen.path == "/api/v1/me" {
        return (StatusCode::OK, json!({ "user": { "id": "O7", "email": "new@example.com", "name": "New" } }));
    }
    if seen.path == "/api/v1/tasks" && seen.method == Method::POST {
        world.created += 1;
        let mut made = seen.body.clone();
        let fields = made.as_object_mut();
        if let Some(fields) = fields {
            fields.insert("id".to_owned(), json!(format!("k{}", world.created)));
            fields.insert("created_at".to_owned(), json!(world.created));
        }
        world.tasks.push(made.clone());
        return (StatusCode::CREATED, made);
    }
    let Some(id) = seen.path.strip_prefix("/api/v1/tasks/") else { return not_found };
    if let Some(status) = world.task_refusal {
        return (status, json!({ "error": { "code": "forbidden", "message": "not yours" } }));
    }
    let found = world.tasks.iter_mut().find(|task| task.get("id").and_then(Value::as_str) == Some(id));
    let task = found.and_then(Value::as_object_mut);
    let Some(task) = task else { return not_found };
    if seen.method == Method::DELETE {
        task.insert("deleted_at".to_owned(), json!(9));
        return (StatusCode::NO_CONTENT, Value::Null);
    }
    if let Some(completed_at) = seen.body.get("completed_at") {
        task.insert("completed_at".to_owned(), completed_at.clone());
    }
    (StatusCode::OK, Value::Object(task.clone()))
}

/// A fresh store, the fleet and commands under test, the stand-ins, their logs and their world.
pub struct Rig {
    pub store: Store,
    pub pool: PgPool,
    pub fleet: Arc<Fleet>,
    pub commands: Commands,
    pub clock: Clock,
    pub progress: Arc<AtomicI64>,
    pub slack: Log,
    pub opentodo: Log,
    pub world: Shared,
    /// Slack's Web API on the stand-in.
    pub slack_api: String,
    /// OpenTodo on the stand-in.
    pub opentodo_base: String,
    slack_base: String,
}

/// A rig whose full passes start at least `cooldown` apart.
pub async fn rig(cooldown: Duration) -> erris::Result<Rig> {
    paced_rig(cooldown, Duration::ZERO).await
}

/// [`rig`] with OpenTodo answering each request `pace` after it arrived.
pub async fn paced_rig(cooldown: Duration, pace: Duration) -> erris::Result<Rig> {
    let (store, pool) = fresh_store().await?;
    let world: Shared = Arc::new(Mutex::new(World {
        todos: Vec::new(),
        tasks: Vec::new(),
        update: UpdateAnswer::Took,
        listing_limited: false,
        slack_dead: false,
        task_refusal: None,
        created: 0,
    }));
    let slack_world = Arc::clone(&world);
    let (slack_base, slack) =
        paced_stand_in(move |seen: &Seen| slack_answer(&slack_world, seen), Duration::ZERO).await?;
    let opentodo_world = Arc::clone(&world);
    let (opentodo_base, opentodo) =
        paced_stand_in(move |seen: &Seen| opentodo_answer(&opentodo_world, seen), pace).await?;
    let api = format!("{slack_base}/api");
    let slack_api = api.clone();
    let app = Arc::new(slack::App::new(&api, &format!("{slack_base}/authorize"), "cid", "secret", Some("xoxb-bot"))?);
    let progress = Arc::new(AtomicI64::new(0));
    let clock = Clock::default();
    let fleet = Arc::new(Fleet::new(
        Settings {
            slack_api_url: api,
            opentodo_url: opentodo_base.clone(),
            zone: Zone { tz: TimeZone::UTC, name: "UTC".to_owned(), default_time: civil::time(9, 0, 0, 0) },
            dry_run: false,
            cooldown,
        },
        Arc::clone(&progress),
        clock.clone(),
    ));
    let commands = Commands::new(Arc::clone(&fleet), store.clone(), app, ORIGIN);
    Ok(Rig {
        store,
        pool,
        fleet,
        commands,
        clock,
        progress,
        slack,
        opentodo,
        world,
        slack_api,
        opentodo_base,
        slack_base,
    })
}

impl Rig {
    pub fn world(&self) -> MutexGuard<'_, World> {
        lock(&self.world)
    }

    /// An active connection of `slack_user` to `opentodo_user`.
    pub async fn connect(&self, slack_user: &str, opentodo_user: &str) -> erris::Result<Connection> {
        self.store
            .upsert_connection(&NewConnection {
                slack_user_id: slack_user.to_owned(),
                slack_team_id: "T1".to_owned(),
                slack_token: format!("xoxp-secret-{slack_user}"),
                opentodo_user_id: opentodo_user.to_owned(),
                opentodo_token: format!("ot-secret-{opentodo_user}"),
            })
            .await
    }

    /// The reply address Slack hands with a shortcut or a button, on the stand-in.
    pub fn response_url(&self) -> String {
        format!("{}/hooks/T1/reply", self.slack_base)
    }

    pub fn message_shortcut(&self, callback_id: &str, user: &str, ts: &str, text: &str) -> Incoming {
        Incoming::MessageShortcut {
            callback_id: callback_id.to_owned(),
            user_id: user.to_owned(),
            team_id: "T1".to_owned(),
            channel_id: "C1".to_owned(),
            message_ts: ts.to_owned(),
            text: text.to_owned(),
            response_url: self.response_url(),
        }
    }

    pub fn button(&self, action_id: &str, user: &str, task_id: &str) -> Incoming {
        Incoming::Button {
            action_id: action_id.to_owned(),
            value: task_id.to_owned(),
            user_id: user.to_owned(),
            team_id: "T1".to_owned(),
            response_url: Some(self.response_url()),
        }
    }

    /// Requests to Slack's Web API method `method`.
    pub fn slack_calls(&self, method: &str) -> Vec<Seen> {
        let path = format!("/api/{method}");
        requests(&self.slack).into_iter().filter(|seen| seen.path == path).collect()
    }

    /// The replies sent to the reply address, in order.
    pub fn replies(&self) -> Vec<Seen> {
        requests(&self.slack).into_iter().filter(|seen| seen.path.starts_with("/hooks/")).collect()
    }

    pub async fn active(&self) -> erris::Result<Vec<i64>> {
        Ok(self.store.active_connections().await?.into_iter().map(|connection| connection.id).collect())
    }

    pub async fn reason(&self, id: i64) -> erris::Result<Option<String>> {
        let (reason,): (Option<String>,) = sqlx::query_as("SELECT disabled_reason FROM connection WHERE id = $1")
            .bind(id)
            .fetch_one(&self.pool)
            .await?;
        Ok(reason)
    }
}

/// Waits until `check` holds, at most 5 s; whether it held.
pub async fn until(mut check: impl FnMut() -> bool) -> bool {
    let mut waited = 0;
    while !check() && waited < 100 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        waited += 1;
    }
    check()
}

/// The text of a reply or a direct message.
pub fn text(seen: &Seen) -> &str {
    seen.body.get("text").and_then(Value::as_str).unwrap_or_default()
}

/// The buttons of a reply or a direct message: `(label, action_id, value or url)`.
pub fn buttons(seen: &Seen) -> Vec<(String, String, String)> {
    let blocks = seen.body.get("blocks").and_then(Value::as_array).cloned().unwrap_or_default();
    let field = |value: &Value, name: &str| value.get(name).and_then(Value::as_str).unwrap_or_default().to_owned();
    blocks
        .iter()
        .filter_map(|block| block.get("elements").and_then(Value::as_array))
        .flatten()
        .map(|button| {
            let label = button.get("text").map(|text| field(text, "text")).unwrap_or_default();
            let target = button.get("url").map_or_else(|| field(button, "value"), |_| field(button, "url"));
            (label, field(button, "action_id"), target)
        })
        .collect()
}

/// `(label, action_id, value or url)` of a button, for comparing with [`buttons`].
pub fn button(label: &str, action_id: &str, target: &str) -> (String, String, String) {
    (label.to_owned(), action_id.to_owned(), target.to_owned())
}
