//! The client and Slack's JSON shapes for the methods it calls with a person's token.

use crate::app::{encode_pairs, send};
use erris::prelude::*;
use model::{SlackTodo, TodoSource, TodoStatus, TodoUpdate};
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, HeaderValue, RETRY_AFTER};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::time::Duration;

/// How long one call may take before it fails; the next pass of the loop tries again.
pub(crate) const CALL_TIMEOUT: Duration = Duration::from_secs(20);
/// The most to-dos `todos.list` hands out per page.
const PAGE_SIZE: u32 = 50;
/// The pages `list_all` reads before it calls the cursor endless: 10 000 to-dos, far beyond one person's tab.
const MAX_PAGES: usize = 200;
/// How often one listing request waits out a rate limit, and the longest wait Slack may ask for; a longer one
/// fails the listing, and the next pass tries again.
const RATE_LIMIT_WAITS: usize = 3;
const MAX_RATE_LIMIT_WAIT: Duration = Duration::from_secs(60);
/// The body type every method is sent with.
pub(crate) const JSON_UTF8: &str = "application/json; charset=utf-8";

/// Slack's to-dos Web API for one user's token.
pub struct Client {
    http: reqwest::Client,
    /// The API base without a trailing slash; a method's name is appended to it.
    base: String,
    /// `Bearer <token>`, marked sensitive.
    authorization: HeaderValue,
    /// Pages `list_all` reads at most.
    max_pages: usize,
}

/// Names the base only: the token stays out of every log line and error that prints the client.
impl std::fmt::Debug for Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Client").field("base", &self.base).finish_non_exhaustive()
    }
}

impl Client {
    /// `base_url` is e.g. `https://slack.com/api` (no trailing slash needed; tolerate one). Request timeout 20 s.
    ///
    /// Fails when the token cannot travel in an HTTP header or the HTTP client cannot start. No request is made.
    pub fn new(base_url: &str, token: &str) -> erris::Result<Self> {
        Self::with_page_cap(base_url, token, MAX_PAGES)
    }

    /// [`Client::new`] with `max_pages` in place of the 200-page cap of [`Client::list_all`], so a test reaches the
    /// cap without serving 200 pages.
    pub(crate) fn with_page_cap(base_url: &str, token: &str, max_pages: usize) -> erris::Result<Self> {
        let mut authorization = HeaderValue::from_str(&format!("Bearer {token}"))
            .wrap_report("the Slack token cannot travel in an HTTP header")?;
        authorization.set_sensitive(true);
        // The Web API does not redirect; a hop followed would carry the token to wherever it points.
        let http = reqwest::Client::builder()
            .timeout(CALL_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .wrap_report("building the Slack HTTP client")?;
        Ok(Self { http, base: base_url.trim_end_matches('/').to_owned(), authorization, max_pages })
    }

    /// Every to-do of the user, all statuses: pages of 50 until `next_cursor` is empty or absent.
    /// More than 200 pages is an error (a cursor that never ends), not a silent truncation.
    ///
    /// A failure on any page fails the whole listing: a partial list would read as to-dos deleted in Slack.
    pub async fn list_all(&self) -> erris::Result<Vec<SlackTodo>> {
        let mut todos = Vec::new();
        let mut cursor: Option<String> = None;
        for _page in 0..self.max_pages {
            // A cursor is valid only with the status it was handed out for, so every page asks for `all`.
            let args = ListArgs { status: "all", limit: PAGE_SIZE, cursor: cursor.as_deref() };
            let page: ListPage = self.call_waiting("todos.list", &args).await?;
            for todo in page.todos {
                // One to-do in a state this build does not know must not stop the sync of all the others; left
                // out, its task is simply left alone.
                let id = todo.id.clone();
                match todo.into_model() {
                    Ok(todo) => todos.push(todo),
                    Err(report) => tracing::warn!(todo = %id, error = ?report, "a to-do was passed by"),
                }
            }
            let next = page.response_metadata.and_then(|meta| meta.next_cursor).filter(|next| !next.is_empty());
            match next {
                Some(next) => cursor = Some(next),
                None => return Ok(todos),
            }
        }
        Err(erris::report!(
            "todos.list still named a next page after {} pages: stopped rather than follow a cursor that may never end",
            self.max_pages
        ))
    }

    /// The name Slack shows for the user `user_id` (the display name, else the real name, else the handle), or
    /// `None` when Slack knows no such user. Takes the user scope `users:read`; without it this is an error
    /// naming `missing_scope`.
    pub async fn user_name(&self, user_id: &str) -> erris::Result<Option<String>> {
        // The id goes into the address as it is, so nothing but an id may be there.
        let plain_id = !user_id.is_empty() && user_id.chars().all(|c| c.is_ascii_alphanumeric());
        if !plain_id {
            return Err(erris::report!("{user_id:?} is not a Slack user id"));
        }
        let url = format!("{}/users.info?user={user_id}", self.base);
        let sent = self.http.get(&url).header(AUTHORIZATION, self.authorization.clone()).send().await;
        let response = sent.wrap_report("calling Slack's users.info")?;
        let status = response.status();
        if !status.is_success() {
            return Err(erris::report!("Slack answered users.info with HTTP {status}"));
        }
        let body = response.bytes().await.wrap_report("reading Slack's users.info answer")?;
        let answer: UserAnswer = serde_json::from_slice(&body).wrap_report("reading Slack's users.info answer")?;
        if !answer.ok {
            let code = answer.error.unwrap_or_else(|| "no error code".to_owned());
            if code == "user_not_found" {
                return Ok(None);
            }
            return Err(erris::report!("users.info answered {code}"));
        }
        let Some(user) = answer.user else {
            return Ok(None);
        };
        let profile = user.profile.unwrap_or_default();
        let name = [profile.display_name, user.real_name, profile.real_name, user.name]
            .into_iter()
            .flatten()
            .map(|name| name.trim().to_owned())
            .find(|name| !name.is_empty());
        Ok(name)
    }

    /// The web address of a message (`chat.getPermalink`), or `None` when Slack answers `message_not_found` or
    /// `channel_not_found`: the message was deleted, or the person cannot see its channel.
    pub async fn permalink(&self, channel_id: &str, message_ts: &str) -> erris::Result<Option<String>> {
        const METHOD: &str = "chat.getPermalink";
        let query = encode_pairs(&[("channel", channel_id), ("message_ts", message_ts)]);
        let url = format!("{}/{METHOD}?{query}", self.base);
        let request = self.http.get(url).header(AUTHORIZATION, self.authorization.clone());
        let body = send(METHOD, request).await?;
        let answer: PermalinkAnswer =
            serde_json::from_slice(&body).wrap_report(format_args!("reading Slack's {METHOD} answer"))?;
        if !answer.ok {
            let code = answer.error.unwrap_or_else(|| "no error code".to_owned());
            if code == "message_not_found" || code == "channel_not_found" {
                return Ok(None);
            }
            return Err(erris::report!("{METHOD} answered {code}"));
        }
        let Some(permalink) = answer.permalink.filter(|link| !link.is_empty()) else {
            return Err(erris::report!("{METHOD} answered ok without a permalink"));
        };
        Ok(Some(permalink))
    }

    /// A new manual to-do titled `title` (Slack takes 1 to 500 characters), due at `date_due` (unix seconds) or
    /// without a due date; the to-do as Slack stored it.
    pub async fn create(&self, title: &str, date_due: Option<i64>) -> erris::Result<SlackTodo> {
        let answer: OneTodo = self.call("todos.create", &CreateArgs { title, date_due }).await?;
        answer.todo.into_model()
    }

    /// Changes the fields of `update` that are set, leaving the others as they are; the to-do as Slack stored it.
    ///
    /// An update with no field set, or one that would snooze the to-do, is an error and makes no request: this
    /// client only reopens, completes and reschedules.
    pub async fn update(&self, todo_id: &str, update: &TodoUpdate) -> erris::Result<SlackTodo> {
        let TodoUpdate { status, date_due } = update;
        let status = match status {
            None => None,
            Some(TodoStatus::Pending) => Some("pending"),
            Some(TodoStatus::Completed) => Some("completed"),
            Some(TodoStatus::Snoozed) => {
                return Err(erris::report!("todos.update of {todo_id} would snooze it, which this client never does"));
            }
        };
        if status.is_none() && date_due.is_none() {
            return Err(erris::report!("todos.update of {todo_id} has nothing to change"));
        }
        let args = UpdateArgs { todo_id, status, date_due: *date_due };
        let answer: OneTodo = self.call("todos.update", &args).await?;
        answer.todo.into_model()
    }

    /// POSTs `args` as JSON to `method` and reads Slack's answer as `T` once it said `ok`. A rate limit is an error.
    async fn call<A: Serialize, T: DeserializeOwned>(&self, method: &'static str, args: &A) -> erris::Result<T> {
        let answer = self.call_once(method, args).await?;
        match answer {
            Answer::Read(read) => Ok(read),
            Answer::Limited(limited) => Err(limited.report(method)),
        }
    }

    /// [`Client::call`], but a rate limit is waited out, a few times: a listing is many pages against one limit
    /// per minute, and failing it at the limit would end the sync for good once the to-dos outgrow that limit.
    async fn call_waiting<A: Serialize, T: DeserializeOwned>(
        &self,
        method: &'static str,
        args: &A,
    ) -> erris::Result<T> {
        for _attempt in 0..RATE_LIMIT_WAITS {
            let answer = self.call_once(method, args).await?;
            let limited = match answer {
                Answer::Read(read) => return Ok(read),
                Answer::Limited(limited) => limited,
            };
            let wait = limited.retry_after.as_deref().and_then(|text| text.parse::<u64>().ok());
            match wait {
                Some(seconds) if seconds <= MAX_RATE_LIMIT_WAIT.as_secs() => {
                    tokio::time::sleep(Duration::from_secs(seconds.max(1))).await;
                }
                _ => return Err(limited.report(method)),
            }
        }
        self.call(method, args).await
    }

    /// One request. A rate limit is an answer, not an error: the caller may wait it out.
    async fn call_once<A: Serialize, T: DeserializeOwned>(
        &self,
        method: &'static str,
        args: &A,
    ) -> erris::Result<Answer<T>> {
        let body = serde_json::to_vec(args).wrap_report(format_args!("writing the arguments of {method}"))?;
        let url = format!("{}/{method}", self.base);
        let sent = self
            .http
            .post(&url)
            .header(AUTHORIZATION, self.authorization.clone())
            .header(CONTENT_TYPE, JSON_UTF8)
            .body(body)
            .send()
            .await;
        let response = sent.wrap_report(format_args!("calling Slack's {method}"))?;
        let status = response.status();
        if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
            let retry_after =
                response.headers().get(RETRY_AFTER).map(|value| value.to_str().unwrap_or("unreadable").to_owned());
            return Ok(Answer::Limited(RateLimited { retry_after }));
        }
        if !status.is_success() {
            return Err(erris::report!("Slack answered {method} with HTTP {status}"));
        }
        let body = response.bytes().await.wrap_report(format_args!("reading Slack's {method} answer"))?;
        let read = read_answer(method, &body)?;
        Ok(Answer::Read(read))
    }
}

enum Answer<T> {
    Read(T),
    Limited(RateLimited),
}

/// Slack's HTTP 429 and what its `Retry-After` header said.
pub(crate) struct RateLimited {
    pub(crate) retry_after: Option<String>,
}

impl RateLimited {
    pub(crate) fn report(&self, method: &str) -> erris::Report {
        match &self.retry_after {
            Some(wait) => erris::report!("Slack rate-limited {method} (HTTP 429), Retry-After: {wait}"),
            None => erris::report!("Slack rate-limited {method} (HTTP 429) with no Retry-After"),
        }
    }
}

/// `body` as `T` when Slack said `ok`; else an error naming `method` and Slack's code.
pub(crate) fn read_answer<T: DeserializeOwned>(method: &str, body: &[u8]) -> erris::Result<T> {
    let verdict: Verdict = serde_json::from_slice(body).wrap_report(format_args!("reading Slack's {method} answer"))?;
    if !verdict.ok {
        let code = verdict.error.unwrap_or_else(|| "no error code".to_owned());
        return Err(erris::report!("{method} answered {code}"));
    }
    serde_json::from_slice(body).wrap_report(format_args!("reading Slack's {method} answer"))
}

/// Slack's codes for a token that will never work again: the person revoked the app, left the workspace or was
/// deactivated, or the token expired. Every other code may pass on a later call.
const DEAD_TOKEN_CODES: [&str; 5] =
    ["invalid_auth", "token_revoked", "token_expired", "account_inactive", "not_authed"];

/// Whether an error of this crate says the token itself is dead (the person revoked the app, left, or the token
/// expired), as opposed to a failure that may pass: a rate limit, a missing scope, an outage, a lost connection.
///
/// True when any link of the error, context added by a caller included, is Slack's refusal
/// `<method> answered <code>` with one of the codes `invalid_auth`, `token_revoked`, `token_expired`,
/// `account_inactive`, `not_authed`.
#[must_use]
pub fn dead_token(error: &erris::Report) -> bool {
    error.chain().any(|link| names_dead_code(&link.as_error().to_string()))
}

/// Whether `text` holds ` answered <code>` with a dead-token code as a whole word.
fn names_dead_code(text: &str) -> bool {
    text.match_indices(" answered ").any(|(at, marker)| {
        let after = text.get(at + marker.len()..).unwrap_or_default();
        let code = after.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).next().unwrap_or_default();
        DEAD_TOKEN_CODES.contains(&code)
    })
}

#[derive(Serialize)]
struct ListArgs<'a> {
    status: &'static str,
    limit: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    cursor: Option<&'a str>,
}

#[derive(Serialize)]
struct CreateArgs<'a> {
    title: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    date_due: Option<i64>,
}

#[derive(Serialize)]
struct UpdateArgs<'a> {
    todo_id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    status: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    date_due: Option<i64>,
}

/// The answer of `users.info`.
#[derive(Deserialize)]
struct UserAnswer {
    ok: bool,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    user: Option<UserWire>,
}

#[derive(Deserialize)]
struct UserWire {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    real_name: Option<String>,
    #[serde(default)]
    profile: Option<ProfileWire>,
}

#[derive(Deserialize, Default)]
struct ProfileWire {
    #[serde(default)]
    display_name: Option<String>,
    #[serde(default)]
    real_name: Option<String>,
}

/// The answer of `chat.getPermalink`.
#[derive(Deserialize)]
struct PermalinkAnswer {
    ok: bool,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    permalink: Option<String>,
}

/// The fields every answer carries: whether it is a success, and Slack's code when it is not.
#[derive(Deserialize)]
struct Verdict {
    ok: bool,
    #[serde(default)]
    error: Option<String>,
}

/// One page of `todos.list`. `todos` is required: an answer without it is no empty tab.
#[derive(Deserialize)]
struct ListPage {
    todos: Vec<TodoWire>,
    #[serde(default)]
    response_metadata: Option<ResponseMetadata>,
}

#[derive(Deserialize)]
struct ResponseMetadata {
    #[serde(default)]
    next_cursor: Option<String>,
}

/// The answer of `todos.create` and `todos.update`.
#[derive(Deserialize)]
struct OneTodo {
    todo: TodoWire,
}

/// A to-do as Slack sends it; the fields the model does not hold (`date_completed`, any new one) are passed by.
#[derive(Deserialize)]
struct TodoWire {
    id: String,
    #[serde(default)]
    title: Option<String>,
    status: String,
    date_created: i64,
    #[serde(default)]
    date_due: Option<i64>,
    source_type: String,
    #[serde(default)]
    permalink: Option<String>,
    #[serde(default)]
    channel_id: Option<String>,
    #[serde(default)]
    message_ts: Option<String>,
}

impl TodoWire {
    /// The to-do in the model's words; a status this build does not know is an error naming it.
    fn into_model(self) -> erris::Result<SlackTodo> {
        let TodoWire { id, title, status, date_created, date_due, source_type, permalink, channel_id, message_ts } =
            self;
        let status = match status.as_str() {
            "pending" => TodoStatus::Pending,
            "completed" => TodoStatus::Completed,
            "snoozed" => TodoStatus::Snoozed,
            other => {
                return Err(erris::report!(
                    "Slack sent to-do {id} with the status {other:?}, which this client does not know"
                ));
            }
        };
        let source = match source_type.as_str() {
            "manual" => TodoSource::Manual,
            "message" => TodoSource::Message,
            "salesforce_task" => TodoSource::SalesforceTask,
            _ => TodoSource::Other(source_type),
        };
        Ok(SlackTodo {
            id,
            title: title.unwrap_or_default(),
            status,
            date_created,
            date_due,
            source,
            permalink,
            channel_id,
            message_ts,
        })
    }
}
