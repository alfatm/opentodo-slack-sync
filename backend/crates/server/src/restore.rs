//! The `restore` command: puts people's Slack to-dos back to the snapshot the nightly sync kept before it wrote
//! anything, should a night go wrong.
//!
//! - It restores what the service can change on a to-do, whether it is done and its due, through `todos.update`
//!   only. It never creates, deletes or retitles a to-do, and never touches one the snapshot does not hold: one made
//!   since, or one the night's listing could not read, is left alone; one gone since cannot be brought back.
//! - It only shows what it would change unless told to apply.
//! - The snapshot is a state, not a list of what the service did: a to-do the person changed themselves since the
//!   snapshot is put back as well.
//! - It touches neither OpenTodo nor the pairs' memory, by design: the next full sync finds Slack differing from what
//!   it remembers, reads that as a change made in Slack, and the tasks follow.
//! - Run it while no sync is under way: a pass running beside it would read a half-restored list as people's
//!   changes.
//! - One person or one to-do that fails is a warning and a count, and the others go on; only a night with no
//!   snapshot, or one that is no date, fails the command.

use erris::prelude::*;
use jiff::Timestamp;
use model::{SlackTodo, TodoSource, TodoStatus, TodoUpdate};
use std::collections::BTreeMap;
use std::fmt;
use std::time::Duration;
use store::{Snapshot, SnapshotTodo, Store};

/// What the command waits between two updates and between two people, and between two pages of a listing: inside
/// Slack's limits on `todos.update` and `todos.list`.
pub const GAP: Duration = Duration::from_millis(1500);

/// What a restore did, or would do, for everybody it looked at.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Restored {
    pub people: usize,
    /// To-dos put back (with `apply`) or that would be.
    pub restored: usize,
    /// Already as the snapshot has them.
    pub same: usize,
    /// In the snapshot, no longer in Slack's list: nothing can be put back.
    pub gone: usize,
    /// Slack does not let them change (a Salesforce task).
    pub read_only: usize,
    /// Slack refused the change or the call failed.
    pub failed: usize,
    /// People passed by: not connected now, or their list could not be read.
    pub people_failed: usize,
}

/// Puts the to-dos of the snapshot of `night` (`YYYY-MM-DD`) back as it holds them: everybody's, or with
/// `slack_user` only that person's. Without `apply` it only logs what it would change. With `apply`, `gap` is waited
/// between two updates and between two people; it is the gap between two pages of a listing either way.
///
/// No snapshot for `night` (or for that person) is an error that lists the nights there are; a `night` that is no
/// date is the store's error. Anything else that fails, for one person or one to-do, is a warning and a count.
pub async fn restore(
    store: &Store,
    slack_api_url: &str,
    night: &str,
    slack_user: Option<&str>,
    apply: bool,
    gap: Duration,
) -> erris::Result<Restored> {
    let snapshots = store.snapshots(night, slack_user).await?;
    if snapshots.is_empty() {
        let nights = store.snapshot_nights().await?;
        let whose = slack_user.map(|user| format!(" of Slack user {user}")).unwrap_or_default();
        let there = if nights.is_empty() { "none".to_owned() } else { nights.join(", ") };
        return Err(erris::report!("no snapshot{whose} for night {night}; the nights with a snapshot: {there}"));
    }
    let mut restored = Restored::default();
    for (at, snapshot) in snapshots.iter().enumerate() {
        if apply && at > 0 {
            tokio::time::sleep(gap).await;
        }
        restored.people = restored.people.saturating_add(1);
        restore_person(store, slack_api_url, snapshot, apply, gap, &mut restored).await;
    }
    let Restored { people, restored: put_back, same, gone, read_only, failed, people_failed } = restored;
    let end = if apply { "restore done" } else { "restore shown" };
    tracing::info!(night, apply, people, restored = put_back, same, gone, read_only, failed, people_failed, "{end}");
    Ok(restored)
}

/// One person's snapshot, counted into `restored`.
async fn restore_person(
    store: &Store,
    slack_api_url: &str,
    snapshot: &Snapshot,
    apply: bool,
    gap: Duration,
    restored: &mut Restored,
) {
    let slack_user = snapshot.slack_user_id.as_str();
    let connection = match store.connection_by_slack_user(slack_user).await {
        Ok(Some(connection)) => connection,
        Ok(None) => {
            tracing::warn!(slack_user, "not connected now; nothing restored");
            restored.people_failed = restored.people_failed.saturating_add(1);
            return;
        }
        Err(report) => {
            tracing::warn!(slack_user, error = ?report, "the connection could not be read; nothing restored");
            restored.people_failed = restored.people_failed.saturating_add(1);
            return;
        }
    };
    let listed = match slack::Client::new(slack_api_url, &connection.slack_token) {
        Ok(client) => client.list_all(gap).await.map(|listing| (client, listing)),
        Err(report) => Err(report),
    };
    let (client, listing) = match listed {
        Ok(listed) => listed,
        Err(report) => {
            tracing::warn!(slack_user, error = ?report, "the to-dos could not be listed; nothing restored");
            restored.people_failed = restored.people_failed.saturating_add(1);
            return;
        }
    };
    let now: BTreeMap<&str, &SlackTodo> = listing.todos.iter().map(|todo| (todo.id.as_str(), todo)).collect();
    let mut updated_before = false;
    for kept in &snapshot.todos {
        let todo = kept.todo_id.as_str();
        let Some(listed) = now.get(todo) else {
            tracing::info!(
                slack_user,
                todo,
                done = kept.done,
                due = %ShownDue(kept.due),
                "in the snapshot, no longer in Slack: nothing to put back"
            );
            restored.gone = restored.gone.saturating_add(1);
            continue;
        };
        let (done_now, due_now) = (listed.status == TodoStatus::Completed, sync::exact_due(listed));
        let update = update_back(kept, done_now, due_now);
        let Some(update) = update else {
            restored.same = restored.same.saturating_add(1);
            continue;
        };
        let done = Shift(done_now, kept.done);
        let due = Shift(ShownDue(due_now), ShownDue(kept.due));
        if listed.source == TodoSource::SalesforceTask {
            tracing::info!(slack_user, todo, %done, %due, "a Salesforce task: Slack does not let it change");
            restored.read_only = restored.read_only.saturating_add(1);
            continue;
        }
        if !apply {
            tracing::info!(slack_user, todo, %done, %due, "would restore");
            restored.restored = restored.restored.saturating_add(1);
            continue;
        }
        if updated_before {
            tokio::time::sleep(gap).await;
        }
        updated_before = true;
        match client.update(todo, &update).await {
            Ok(_) => {
                tracing::info!(slack_user, todo, %done, %due, "restored");
                restored.restored = restored.restored.saturating_add(1);
            }
            Err(report) => {
                tracing::warn!(slack_user, todo, %done, %due, error = ?report, "Slack did not take the restore");
                restored.failed = restored.failed.saturating_add(1);
            }
        }
    }
}

/// The update that puts a to-do now `done_now` and due `due_now` back as `kept` has it: the status only when the
/// done state differs, the due only when the due differs (`0` clears it); `None` when nothing differs.
fn update_back(kept: &SnapshotTodo, done_now: bool, due_now: Option<i64>) -> Option<TodoUpdate> {
    let status = (done_now != kept.done).then_some(if kept.done { TodoStatus::Completed } else { TodoStatus::Pending });
    let date_due = (due_now != kept.due).then_some(kept.due.unwrap_or(0));
    (status.is_some() || date_due.is_some()).then_some(TodoUpdate { status, date_due })
}

/// A value now and the one it is put back to: `now -> then`, or the value alone when they are the same.
struct Shift<T>(T, T);

impl<T: fmt::Display + PartialEq> fmt::Display for Shift<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self(now, then) = self;
        if now == then { write!(f, "{now}") } else { write!(f, "{now} -> {then}") }
    }
}

/// A due for a log line: the instant in UTC, or `none`.
#[derive(PartialEq, Eq)]
struct ShownDue(Option<i64>);

impl fmt::Display for ShownDue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self(due) = self;
        let Some(secs) = *due else { return write!(f, "none") };
        // Beyond the range jiff holds, the seconds as Slack sent them.
        match Timestamp::from_second(secs).ok() {
            Some(at) => write!(f, "{at}"),
            None => write!(f, "{secs}"),
        }
    }
}
