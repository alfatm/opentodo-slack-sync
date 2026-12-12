//! The OpenTodo REST client: tasks, accounts and a person's preferences, for one account's API token.
//!
//! - Every method is one request, never retried: the caller's next pass is the retry. [`Client::allow_app_link`] and
//!   [`Client::allow_agent_changes`] are the exceptions, a read and then at most one write.
//! - A refusal (any status outside 2xx, but those a method names as an answer) is an error naming the method, the
//!   path and the status, with OpenTodo's `code` and `message` when its body carries them. No error and no `Debug`
//!   output names the token. [`dead_token`] tells a refusal of the token itself from a failure that may pass.
//! - A task is read in the shape a pass needs ([`model::Task`]); members OpenTodo leaves out or sends as `null` read as
//!   absent, and members this client does not know are ignored.
//! - A method that takes an id of a task or a webhook to look up, change or remove refuses one that is not 1 to 64
//!   ASCII letters, digits and `-` before any request.
//! - [`hook`] checks and reads the webhook deliveries OpenTodo sends.

pub mod hook;
#[cfg(test)]
mod hook_tests;
#[cfg(test)]
mod lib_tests;

use erris::prelude::*;
use model::{Due, NewTask, Origin, Rewrite, Task, TaskPatch};
use reqwest::{Method, StatusCode, Url};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::time::Duration;

/// How long one request may take, the answer's body included.
const TIMEOUT: Duration = Duration::from_secs(20);
/// The most schemes OpenTodo keeps on a person's list of apps whose links it opens.
const MAX_APP_LINK_SCHEMES: usize = 20;

/// The account a token belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Account {
    pub id: String,
    pub email: String,
    pub name: String,
}

/// One account of the server, as its administrators see it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct User {
    pub id: String,
    pub email: String,
    pub name: String,
    /// `status == "active"`: a deactivated account, or one whose status the server left out, is not.
    pub active: bool,
}

/// The longest id the client puts into a path.
const MAX_ID_LEN: usize = 64;

/// A webhook of the person's account as OpenTodo describes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Webhook {
    pub id: String,
    pub url: String,
    pub events: Vec<String>,
    pub enabled: bool,
}

/// A webhook just created, with the secret that signs its deliveries; OpenTodo shows the secret only this once.
pub struct NewWebhook {
    pub webhook: Webhook,
    pub secret: String,
}

impl std::fmt::Debug for NewWebhook {
    /// The webhook only: the secret never reaches a log line.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NewWebhook").field("webhook", &self.webhook).finish_non_exhaustive()
    }
}

/// A client of one OpenTodo server under one account's API token.
pub struct Client {
    http: reqwest::Client,
    /// The server's address with `/api/v1` appended.
    api: Url,
    token: String,
}

impl std::fmt::Debug for Client {
    /// The address only: the token never reaches a log line.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Client").field("api", &self.api.as_str()).finish_non_exhaustive()
    }
}

/// `GET /tasks`.
#[derive(Deserialize)]
struct TaskList {
    tasks: Vec<TaskWire>,
}

/// A task as OpenTodo sends it. Every `Option` reads both a left-out member and a `null` as `None`.
#[derive(Deserialize)]
struct TaskWire {
    id: String,
    title: Option<String>,
    description: Option<String>,
    project_id: Option<String>,
    due: Option<Due>,
    completed_at: Option<i64>,
    deleted_at: Option<i64>,
    created_at: i64,
    origin: Option<Origin>,
}

impl TaskWire {
    fn into_task(self) -> Task {
        let Self { id, title, description, project_id, due, completed_at, deleted_at, created_at, origin } = self;
        Task {
            id,
            title: title.unwrap_or_default(),
            description: description.filter(|text| !text.is_empty()),
            project_id,
            due,
            completed_at,
            deleted_at,
            created_at,
            origin,
        }
    }
}

/// `GET /tasks/{id}`: the task alone or wrapped as `{"task": …}`.
#[derive(Deserialize)]
#[serde(untagged)]
enum OneTask {
    Wrapped { task: TaskWire },
    Bare(TaskWire),
}

/// A webhook as OpenTodo sends it, under `webhook`.
#[derive(Deserialize)]
struct WebhookWire {
    id: String,
    url: String,
    events: Vec<String>,
    enabled: bool,
}

impl WebhookWire {
    fn into_webhook(self) -> Webhook {
        let Self { id, url, events, enabled } = self;
        Webhook { id, url, events, enabled }
    }
}

/// `GET` and `PATCH /webhooks/{id}`.
#[derive(Deserialize)]
struct OneWebhook {
    webhook: WebhookWire,
}

/// `POST /webhooks`: the webhook with its secret.
#[derive(Deserialize)]
struct CreatedWebhook {
    webhook: CreatedWebhookWire,
}

#[derive(Deserialize)]
struct CreatedWebhookWire {
    #[serde(flatten)]
    webhook: WebhookWire,
    secret: String,
}

/// The body of `POST /webhooks`.
#[derive(Serialize)]
struct NewWebhookWire<'a> {
    url: &'a str,
    events: &'a [&'a str],
}

/// The body of `PATCH /webhooks/{id}` that turns a webhook on.
#[derive(Serialize)]
struct EnableWire {
    enabled: bool,
}

/// The body of `POST /tasks`.
#[derive(Serialize)]
struct NewTaskWire<'a> {
    title: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    due: Option<&'a Due>,
    origin: &'a Origin,
}

/// The body of `PATCH /tasks/{id}`: an outer `None` is left out, `Some(None)` is sent as `null`, which clears.
#[derive(Serialize)]
struct PatchWire<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    completed_at: Option<Option<i64>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    due: Option<Option<&'a Due>>,
}

/// The body of `PATCH /tasks/{id}` that rewrites a task: every member is sent, the two `None`s as `null` (the Inbox),
/// except `origin`, which is left out when the task keeps its own.
#[derive(Serialize)]
struct RewriteWire<'a> {
    title: &'a str,
    /// An empty text clears the description.
    description: &'a str,
    project_id: Option<&'a str>,
    section_id: Option<&'a str>,
    /// Replaces the whole origin.
    #[serde(skip_serializing_if = "Option::is_none")]
    origin: Option<&'a Origin>,
}

/// `GET /me`.
#[derive(Deserialize)]
struct MeWire {
    user: AccountWire,
}

/// An account as `GET /me` and `GET /users` send it.
#[derive(Deserialize)]
struct AccountWire {
    id: String,
    email: String,
    name: Option<String>,
    status: Option<String>,
}

/// `GET /users`.
#[derive(Deserialize)]
struct UserList {
    users: Vec<AccountWire>,
}

/// `GET /export`, of which only the preferences are read.
#[derive(Deserialize)]
struct ExportWire {
    user_prefs: Option<Vec<PrefsWire>>,
}

/// One row of the export's `user_prefs`; the person's own is `"id":"me"`.
#[derive(Deserialize)]
struct PrefsWire {
    id: Option<String>,
    /// A string holding a JSON array of scheme names.
    app_link_schemes: Option<String>,
}

/// `GET` and `PUT /me/agent-access`, of which only the person's own switch is read.
#[derive(Deserialize)]
struct AgentAccessWire {
    allow_writes: bool,
}

/// The body of `PUT /me/agent-access` that turns the person's switch on.
#[derive(Serialize)]
struct AllowWritesWire {
    allow_writes: bool,
}

/// The body of `POST /sync` carrying one change.
#[derive(Serialize)]
struct SyncWire<'a> {
    device: &'a str,
    cursor: i64,
    features: [&'static str; 2],
    ops: [OpWire<'a>; 1],
}

/// One change of a sync: `field` of the entity becomes `value`.
#[derive(Serialize)]
struct OpWire<'a> {
    id: String,
    entity: &'static str,
    #[serde(rename = "entityId")]
    entity_id: &'static str,
    field: &'static str,
    value: String,
    ts: i64,
    device: &'a str,
}

/// OpenTodo's answer to `POST /sync`: how many changes it applied and which it refused.
#[derive(Deserialize)]
struct SyncAnswer {
    applied: u64,
    rejected: Option<Vec<serde::de::IgnoredAny>>,
}

/// OpenTodo's refusal of one request. The status stays a value rather than only text, so [`dead_token`] reads it
/// and never a number that happens to stand in a path or a message.
#[derive(Debug)]
struct Refused {
    what: String,
    status: StatusCode,
    /// OpenTodo's `code` and `message`, when the body is its error shape.
    detail: Option<RefusalBody>,
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self { what, status, detail } = self;
        match detail {
            Some(RefusalBody { code, message }) => write!(f, "OpenTodo refused {what}: {status}, {code}: {message}"),
            None => write!(f, "OpenTodo refused {what}: {status}"),
        }
    }
}

impl std::error::Error for Refused {}

/// OpenTodo's refusal body: `{"error":{"code","message"}}`.
#[derive(Deserialize)]
struct Refusal {
    error: RefusalBody,
}

#[derive(Debug, Deserialize)]
struct RefusalBody {
    #[serde(default)]
    code: String,
    #[serde(default)]
    message: String,
}

impl Client {
    /// `base_url` is the server's address, e.g. `https://todo.example.com` (a trailing slash is fine); the client
    /// adds `/api/v1`. Each request may take 20 s.
    pub fn new(base_url: &str, token: &str) -> erris::Result<Self> {
        let mut api = Url::parse(base_url).wrap_report("reading the OpenTodo address")?;
        {
            let mut path = api.path_segments_mut().ok().ok_or_report("the OpenTodo address cannot take a path")?;
            path.pop_if_empty().extend(["api", "v1"]);
        }
        // A redirect followed would turn a POST or PATCH into a GET and carry the token to wherever it points.
        let http = reqwest::Client::builder()
            .timeout(TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .wrap_report("building the OpenTodo HTTP client")?;
        Ok(Self { http, api, token: token.to_owned() })
    }

    /// Every task the account can read, tombstones included.
    pub async fn list_tasks(&self) -> erris::Result<Vec<Task>> {
        let (request, what) = self.request(Method::GET, &["tasks"], Some("include_deleted=true"))?;
        let list: TaskList = self.send(request, &what).await?;
        Ok(list.tasks.into_iter().map(TaskWire::into_task).collect())
    }

    /// Creates `task` in the account's Inbox and answers it as OpenTodo stored it.
    pub async fn create_task(&self, task: &NewTask) -> erris::Result<Task> {
        let NewTask { title, description, due, origin } = task;
        let body = NewTaskWire { title, description: description.as_deref(), due: due.as_ref(), origin };
        let (request, what) = self.request(Method::POST, &["tasks"], None)?;
        let created: TaskWire = self.send(request.json(&body), &what).await?;
        Ok(created.into_task())
    }

    /// Sends only what `patch` changes and answers the task as it now is. An empty patch (nothing `Some`) is an error
    /// without a request.
    pub async fn patch_task(&self, id: &str, patch: &TaskPatch) -> erris::Result<Task> {
        let TaskPatch { completed_at, due } = patch;
        if completed_at.is_none() && due.is_none() {
            return Err(erris::report!("an empty patch of OpenTodo task {id}: nothing to send"));
        }
        let body = PatchWire { completed_at: *completed_at, due: due.as_ref().map(Option::as_ref) };
        let (request, what) = self.request(Method::PATCH, &["tasks", id], None)?;
        let patched: TaskWire = self.send(request.json(&body), &what).await?;
        Ok(patched.into_task())
    }

    /// Moves the task to the Trash, from where the person can take it back. A task OpenTodo does not find (404) counts
    /// as moved: it is gone already, and saying so twice changes nothing.
    pub async fn delete_task(&self, id: &str) -> erris::Result<()> {
        let (request, what) = self.request(Method::DELETE, &["tasks", id], None)?;
        self.send_gone(request, &what).await
    }

    /// One task by its id, a tombstone included; `None` when OpenTodo does not find it (404).
    pub async fn task(&self, id: &str) -> erris::Result<Option<Task>> {
        checked_id(id)?;
        let (request, what) = self.request(Method::GET, &["tasks", id], None)?;
        let found: Option<OneTask> = self.send_or_missing(request, &what).await?;
        let task = found.map(|one| {
            match one {
                OneTask::Wrapped { task } | OneTask::Bare(task) => task.into_task(),
            }
        });
        Ok(task)
    }

    /// Creates a webhook of the account that OpenTodo calls at `url` for `events`, enabled, and answers it with the
    /// secret that signs its deliveries.
    pub async fn create_webhook(&self, url: &str, events: &[&str]) -> erris::Result<NewWebhook> {
        let body = NewWebhookWire { url, events };
        let (request, what) = self.request(Method::POST, &["webhooks"], None)?;
        let created: CreatedWebhook = self.send(request.json(&body), &what).await?;
        let CreatedWebhookWire { webhook, secret } = created.webhook;
        Ok(NewWebhook { webhook: webhook.into_webhook(), secret })
    }

    /// The webhook `id` as OpenTodo has it now; `None` when it does not find it (404).
    pub async fn webhook(&self, id: &str) -> erris::Result<Option<Webhook>> {
        checked_id(id)?;
        let (request, what) = self.request(Method::GET, &["webhooks", id], None)?;
        let found: Option<OneWebhook> = self.send_or_missing(request, &what).await?;
        Ok(found.map(|one| one.webhook.into_webhook()))
    }

    /// Turns the webhook `id` on, which also clears the count of failed deliveries after which OpenTodo turns it off.
    /// `false` when OpenTodo does not find it (404).
    pub async fn enable_webhook(&self, id: &str) -> erris::Result<bool> {
        checked_id(id)?;
        let (request, what) = self.request(Method::PATCH, &["webhooks", id], None)?;
        let found: Option<serde::de::IgnoredAny> =
            self.send_or_missing(request.json(&EnableWire { enabled: true }), &what).await?;
        Ok(found.is_some())
    }

    /// Removes the webhook `id`. A webhook OpenTodo does not find (404) counts as removed: it is gone either way.
    pub async fn delete_webhook(&self, id: &str) -> erris::Result<()> {
        checked_id(id)?;
        let (request, what) = self.request(Method::DELETE, &["webhooks", id], None)?;
        self.send_gone(request, &what).await
    }

    /// The account of this client's token.
    pub async fn me(&self) -> erris::Result<Account> {
        let (request, what) = self.request(Method::GET, &["me"], None)?;
        let me: MeWire = self.send(request, &what).await?;
        let AccountWire { id, email, name, status: _ } = me.user;
        Ok(Account { id, email, name: name.unwrap_or_default() })
    }

    /// Every account of the server, oldest first as the server answers. Takes a token of an owner or admin with the
    /// `admin` scope; with any other token the server's refusal is an ordinary error.
    pub async fn list_users(&self) -> erris::Result<Vec<User>> {
        let (request, what) = self.request(Method::GET, &["users"], None)?;
        let list: UserList = self.send(request, &what).await?;
        let users = list
            .users
            .into_iter()
            .map(|AccountWire { id, email, name, status }| {
                User { id, email, name: name.unwrap_or_default(), active: status.as_deref() == Some("active") }
            })
            .collect();
        Ok(users)
    }

    /// Puts `scheme` on the person's list of apps whose links OpenTodo opens, keeping what is there.
    ///
    /// `true` when the scheme is on the list afterwards (it was there, or was added). `false` when it cannot be
    /// there: the list is not readable as a list (an encrypted account), is full (20 entries), or OpenTodo refused
    /// the write (a 400, or the change listed as rejected); nothing is written in the first two cases. `device` names
    /// this service to OpenTodo's sync (one fixed id per person); `now_ms` is the clock of the write, unix
    /// milliseconds. Any other refusal is an error, as from every method.
    pub async fn allow_app_link(&self, scheme: &str, device: &str, now_ms: i64) -> erris::Result<bool> {
        let (request, what) = self.request(Method::GET, &["export"], None)?;
        let export: ExportWire = self.send(request, &what).await?;
        let raw = export
            .user_prefs
            .unwrap_or_default()
            .into_iter()
            .find(|prefs| prefs.id.as_deref() == Some("me"))
            .and_then(|prefs| prefs.app_link_schemes)
            .unwrap_or_default();
        let parsed = if raw.is_empty() { Some(Vec::new()) } else { serde_json::from_str::<Vec<String>>(&raw).ok() };
        let Some(mut schemes) = parsed else {
            return Ok(false);
        };
        if schemes.iter().any(|known| known == scheme) {
            return Ok(true);
        }
        if schemes.len() >= MAX_APP_LINK_SCHEMES {
            return Ok(false);
        }
        schemes.push(scheme.to_owned());
        let value = serde_json::to_string(&schemes).wrap_report("writing the list of app link schemes")?;
        let op = OpWire {
            id: uuid::Uuid::new_v4().to_string(),
            entity: "user_prefs",
            entity_id: "me",
            field: "app_link_schemes",
            value,
            ts: now_ms,
            device,
        };
        let body = SyncWire { device, cursor: 0, features: ["push_only", "invalid_ops"], ops: [op] };
        let (request, what) = self.request(Method::POST, &["sync"], None)?;
        let sent = request.json(&body).bearer_auth(&self.token).send().await;
        let response = sent.wrap_report(format_args!("calling OpenTodo: {what}"))?;
        let status = response.status();
        let answer = response.bytes().await.wrap_report(format_args!("reading OpenTodo's answer to {what}"))?;
        if status == StatusCode::BAD_REQUEST {
            return Ok(false);
        }
        if !status.is_success() {
            return Err(refused(&what, status, &answer));
        }
        let synced: SyncAnswer =
            serde_json::from_slice(&answer).wrap_report(format_args!("reading OpenTodo's answer to {what}"))?;
        Ok(synced.applied == 1 && synced.rejected.unwrap_or_default().is_empty())
    }

    /// Lets AI assistants change the person's tasks (their own switch in Settings → AI). `true` when it is on
    /// afterwards (it was on, or was turned on). One read, then at most one write.
    ///
    /// `false` when OpenTodo refuses either call with 403 (a token that may not, a demo instance) or still answers the
    /// switch off after the write. Any other refusal is an error, as from every method; the owner's switch and the
    /// assistant's own token scope are not touched.
    pub async fn allow_agent_changes(&self) -> erris::Result<bool> {
        let (request, what) = self.request(Method::GET, &["me", "agent-access"], None)?;
        let read: Option<AgentAccessWire> = self.send_or_forbidden(request, &what).await?;
        let Some(access) = read else {
            return Ok(false);
        };
        if access.allow_writes {
            return Ok(true);
        }
        let (request, what) = self.request(Method::PUT, &["me", "agent-access"], None)?;
        let body = AllowWritesWire { allow_writes: true };
        let written: Option<AgentAccessWire> = self.send_or_forbidden(request.json(&body), &what).await?;
        Ok(written.is_some_and(|access| access.allow_writes))
    }

    /// As [`Self::send`], but a 403 is `None`.
    async fn send_or_forbidden<T: DeserializeOwned>(
        &self,
        request: reqwest::RequestBuilder,
        what: &str,
    ) -> erris::Result<Option<T>> {
        let response =
            request.bearer_auth(&self.token).send().await.wrap_report(format_args!("calling OpenTodo: {what}"))?;
        let status = response.status();
        if status == StatusCode::FORBIDDEN {
            return Ok(None);
        }
        let body = response.bytes().await.wrap_report(format_args!("reading OpenTodo's answer to {what}"))?;
        if !status.is_success() {
            return Err(refused(what, status, &body));
        }
        let found = serde_json::from_slice(&body).wrap_report(format_args!("reading OpenTodo's answer to {what}"))?;
        Ok(Some(found))
    }

    /// A request to `segments` under `/api/v1`, each one escaped, and the words that name it in an error.
    fn request(
        &self,
        method: Method,
        segments: &[&str],
        query: Option<&str>,
    ) -> erris::Result<(reqwest::RequestBuilder, String)> {
        let mut url = self.api.clone();
        {
            let mut path = url.path_segments_mut().ok().ok_or_report("the OpenTodo address cannot take a path")?;
            path.extend(segments);
        }
        url.set_query(query);
        let what = match url.query() {
            Some(query) => format!("{method} {}?{query}", url.path()),
            None => format!("{method} {}", url.path()),
        };
        Ok((self.http.request(method, url), what))
    }

    /// Sends `request` with the token and reads a 2xx answer as `T`; any other status is OpenTodo's refusal.
    async fn send<T: DeserializeOwned>(&self, request: reqwest::RequestBuilder, what: &str) -> erris::Result<T> {
        let response =
            request.bearer_auth(&self.token).send().await.wrap_report(format_args!("calling OpenTodo: {what}"))?;
        let status = response.status();
        let body = response.bytes().await.wrap_report(format_args!("reading OpenTodo's answer to {what}"))?;
        if !status.is_success() {
            return Err(refused(what, status, &body));
        }
        serde_json::from_slice(&body).wrap_report(format_args!("reading OpenTodo's answer to {what}"))
    }

    /// As [`Self::send`], but a 404 is `None`.
    async fn send_or_missing<T: DeserializeOwned>(
        &self,
        request: reqwest::RequestBuilder,
        what: &str,
    ) -> erris::Result<Option<T>> {
        let response =
            request.bearer_auth(&self.token).send().await.wrap_report(format_args!("calling OpenTodo: {what}"))?;
        let status = response.status();
        if status == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let body = response.bytes().await.wrap_report(format_args!("reading OpenTodo's answer to {what}"))?;
        if !status.is_success() {
            return Err(refused(what, status, &body));
        }
        let found = serde_json::from_slice(&body).wrap_report(format_args!("reading OpenTodo's answer to {what}"))?;
        Ok(Some(found))
    }

    /// Sends a removal with the token: any 2xx and a 404 (gone already) are success, the answer's body unread.
    async fn send_gone(&self, request: reqwest::RequestBuilder, what: &str) -> erris::Result<()> {
        let sent = request.bearer_auth(&self.token).send().await;
        let response = sent.wrap_report(format_args!("calling OpenTodo: {what}"))?;
        let status = response.status();
        if status.is_success() || status == StatusCode::NOT_FOUND {
            return Ok(());
        }
        let body = response.bytes().await.wrap_report(format_args!("reading OpenTodo's answer to {what}"))?;
        Err(refused(what, status, &body))
    }

    /// Rewrites the task's title and description and moves it to the Inbox (out of its project and section), and
    /// answers the task as it now is. An absent description clears the one the task has; an absent origin leaves the
    /// task's own.
    pub async fn rewrite_task(&self, id: &str, rewrite: &Rewrite) -> erris::Result<Task> {
        checked_id(id)?;
        let Rewrite { title, description, origin } = rewrite;
        let body = RewriteWire {
            title,
            description: description.as_deref().unwrap_or(""),
            project_id: None,
            section_id: None,
            origin: origin.as_ref(),
        };
        let (request, what) = self.request(Method::PATCH, &["tasks", id], None)?;
        let rewritten: TaskWire = self.send(request.json(&body), &what).await?;
        Ok(rewritten.into_task())
    }
}

/// Refuses an id that is not 1 to 64 ASCII letters, digits and `-`, so nothing else reaches a path.
fn checked_id(id: &str) -> erris::Result<()> {
    let fits = (1..=MAX_ID_LEN).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
    if fits {
        return Ok(());
    }
    Err(erris::report!("refusing the OpenTodo id {id:?}: an id is 1 to 64 ASCII letters, digits and `-`"))
}

/// OpenTodo's refusal of `what`: the status, with its `code` and `message` when the body is OpenTodo's error shape.
fn refused(what: &str, status: StatusCode, body: &[u8]) -> erris::Report {
    let detail = serde_json::from_slice::<Refusal>(body).ok().map(|refusal| refusal.error);
    erris::Report::from_error(Refused { what: what.to_owned(), status, detail })
}

/// Whether `error`, from any method of [`Client`], says the token itself no longer works: OpenTodo answered 401
/// because the token was deleted or revoked or its account deactivated. Asking again with it is pointless. A 403
/// (the token lacks a right), any other refusal and a failure to reach the server are not a dead token: they may
/// pass. Context added around the error does not hide it.
#[must_use]
pub fn dead_token(error: &erris::Report) -> bool {
    error.unwrap_recursive::<Refused>().is_some_and(|refused| refused.status == StatusCode::UNAUTHORIZED)
}
