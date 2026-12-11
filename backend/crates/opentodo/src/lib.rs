//! The OpenTodo REST client: tasks, projects, custom field definitions and accounts, for one account's API token.
//!
//! - Every method is one request (two for an `ensure_*` that has to create), never retried: the caller's next pass is
//!   the retry.
//! - A refusal (any status outside 2xx) is an error naming the method, the path and the status, with OpenTodo's
//!   `code` and `message` when its body carries them. No error and no `Debug` output names the token. [`dead_token`]
//!   tells a refusal of the token itself from a failure that may pass.
//! - A task is read in the shape a pass needs ([`model::Task`]); members OpenTodo leaves out or sends as `null` read as
//!   absent, and members this client does not know are ignored.

#[cfg(test)]
mod lib_tests;

use erris::prelude::*;
use model::{Due, NewTask, Origin, Task, TaskPatch};
use reqwest::{Method, StatusCode, Url};
use serde::de::{DeserializeOwned, IgnoredAny};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::time::Duration;

/// How long one request may take, the answer's body included.
const TIMEOUT: Duration = Duration::from_secs(20);

/// The `workspace_id` of a field definition every project can use.
const GLOBAL_WORKSPACE: &str = "*";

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
    project_id: Option<String>,
    due: Option<Due>,
    completed_at: Option<i64>,
    deleted_at: Option<i64>,
    created_at: i64,
    origin: Option<Origin>,
    /// Values of every field type: only strings are kept.
    fields: Option<BTreeMap<String, serde_json::Value>>,
}

impl TaskWire {
    fn into_task(self) -> Task {
        let Self { id, title, project_id, due, completed_at, deleted_at, created_at, origin, fields } = self;
        let fields = fields
            .unwrap_or_default()
            .into_iter()
            .filter_map(|(key, value)| {
                match value {
                    serde_json::Value::String(text) => Some((key, text)),
                    _ => None,
                }
            })
            .collect();
        Task {
            id,
            title: title.unwrap_or_default(),
            project_id,
            due,
            completed_at,
            deleted_at,
            created_at,
            origin,
            fields,
        }
    }
}

/// The body of `POST /tasks`.
#[derive(Serialize)]
struct NewTaskWire<'a> {
    title: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<&'a str>,
    project_id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    due: Option<&'a Due>,
    origin: &'a Origin,
    #[serde(skip_serializing_if = "is_empty")]
    fields: &'a BTreeMap<String, String>,
}

/// The body of `PATCH /tasks/{id}`: an outer `None` is left out, `Some(None)` is sent as `null`, which clears.
#[derive(Serialize)]
struct PatchWire<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    completed_at: Option<Option<i64>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    due: Option<Option<&'a Due>>,
    #[serde(skip_serializing_if = "is_empty")]
    fields: &'a BTreeMap<String, String>,
}

fn is_empty(fields: &&BTreeMap<String, String>) -> bool {
    fields.is_empty()
}

/// `GET /projects`.
#[derive(Deserialize)]
struct ProjectList {
    projects: Vec<ProjectWire>,
}

#[derive(Deserialize)]
struct ProjectWire {
    id: String,
    name: String,
    /// Any value but `null` puts the project in the Trash.
    deleted_at: Option<IgnoredAny>,
    created_at: Option<i64>,
}

/// `GET /fields`.
#[derive(Deserialize)]
struct FieldList {
    fields: Vec<FieldWire>,
}

#[derive(Deserialize)]
struct FieldWire {
    id: String,
    name: String,
    #[serde(rename = "type")]
    kind: String,
    workspace_id: Option<String>,
    project_id: Option<String>,
    /// Any value but `null` puts the definition in the Trash.
    deleted_at: Option<IgnoredAny>,
    created_at: Option<i64>,
}

impl FieldWire {
    /// Usable on a task of any project and holding text: the only kind of field this service writes.
    fn is_global_text(&self) -> bool {
        self.kind == "text" && self.workspace_id.as_deref() == Some(GLOBAL_WORKSPACE) && self.project_id.is_none()
    }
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

/// What a create answers that this client reads.
#[derive(Deserialize)]
struct Created {
    id: String,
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

    /// Creates `task` and answers it as OpenTodo stored it.
    pub async fn create_task(&self, task: &NewTask) -> erris::Result<Task> {
        let NewTask { title, description, project_id, due, origin, fields } = task;
        let body =
            NewTaskWire { title, description: description.as_deref(), project_id, due: due.as_ref(), origin, fields };
        let (request, what) = self.request(Method::POST, &["tasks"], None)?;
        let created: TaskWire = self.send(request.json(&body), &what).await?;
        Ok(created.into_task())
    }

    /// Sends only what `patch` changes and answers the task as it now is. An empty patch (nothing `Some`, no fields)
    /// is an error without a request.
    pub async fn patch_task(&self, id: &str, patch: &TaskPatch) -> erris::Result<Task> {
        let TaskPatch { completed_at, due, fields } = patch;
        if completed_at.is_none() && due.is_none() && fields.is_empty() {
            return Err(erris::report!("an empty patch of OpenTodo task {id}: nothing to send"));
        }
        let body = PatchWire { completed_at: *completed_at, due: due.as_ref().map(Option::as_ref), fields };
        let (request, what) = self.request(Method::PATCH, &["tasks", id], None)?;
        let patched: TaskWire = self.send(request.json(&body), &what).await?;
        Ok(patched.into_task())
    }

    /// The id of the live project named exactly `name`, if there is one. Of several, the oldest. Writes nothing.
    pub async fn find_project(&self, name: &str) -> erris::Result<Option<String>> {
        let (request, what) = self.request(Method::GET, &["projects"], None)?;
        let list: ProjectList = self.send(request, &what).await?;
        let found = list
            .projects
            .into_iter()
            .filter(|project| project.deleted_at.is_none() && project.name == name)
            .min_by(|a, b| oldest((a.created_at, &a.id), (b.created_at, &b.id)));
        Ok(found.map(|project| project.id))
    }

    /// The id of the live project named exactly `name`, created when there is none.
    pub async fn ensure_project(&self, name: &str) -> erris::Result<String> {
        let found = self.find_project(name).await?;
        if let Some(id) = found {
            return Ok(id);
        }
        let (request, what) = self.request(Method::POST, &["projects"], None)?;
        let created: Created = self.send(request.json(&serde_json::json!({ "name": name })), &what).await?;
        Ok(created.id)
    }

    /// The id of the live global text field named exactly `name`, if there is one. A live field of that name of
    /// another type or scope is an error: it is neither reused nor changed. Writes nothing.
    pub async fn find_text_field(&self, name: &str) -> erris::Result<Option<String>> {
        let (request, what) = self.request(Method::GET, &["fields"], None)?;
        let list: FieldList = self.send(request, &what).await?;
        let live: Vec<FieldWire> =
            list.fields.into_iter().filter(|field| field.deleted_at.is_none() && field.name == name).collect();
        let foreign = live.iter().find(|field| !field.is_global_text());
        if let Some(field) = foreign {
            let scope = match (&field.workspace_id, &field.project_id) {
                (_, Some(project)) => format!("project {project}"),
                (Some(workspace), None) => format!("workspace {workspace}"),
                (None, None) => "no scope".to_owned(),
            };
            return Err(erris::report!(
                "OpenTodo field {name:?} ({}) is of type {} in {scope}, not a global text field; rename or remove it",
                field.id,
                field.kind,
            ));
        }
        let found = live.into_iter().min_by(|a, b| oldest((a.created_at, &a.id), (b.created_at, &b.id)));
        Ok(found.map(|field| field.id))
    }

    /// The id of the live global text field named exactly `name`, created when no live field has that name; no
    /// second one is ever made beside a field of that name of another type or scope.
    pub async fn ensure_text_field(&self, name: &str) -> erris::Result<String> {
        let found = self.find_text_field(name).await?;
        if let Some(id) = found {
            return Ok(id);
        }
        let body = serde_json::json!({ "name": name, "type": "text", "workspace_id": GLOBAL_WORKSPACE });
        let (request, what) = self.request(Method::POST, &["fields"], None)?;
        let created: Created = self.send(request.json(&body), &what).await?;
        Ok(created.id)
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
}

/// Orders by creation time, then id; an entry without a creation time goes last.
fn oldest(a: (Option<i64>, &String), b: (Option<i64>, &String)) -> std::cmp::Ordering {
    let created = |created_at: Option<i64>| created_at.unwrap_or(i64::MAX);
    created(a.0).cmp(&created(b.0)).then_with(|| a.1.cmp(b.1))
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
