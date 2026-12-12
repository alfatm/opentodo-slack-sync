//! What the two sides hold, in the words both clients and the reconciliation share. No network, no clock.

use serde::{Deserialize, Serialize};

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
    /// The channel of the saved message; absent on a manual to-do.
    pub channel_id: Option<String>,
    /// The saved message's timestamp, its id within the channel; absent on a manual to-do.
    pub message_ts: Option<String>,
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

/// Where an OpenTodo task came from, in OpenTodo's own shape. A task of this service has `provider` `slack` and
/// either `kind` `import` with, in `id`, the key of its message (`message:<channel>:<ts>`) or, for a to-do of no
/// message, the to-do's id; or `kind` `url` with no `id` and, in `url`, the address that opens its message in the
/// Slack app, which names the message's channel and timestamp.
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
    /// Markdown; `None` when the task has none (OpenTodo's empty text reads as none).
    pub description: Option<String>,
    /// `None` is the Inbox.
    pub project_id: Option<String>,
    pub due: Option<Due>,
    /// Unix milliseconds.
    pub completed_at: Option<i64>,
    /// Unix milliseconds; set on a task in the Trash.
    pub deleted_at: Option<i64>,
    /// Unix milliseconds.
    pub created_at: i64,
    pub origin: Option<Origin>,
}

/// A task to create, always in the Inbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewTask {
    pub title: String,
    /// Markdown; `None` when the title says it all.
    pub description: Option<String>,
    pub due: Option<Due>,
    pub origin: Origin,
}

/// New words and place for a task: its title, its description (`None` clears it) and the Inbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rewrite {
    pub title: String,
    pub description: Option<String>,
    /// The origin to give the task; `None` leaves the one it has.
    pub origin: Option<Origin>,
}

/// A change to one task. An outer `None` leaves the field as it is; `Some(None)` clears it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TaskPatch {
    /// Unix milliseconds.
    pub completed_at: Option<Option<i64>>,
    pub due: Option<Option<Due>>,
}
