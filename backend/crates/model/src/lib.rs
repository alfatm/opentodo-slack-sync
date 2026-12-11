//! What the two sides hold, in the words both clients and the reconciliation share. No network, no clock.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// A to-do's state in Slack.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TodoStatus {
    Pending,
    Completed,
    /// Hidden in Slack until a time of its own; still not done.
    Snoozed,
}

/// Where Slack took a to-do from. It decides what the API lets a caller change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TodoSource {
    /// Typed by hand: the only kind whose title can change.
    Manual,
    /// A saved message.
    Message,
    /// Slack refuses to complete, reopen or reschedule it: Salesforce owns those.
    SalesforceTask,
    /// A value this build does not know, kept as Slack sent it.
    Other(String),
}

/// One entry of the user's To-dos tab, as `todos.list` returns it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlackTodo {
    /// Opaque and long; the key of the pair on the Slack side.
    pub id: String,
    pub title: String,
    pub status: TodoStatus,
    /// Unix seconds.
    pub date_created: i64,
    /// Unix seconds, as Slack sent it. A cleared due date arrives equal to `date_created`.
    pub date_due: Option<i64>,
    pub source: TodoSource,
    /// The saved message's link; absent on a manual to-do.
    pub permalink: Option<String>,
}

/// A change to one to-do for `todos.update`. A `None` leaves the field as it is.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TodoUpdate {
    /// Only `Pending` and `Completed` are ever sent.
    pub status: Option<TodoStatus>,
    /// Unix seconds; `0` clears the due date.
    pub date_due: Option<i64>,
}

/// A task's due value in OpenTodo's own shape.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Due {
    /// `YYYY-MM-DD`.
    pub date: String,
    /// `HH:MM`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time: Option<String>,
    /// An IANA zone; only together with `time`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tz: Option<String>,
}

/// Where an OpenTodo task came from, in OpenTodo's own shape. A task of this service has `kind` `import`,
/// `provider` `slack` and the to-do's id in `id`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Origin {
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

/// One OpenTodo task, tombstones included, with only the fields a pass reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Task {
    pub id: String,
    pub title: String,
    /// `None` is the Inbox, where OpenTodo refuses every custom field write.
    pub project_id: Option<String>,
    pub due: Option<Due>,
    /// Unix milliseconds.
    pub completed_at: Option<i64>,
    /// Unix milliseconds; set on a task in the Trash.
    pub deleted_at: Option<i64>,
    /// Unix milliseconds.
    pub created_at: i64,
    pub origin: Option<Origin>,
    /// Text values of custom fields by field definition id; values of another type are left out.
    pub fields: BTreeMap<String, String>,
}

/// A task to create.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewTask {
    pub title: String,
    /// Markdown; `None` when the title says it all.
    pub description: Option<String>,
    pub project_id: String,
    pub due: Option<Due>,
    pub origin: Origin,
    pub fields: BTreeMap<String, String>,
}

/// A change to one task. An outer `None` leaves the field as it is; `Some(None)` clears it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TaskPatch {
    /// Unix milliseconds.
    pub completed_at: Option<Option<i64>>,
    pub due: Option<Option<Due>>,
    /// Merged into the task's values key by key.
    pub fields: BTreeMap<String, String>,
}
