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
//! - Running it again is safe: it compares the snapshot with the to-dos as Slack lists them at that moment, so what
//!   an earlier run put back is `same` and sent nothing.
//! - A to-do of the snapshot missing from a listing that held to-dos this build could not read may be one of them:
//!   it is `unsure`, not `gone`, and nothing is sent for it.
//! - A short rate limit on an update is waited out and the update sent again; a limit that does not lift stops that
//!   person, with the count of their to-dos left, and running the command again finishes the job.
//! - A person connected now in another workspace than the snapshot's is passed by.
//! - One person or one to-do that fails is a warning and a count, and the others go on. The command fails only when
//!   the store cannot be read at the start, when the night is no date, or when there is no snapshot for it.
//! - Its own lines are logged at `info` at least, whatever `LOG` says: the operator always sees what it did.

use crate::fleet::rate_limited;
use erris::prelude::*;
use jiff::Timestamp;
use model::{SlackTodo, TodoSource, TodoStatus, TodoUpdate};
use std::collections::BTreeMap;
use std::fmt;
use std::time::Duration;
use store::{Snapshot, SnapshotTodo, Store};
use tracing_subscriber::filter::{EnvFilter, FilterExt, LevelFilter, Targets};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{Layer, fmt as log_fmt};

/// What the command waits between two updates and between two people, and between two pages of a listing, so a long
/// restore does not send Slack a burst of calls.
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
    /// In the snapshot, not in a list that held to-dos this build could not read: perhaps one of those, so nothing
    /// was sent.
    pub unsure: usize,
    /// Slack does not let them change (a Salesforce task).
    pub read_only: usize,
    /// Slack refused the change or the call failed.
    pub failed: usize,
    /// People passed by or stopped: not connected now, connected in another workspace, their list could not be read,
    /// or Slack's rate limit did not lift.
    pub people_failed: usize,
}

/// Starts the log of the command: JSON as `run` logs, filtered by `log` (`LOG`), but this binary's own lines at
/// `info` at least, so `LOG=warn` cannot hide what the command did or would do; `LOG` can still make them more
/// verbose.
pub fn start_log(log: &str) -> erris::Result<()> {
    let asked = EnvFilter::try_new(log).wrap_report("LOG is not a filter directive")?;
    let floor = Targets::new().with_target(env!("CARGO_CRATE_NAME"), LevelFilter::INFO);
    tracing_subscriber::registry()
        .with(log_fmt::layer().json().with_filter(asked.or(floor)))
        .try_init()
        .wrap_report("starting the log")
}

/// Puts the to-dos of the snapshot of `night` (`YYYY-MM-DD`) back as it holds them: everybody's, or with
/// `slack_user` only that person's. Without `apply` it only logs what it would change. With `apply`, `gap` is waited
/// between two updates and between two people; it is the gap between two pages of a listing either way.
///
/// No snapshot for `night` (or for that person) is an error that lists the nights there are (that person's); a
/// `night` that is no date, or a store that cannot be read, is the store's error. Anything else that fails, for one
/// person or one to-do, is a warning and a count.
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
        let nights = store.snapshot_nights(slack_user).await?;
        let whose = slack_user.map(|user| format!(" of Slack user {user}")).unwrap_or_default();
        let there = if nights.is_empty() { "none".to_owned() } else { nights.join(", ") };
        return Err(erris::report!("no snapshot{whose} for night {night}; the nights with one: {there}"));
    }
    let mut restored = Restored::default();
    for (at, snapshot) in snapshots.iter().enumerate() {
        if apply && at > 0 {
            tokio::time::sleep(gap).await;
        }
        restored.people = restored.people.saturating_add(1);
        restore_person(store, slack_api_url, snapshot, apply, gap, &mut restored).await;
    }
    let Restored { people, restored: put_back, same, gone, unsure, read_only, failed, people_failed } = restored;
    let end = if apply { "restore done" } else { "restore shown" };
    tracing::info!(
        night,
        apply,
        people,
        restored = put_back,
        same,
        gone,
        unsure,
        read_only,
        failed,
        people_failed,
        "{end}"
    );
    Ok(restored)
}

/// Counts a person passed by or stopped.
fn person_failed(restored: &mut Restored) {
    restored.people_failed = restored.people_failed.saturating_add(1);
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
            return person_failed(restored);
        }
        Err(report) => {
            tracing::warn!(slack_user, error = ?report, "the connection could not be read; nothing restored");
            return person_failed(restored);
        }
    };
    if connection.slack_team_id != snapshot.slack_team_id {
        tracing::warn!(
            slack_user,
            snapshot_team = %snapshot.slack_team_id,
            team = %connection.slack_team_id,
            "connected to another workspace now; nothing restored"
        );
        return person_failed(restored);
    }
    let listed = match slack::Client::new(slack_api_url, &connection.slack_token) {
        Ok(client) => client.list_all(gap).await.map(|listing| (client, listing)),
        Err(report) => Err(report),
    };
    let (client, listing) = match listed {
        Ok(listed) => listed,
        Err(report) => {
            tracing::warn!(slack_user, error = ?report, "the to-dos could not be listed; nothing restored");
            return person_failed(restored);
        }
    };
    if listing.unread > 0 {
        tracing::warn!(
            slack_user,
            unread = listing.unread,
            "Slack listed to-dos this build cannot read; a to-do of the snapshot missing from the list may be one"
        );
    }
    let now: BTreeMap<&str, &SlackTodo> = listing.todos.iter().map(|todo| (todo.id.as_str(), todo)).collect();
    let mut updated_before = false;
    for (at, kept) in snapshot.todos.iter().enumerate() {
        let todo = kept.todo_id.as_str();
        let Some(listed) = now.get(todo) else {
            let (done, due) = (kept.done, ShownDue(kept.due));
            if listing.unread > 0 {
                tracing::info!(slack_user, todo, done, %due, "not in the readable list: perhaps unreadable; nothing sent");
                restored.unsure = restored.unsure.saturating_add(1);
            } else {
                tracing::info!(slack_user, todo, done, %due, "in the snapshot, no longer in Slack: nothing to put back");
                restored.gone = restored.gone.saturating_add(1);
            }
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
        let sent = client.update_waiting(todo, &update).await;
        match sent {
            Ok(_) => {
                tracing::info!(slack_user, todo, %done, %due, "restored");
                restored.restored = restored.restored.saturating_add(1);
            }
            Err(report) if rate_limited(&report) => {
                let left = snapshot.todos.len().saturating_sub(at);
                tracing::warn!(
                    slack_user,
                    todo,
                    left,
                    error = ?report,
                    "Slack's rate limit did not lift; this person's to-dos from this one on were left: run the \
                     command again to finish"
                );
                return person_failed(restored);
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
