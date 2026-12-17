//! A world for the tests of the commands and the watch: stand-ins for Slack and OpenTodo that keep state between
//! requests (to-dos, tasks, what the next update is answered), a store of its own (`just test-db`), and the fleet and
//! commands under test against them.

use crate::commands::Commands;
use crate::config::Zone;
use crate::fleet::{CONTINUE_AFTER, Clock, Fleet, Settings};
use crate::metrics::Metrics;
use crate::test_support::{Log, Seen, fresh_store, paced_stand_in, requests};
use axum::http::{Method, StatusCode};
use erris::prelude::*;
use jiff::civil;
use jiff::tz::TimeZone;
use serde_json::{Value, json};
use slack::Incoming;
use sqlx::PgPool;
use std::collections::{BTreeMap, BTreeSet};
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
    /// The Slack users whose `todos.list` Slack answers with HTTP 500.
    pub broken_listings: BTreeSet<String>,
    /// The to-dos `todos.list` sends a page, each page naming the next; 0 sends them all in one.
    pub page_size: usize,
    /// Slack refuses every token as revoked.
    pub slack_dead: bool,
    /// OpenTodo refuses a `PATCH` or `DELETE` of a task with this status.
    pub task_refusal: Option<StatusCode>,
    /// The authors of messages by timestamp, as Slack's `conversations.history` sends a message (`{"user": "UA"}`,
    /// `{"username": "Jira"}`); a message not here is in neither the history nor a thread.
    pub authors: BTreeMap<String, Value>,
    /// The timestamps whose `conversations.history` Slack answers with HTTP 429.
    pub limited: BTreeSet<String>,
    /// The timestamps whose `conversations.history` Slack answers `internal_error`.
    pub failing: BTreeSet<String>,
    /// The timestamps whose `conversations.history` Slack answers with HTTP 500.
    pub broken: BTreeSet<String>,
    /// The conversations `conversations.info` names, by id, as Slack sends them (`{"name": "general"}`); one with
    /// `members` is a direct conversation, answered with the member who is not the asker. Any other is
    /// `channel_not_found`.
    pub channels: BTreeMap<String, Value>,
    /// The names `users.info` gives, by user id; any other is `user_not_found`.
    pub users: BTreeMap<String, String>,
    /// Slack answers every `users.info` with this status and, with `ok: false`, this code.
    pub users_refusal: Option<(StatusCode, &'static str)>,
    /// The person's `app_link_schemes` as OpenTodo's export holds it: a JSON array in a string, `""` for none.
    pub app_link_schemes: String,
    /// OpenTodo's export fails with HTTP 500.
    pub export_fails: bool,
    /// The person's webhooks OpenTodo holds, by id, as it sends them (`{"id","url","events","enabled"}`); one made is
    /// `w<n>`, its secret `whsec_<n>`.
    pub webhooks: BTreeMap<String, Value>,
    /// OpenTodo refuses every request on `/api/v1/webhooks` with this status and `code`.
    pub webhook_refusal: Option<(StatusCode, &'static str)>,
    /// The OpenTodo tokens whose person has the switch on that lets AI assistants change their tasks, as
    /// `/api/v1/me/agent-access` holds it.
    pub agent_writes: BTreeSet<String>,
    /// OpenTodo refuses every request on `/api/v1/me/agent-access` with this status.
    pub agent_refusal: Option<StatusCode>,
    created: i64,
}

type Shared = Arc<Mutex<World>>;

fn lock(world: &Shared) -> MutexGuard<'_, World> {
    world.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A to-do Slack lists; `message` is the channel and timestamp of a saved message, whose web address is that of
/// [`permalink`].
pub fn todo(id: &str, status: &str, title: &str, message: Option<(&str, &str)>) -> Value {
    match message {
        Some((channel, ts)) => {
            json!({
                "id": id, "title": title, "status": status, "date_created": 1, "source_type": "message",
                "channel_id": channel, "message_ts": ts, "permalink": permalink(channel, ts)
            })
        }
        None => json!({ "id": id, "title": title, "status": status, "date_created": 1, "source_type": "manual" }),
    }
}

/// A task of this service's own whose origin names `origin_id`; under a message's key it has the message's web
/// address, as the service writes it.
pub fn task(id: &str, title: &str, origin_id: &str, completed_at: Option<i64>) -> Value {
    let message = origin_id.strip_prefix("message:").and_then(|rest| rest.split_once(':'));
    let mut origin = json!({ "kind": "import", "provider": "slack", "id": origin_id });
    if let (Some((channel, ts)), Some(fields)) = (message, origin.as_object_mut()) {
        fields.insert("url".to_owned(), json!(permalink(channel, ts)));
    }
    json!({ "id": id, "title": title, "created_at": 1, "completed_at": completed_at, "origin": origin })
}

/// `task` in a project, worded as an earlier version worded it: the title `Slack: <title>` and an old description.
pub fn old_task(id: &str, title: &str, origin_id: &str) -> Value {
    let mut old = task(id, &format!("Slack: {title}"), origin_id, None);
    if let Some(fields) = old.as_object_mut() {
        fields.insert("description".to_owned(), json!("from Slack"));
        fields.insert("project_id".to_owned(), json!("p1"));
    }
    old
}

/// The web address Slack gives the message `ts` of `channel`.
pub fn permalink(channel: &str, ts: &str) -> String {
    format!("https://x.slack.com/archives/{channel}/p{}", ts.replace('.', ""))
}

/// `conversations.history` and `conversations.replies`: the message stamped `latest`, if its author is known.
fn messages_answer(world: &World, seen: &Seen, method: &str) -> (StatusCode, Value) {
    let ts = seen.param("latest").unwrap_or_default();
    if method == "conversations.history" && world.limited.contains(&ts) {
        return (StatusCode::TOO_MANY_REQUESTS, json!({ "ok": false }));
    }
    if method == "conversations.history" && world.broken.contains(&ts) {
        return (StatusCode::INTERNAL_SERVER_ERROR, json!({ "ok": false }));
    }
    if method == "conversations.history" && world.failing.contains(&ts) {
        return (StatusCode::OK, json!({ "ok": false, "error": "internal_error" }));
    }
    let messages: Vec<Value> = world
        .authors
        .get(&ts)
        .and_then(Value::as_object)
        .map(|author| {
            let mut message = author.clone();
            message.insert("ts".to_owned(), json!(ts));
            Value::Object(message)
        })
        .into_iter()
        .collect();
    (StatusCode::OK, json!({ "ok": true, "messages": messages }))
}

/// `conversations.info`: a direct conversation is named after its member who is not the asker.
fn channel_answer(world: &World, seen: &Seen) -> (StatusCode, Value) {
    let id = seen.param("channel").unwrap_or_default();
    let Some(channel) = world.channels.get(&id) else {
        return (StatusCode::OK, json!({ "ok": false, "error": "channel_not_found" }));
    };
    let asker = seen.authorization.as_deref().and_then(|bearer| bearer.strip_prefix("Bearer xoxp-secret-"));
    let members = channel.get("members").and_then(Value::as_array);
    let answer = match members {
        Some(members) => {
            let other = members.iter().filter_map(Value::as_str).find(|member| Some(*member) != asker);
            json!({ "id": id, "is_im": true, "user": other })
        }
        None => channel.clone(),
    };
    (StatusCode::OK, json!({ "ok": true, "channel": answer }))
}

/// `todos.list`: HTTP 500 for a person of [`World::broken_listings`]; otherwise the to-dos, by [`World::page_size`]
/// from the `cursor` on, which is the index of the page's first to-do.
fn listing_answer(world: &World, seen: &Seen) -> (StatusCode, Value) {
    let asker = seen.authorization.as_deref().and_then(|bearer| bearer.strip_prefix("Bearer xoxp-secret-"));
    if asker.is_some_and(|user| world.broken_listings.contains(user)) {
        return (StatusCode::INTERNAL_SERVER_ERROR, json!({ "ok": false }));
    }
    if world.page_size == 0 {
        return (StatusCode::OK, json!({ "ok": true, "todos": world.todos }));
    }
    let start: usize =
        seen.body.get("cursor").and_then(Value::as_str).and_then(|cursor| cursor.parse().ok()).unwrap_or(0);
    let page: Vec<Value> = world.todos.iter().skip(start).take(world.page_size).cloned().collect();
    let next = start.saturating_add(world.page_size);
    let cursor = if next < world.todos.len() { next.to_string() } else { String::new() };
    (StatusCode::OK, json!({ "ok": true, "todos": page, "response_metadata": { "next_cursor": cursor } }))
}

fn slack_answer(world: &Shared, seen: &Seen) -> (StatusCode, Value) {
    let world = lock(world);
    let revoked = (StatusCode::OK, json!({ "ok": false, "error": "token_revoked" }));
    let method = seen.path.rsplit('/').next().unwrap_or_default();
    if seen.path.starts_with("/hooks/") {
        return (StatusCode::OK, json!({ "ok": true }));
    }
    // The bot's own methods: a dead user token does not touch the bot token.
    let as_bot = matches!(method, "chat.postMessage" | "views.publish" | "views.open");
    if world.slack_dead && !as_bot {
        return revoked;
    }
    match method {
        "todos.list" if world.listing_limited => (StatusCode::TOO_MANY_REQUESTS, json!({ "ok": false })),
        "todos.list" => listing_answer(&world, seen),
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
            let ts = seen.param("message_ts").unwrap_or_default();
            (StatusCode::OK, json!({ "ok": true, "permalink": permalink(&channel, &ts) }))
        }
        "conversations.history" | "conversations.replies" => messages_answer(&world, seen, method),
        "conversations.info" => channel_answer(&world, seen),
        "users.info" => {
            if let Some((status, code)) = world.users_refusal {
                return (status, json!({ "ok": false, "error": code }));
            }
            let id = seen.param("user").unwrap_or_default();
            match world.users.get(&id) {
                Some(name) => {
                    let user = json!({ "id": id, "name": "handle", "profile": { "display_name": name } });
                    (StatusCode::OK, json!({ "ok": true, "user": user }))
                }
                None => (StatusCode::OK, json!({ "ok": false, "error": "user_not_found" })),
            }
        }
        "chat.postMessage" => (StatusCode::OK, json!({ "ok": true, "channel": "D1", "ts": "1.2" })),
        "views.publish" | "views.open" => (StatusCode::OK, json!({ "ok": true, "view": { "id": "V1" } })),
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
    if seen.path == "/api/v1/me/agent-access" {
        if let Some(status) = world.agent_refusal {
            return (status, json!({ "error": { "code": "refused", "message": "refused" } }));
        }
        let token = seen.authorization.as_deref().and_then(|bearer| bearer.strip_prefix("Bearer ")).unwrap_or_default();
        if seen.method == Method::PUT && seen.body.get("allow_writes") == Some(&Value::Bool(true)) {
            world.agent_writes.insert(token.to_owned());
        }
        let on = world.agent_writes.contains(token);
        return (StatusCode::OK, json!({ "allow_writes": on, "mcp_enabled": false, "owner_allows_writes": false }));
    }
    if seen.path == "/api/v1/export" {
        if world.export_fails {
            return (StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": { "code": "internal", "message": "down" } }));
        }
        let prefs = json!({ "id": "me", "app_link_schemes": world.app_link_schemes });
        return (StatusCode::OK, json!({ "user_prefs": [prefs] }));
    }
    if seen.path == "/api/v1/sync" {
        let op = seen.body.get("ops").and_then(|ops| ops.get(0));
        let value = op.and_then(|op| op.get("value")).and_then(Value::as_str);
        if let Some(value) = value {
            world.app_link_schemes = value.to_owned();
        }
        return (StatusCode::OK, json!({ "applied": 1, "rejected": [] }));
    }
    if seen.path.starts_with("/api/v1/webhooks") {
        return webhook_answer(&mut world, seen);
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
    if seen.method == Method::PATCH {
        for field in ["completed_at", "title", "description", "project_id", "section_id", "origin"] {
            if let Some(value) = seen.body.get(field) {
                task.insert(field.to_owned(), value.clone());
            }
        }
    }
    (StatusCode::OK, Value::Object(task.clone()))
}

/// `/api/v1/webhooks` and `/api/v1/webhooks/{id}`: made, read, switched on and deleted in the world.
fn webhook_answer(world: &mut World, seen: &Seen) -> (StatusCode, Value) {
    if let Some((status, code)) = world.webhook_refusal {
        return (status, json!({ "error": { "code": code, "message": "refused" } }));
    }
    let not_found = (StatusCode::NOT_FOUND, json!({ "error": { "code": "not_found", "message": "no such webhook" } }));
    if seen.path == "/api/v1/webhooks" && seen.method == Method::POST {
        world.created += 1;
        let id = format!("w{}", world.created);
        let webhook =
            json!({ "id": id, "url": seen.body.get("url"), "events": seen.body.get("events"), "enabled": true });
        world.webhooks.insert(id.clone(), webhook.clone());
        let mut answer = webhook;
        if let Some(fields) = answer.as_object_mut() {
            fields.insert("secret".to_owned(), json!(format!("whsec_{}", world.created)));
        }
        return (StatusCode::CREATED, json!({ "webhook": answer }));
    }
    let Some(id) = seen.path.strip_prefix("/api/v1/webhooks/") else { return not_found };
    if seen.method == Method::DELETE {
        let removed = world.webhooks.remove(id);
        return if removed.is_some() { (StatusCode::NO_CONTENT, Value::Null) } else { not_found };
    }
    let Some(webhook) = world.webhooks.get_mut(id) else { return not_found };
    if seen.method == Method::PATCH
        && let Some(fields) = webhook.as_object_mut()
    {
        fields.insert("enabled".to_owned(), json!(true));
    }
    (StatusCode::OK, json!({ "webhook": webhook }))
}

/// A fresh store, the fleet and commands under test, the stand-ins, their logs and their world.
pub struct Rig {
    pub store: Store,
    pub pool: PgPool,
    pub fleet: Arc<Fleet>,
    pub commands: Commands,
    pub clock: Clock,
    pub progress: Arc<AtomicI64>,
    /// What the fleet, the commands and a receiver or worker made on this rig count.
    pub metrics: Arc<Metrics>,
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
    built_rig(cooldown, pace, None, false, CONTINUE_AFTER).await
}

/// [`rig`] whose passes that left work are followed by the next one `continue_after` later, not a minute.
pub async fn continued_rig(cooldown: Duration, continue_after: Duration) -> erris::Result<Rig> {
    built_rig(cooldown, Duration::ZERO, None, false, continue_after).await
}

/// [`rig`] whose watch keeps every person's webhook pointed at `hooks_url`.
pub async fn hooks_rig(hooks_url: &str) -> erris::Result<Rig> {
    paced_hooks_rig(hooks_url, Duration::ZERO).await
}

/// [`hooks_rig`] with OpenTodo answering each request `pace` after it arrived.
pub async fn paced_hooks_rig(hooks_url: &str, pace: Duration) -> erris::Result<Rig> {
    built_rig(Duration::ZERO, pace, Some(hooks_url.to_owned()), false, CONTINUE_AFTER).await
}

/// [`rig`] without a cooldown in a dry run (`DRY_RUN`).
pub async fn dry_rig() -> erris::Result<Rig> {
    built_rig(Duration::ZERO, Duration::ZERO, None, true, CONTINUE_AFTER).await
}

/// [`dry_rig`] whose watch would keep every person's webhook pointed at `hooks_url`.
pub async fn dry_hooks_rig(hooks_url: &str) -> erris::Result<Rig> {
    built_rig(Duration::ZERO, Duration::ZERO, Some(hooks_url.to_owned()), true, CONTINUE_AFTER).await
}

async fn built_rig(
    cooldown: Duration,
    pace: Duration,
    hooks_url: Option<String>,
    dry_run: bool,
    continue_after: Duration,
) -> erris::Result<Rig> {
    let (store, pool) = fresh_store().await?;
    let world: Shared = Arc::new(Mutex::new(World {
        todos: Vec::new(),
        tasks: Vec::new(),
        update: UpdateAnswer::Took,
        listing_limited: false,
        broken_listings: BTreeSet::new(),
        page_size: 0,
        slack_dead: false,
        task_refusal: None,
        authors: BTreeMap::new(),
        limited: BTreeSet::new(),
        failing: BTreeSet::new(),
        broken: BTreeSet::new(),
        channels: BTreeMap::new(),
        users: BTreeMap::new(),
        users_refusal: None,
        app_link_schemes: String::new(),
        export_fails: false,
        webhooks: BTreeMap::new(),
        webhook_refusal: None,
        agent_writes: BTreeSet::new(),
        agent_refusal: None,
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
    let metrics = Arc::new(Metrics::new());
    let fleet = Arc::new(Fleet::new(
        Settings {
            slack_api_url: api,
            opentodo_url: opentodo_base.clone(),
            zone: Zone { tz: TimeZone::UTC, name: "UTC".to_owned(), default_time: civil::time(9, 0, 0, 0) },
            dry_run,
            cooldown,
            continue_after,
            hooks_url,
            metrics: Arc::clone(&metrics),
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
        metrics,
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
        let upserted = self
            .store
            .upsert_connection(&NewConnection {
                slack_user_id: slack_user.to_owned(),
                slack_team_id: "T1".to_owned(),
                slack_token: format!("xoxp-secret-{slack_user}"),
                opentodo_user_id: opentodo_user.to_owned(),
                opentodo_token: format!("ot-secret-{opentodo_user}"),
            })
            .await?;
        Ok(upserted.connection)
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
            trigger_id: None,
        }
    }

    /// A click on the Home tab: no reply address; `trigger` is the click's `trigger_id`.
    pub fn home_button(&self, action_id: &str, user: &str, value: &str, trigger: Option<&str>) -> Incoming {
        Incoming::Button {
            action_id: action_id.to_owned(),
            value: value.to_owned(),
            user_id: user.to_owned(),
            team_id: "T1".to_owned(),
            response_url: None,
            trigger_id: trigger.map(str::to_owned),
        }
    }

    /// The Home tabs published, as `(user, view)`, in order.
    pub fn published(&self) -> Vec<(String, Value)> {
        self.slack_calls("views.publish")
            .into_iter()
            .map(|seen| {
                let user = seen.body.get("user_id").and_then(Value::as_str).unwrap_or_default().to_owned();
                (user, seen.body.get("view").cloned().unwrap_or(Value::Null))
            })
            .collect()
    }

    /// Requests to Slack's Web API method `method`.
    pub fn slack_calls(&self, method: &str) -> Vec<Seen> {
        let path = format!("/api/{method}");
        requests(&self.slack).into_iter().filter(|seen| seen.path == path).collect()
    }

    /// The titles of the tasks OpenTodo holds, in the order they came.
    pub fn titles(&self) -> Vec<String> {
        let world = self.world();
        world.tasks.iter().filter_map(|task| task.get("title").and_then(Value::as_str)).map(str::to_owned).collect()
    }

    /// `user` clicks "Re-import tasks" on the Home tab, after Slack's confirm dialog.
    pub async fn ask_reimport(&self, user: &str) {
        self.commands.handle(self.home_button("reimport", user, "", Some("TR1"))).await;
    }

    /// The rewrites OpenTodo received, as `(task id, body)`, in order: the `PATCH`es of a task that carry a title.
    pub fn rewrites(&self) -> Vec<(String, Value)> {
        requests(&self.opentodo)
            .into_iter()
            .filter(|seen| seen.method == Method::PATCH && seen.body.get("title").is_some())
            .filter_map(|seen| Some((seen.path.strip_prefix("/api/v1/tasks/")?.to_owned(), seen.body)))
            .collect()
    }

    /// The message timestamps Slack was asked the history of, in order.
    pub fn histories(&self) -> Vec<String> {
        self.slack_calls("conversations.history").iter().filter_map(|seen| seen.param("latest")).collect()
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
