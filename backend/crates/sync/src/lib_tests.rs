//! Unit tests for [`crate::plan`], [`crate::push`] and the task of a message: hand-made to-dos, tasks and memory, in
//! Berlin's winter time (UTC+1).

use crate::{
    Context,
    Creation,
    Memory,
    PairChange,
    Paired,
    Plan,
    Reword,
    SavedMessage,
    Skip,
    SkipReason,
    Source,
    Template,
    Wording,
    address_message,
    app_address,
    exact_due,
    message_key,
    open_pairs,
    plan,
    push,
    rewords,
    task_for_message,
    task_of_message,
};
use erris::be;
use erris::prelude::*;
use jiff::tz::TimeZone;
use jiff::{Timestamp, civil};
use model::{Due, NewTask, Origin, Rewrite, SlackTodo, Task, TaskPatch, TodoSource, TodoStatus, TodoUpdate};
use std::collections::BTreeMap;
use std::sync::LazyLock;

const ZONE: &str = "Europe/Berlin";
const TEAM: &str = "T0TEAM";
const NOW_MS: i64 = 1_765_500_000_000;
/// When every test to-do was created; Slack writes a cleared due as this value.
const CREATED: i64 = 1_765_000_000;

fn zone() -> erris::Result<TimeZone> {
    Ok(TimeZone::get(ZONE)?)
}

/// Nobody is known by name.
static NO_NAMES: BTreeMap<String, String> = BTreeMap::new();
/// No to-do has a memory.
static NO_MEMORY: BTreeMap<String, Memory> = BTreeMap::new();
/// Slack told nothing about any message.
static NO_SOURCES: BTreeMap<String, Source> = BTreeMap::new();
/// The standard wording.
static STANDARD: LazyLock<Template> = LazyLock::new(Template::standard);
/// No to-do is remembered as the pair of a task.
static NO_PAIRS: BTreeMap<String, String> = BTreeMap::new();

/// A pass that remembers `memory` but no pair's task, over a list Slack gave whole.
fn ctx<'a>(tz: &'a TimeZone, memory: &'a BTreeMap<String, Memory>) -> Context<'a> {
    Context {
        tz,
        tz_name: ZONE,
        default_time: civil::time(9, 0, 0, 0),
        now_ms: NOW_MS,
        names: &NO_NAMES,
        memory,
        team_id: TEAM,
        sources: &NO_SOURCES,
        app_links: true,
        template: &STANDARD,
        paired: &NO_PAIRS,
        unread_todos: false,
    }
}

/// Unix seconds of an RFC 3339 instant.
fn secs(at: &str) -> erris::Result<i64> {
    Ok(at.parse::<Timestamp>()?.as_second())
}

fn due(date: &str, time: Option<&str>, tz: Option<&str>) -> Due {
    Due { date: date.into(), time: time.map(str::to_owned), tz: tz.map(str::to_owned) }
}

/// A due as the pass writes it in Berlin.
fn berlin(date: &str, time: &str) -> Due {
    due(date, Some(time), Some(ZONE))
}

fn pending(due: Option<i64>) -> Memory {
    Memory { done: false, due }
}

fn completed(due: Option<i64>) -> Memory {
    Memory { done: true, due }
}

/// `T1` remembers `memory`.
fn remembers(memory: Memory) -> BTreeMap<String, Memory> {
    BTreeMap::from([("T1".to_owned(), memory)])
}

fn todo(id: &str, status: TodoStatus, date_due: Option<i64>) -> SlackTodo {
    SlackTodo {
        id: id.into(),
        title: "Call Bob".into(),
        status,
        date_created: CREATED,
        date_due,
        source: TodoSource::Manual,
        permalink: None,
        channel_id: None,
        message_ts: None,
    }
}

/// A pending to-do of a saved message in channel `C024BE91L`, titled `title`.
fn message(title: &str) -> SlackTodo {
    SlackTodo {
        title: title.into(),
        source: TodoSource::Message,
        permalink: Some("https://acme.slack.com/archives/C024BE91L/p1700000000000100".into()),
        channel_id: Some("C024BE91L".into()),
        message_ts: Some("1700000000.000100".into()),
        ..todo("T1", TodoStatus::Pending, None)
    }
}

fn slack_origin(todo_id: &str) -> Option<Origin> {
    Some(Origin { kind: "import".into(), provider: Some("slack".into()), id: Some(todo_id.into()), url: None })
}

/// A live, open task in a project, paired with `todo_id`.
fn task(id: &str, todo_id: &str) -> Task {
    Task {
        id: id.into(),
        title: "Call Bob".into(),
        description: None,
        project_id: Some("project-1".into()),
        due: None,
        completed_at: None,
        deleted_at: None,
        created_at: 1,
        origin: slack_origin(todo_id),
    }
}

fn pair(slack: Option<TodoUpdate>, task: Option<TaskPatch>, remember: Option<Memory>) -> PairChange {
    PairChange {
        todo_id: "T1".into(),
        task_id: "k1".into(),
        slack,
        task,
        remember,
        task_if_refused: None,
        remember_if_refused: None,
        gone: false,
        replaces: None,
    }
}

/// What [`plan`] gives for the pair of `task_id` whose to-do `todo_id` is gone from Slack: nothing for Slack, the
/// task patch if any, and the memory to keep.
fn gone(todo_id: &str, task_id: &str, task: Option<TaskPatch>, remember: Memory) -> PairChange {
    PairChange {
        todo_id: todo_id.into(),
        task_id: task_id.into(),
        slack: None,
        task,
        remember: Some(remember),
        task_if_refused: None,
        remember_if_refused: None,
        gone: true,
        replaces: None,
    }
}

/// Each to-do id of `pairs` remembered as the pair of its task id.
fn pairs_of(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs.iter().map(|(todo_id, task_id)| ((*todo_id).to_owned(), (*task_id).to_owned())).collect()
}

fn only_pairs(pairs: Vec<PairChange>) -> Plan {
    Plan { create: Vec::new(), pairs, skipped: Vec::new() }
}

fn only_skips(skipped: Vec<Skip>) -> Plan {
    Plan { create: Vec::new(), pairs: Vec::new(), skipped }
}

fn empty() -> Plan {
    only_pairs(Vec::new())
}

fn skip(todo_id: &str, task_id: &str, reason: SkipReason) -> Skip {
    Skip { todo_id: Some(todo_id.into()), task_id: Some(task_id.into()), reason }
}

/// Applies a plan the way the two services and the caller would: a created task gets an id in the Inbox, Slack
/// writes a cleared due as the creation time, and the memory takes what the plan says to remember.
fn apply(
    todos: &mut [SlackTodo],
    tasks: &mut Vec<Task>,
    memory: &mut BTreeMap<String, Memory>,
    plan: &Plan,
) -> erris::Result<()> {
    for (n, creation) in plan.create.iter().enumerate() {
        let new = &creation.task;
        tasks.push(Task {
            id: format!("new-{n}"),
            title: new.title.clone(),
            description: new.description.clone(),
            project_id: None,
            due: new.due.clone(),
            completed_at: None,
            deleted_at: None,
            created_at: NOW_MS,
            origin: Some(new.origin.clone()),
        });
        memory.insert(creation.todo_id.clone(), creation.remember);
    }
    for change in &plan.pairs {
        if let Some(update) = &change.slack {
            let todo = be::some!(todos.iter_mut().find(|todo| todo.id == change.todo_id))?;
            if let Some(status) = update.status {
                todo.status = status;
            }
            if let Some(date_due) = update.date_due {
                todo.date_due = Some(if date_due == 0 { todo.date_created } else { date_due });
            }
        }
        if let Some(patch) = &change.task {
            let task = be::some!(tasks.iter_mut().find(|task| task.id == change.task_id))?;
            if let Some(completed_at) = patch.completed_at {
                task.completed_at = completed_at;
            }
            if let Some(due) = &patch.due {
                task.due = due.clone();
            }
        }
        if let Some(remember) = change.remember {
            memory.insert(change.todo_id.clone(), remember);
        }
    }
    Ok(())
}

/// Plans, applies, plans again: the first pass must change something and the second nothing.
fn converges(
    name: &str,
    mut todos: Vec<SlackTodo>,
    mut tasks: Vec<Task>,
    mut memory: BTreeMap<String, Memory>,
) -> erris::Result<()> {
    let tz = zone()?;
    let first = plan(&todos, &tasks, &ctx(&tz, &memory));
    be::sure!(!first.is_empty(), "{name}: the first pass changed nothing")?;
    apply(&mut todos, &mut tasks, &mut memory, &first)?;
    let second = plan(&todos, &tasks, &ctx(&tz, &memory));
    be::sure!(second.is_empty(), "{name}: the second pass is not empty: {second:?}")?;
    Ok(())
}

/// A pending to-do without a task gets one with its origin and its due in the zone, and the memory to keep; a
/// completed one gets nothing; a blank title becomes `Slack to-do`. Mutations: origin or permalink dropped, the due
/// written in UTC, the memory not returned or keyed by another id, a completed to-do created, a blank title kept.
#[test]
fn a_new_pending_todo_gets_a_task_and_a_completed_one_nothing() -> erris::Result<()> {
    let tz = zone()?;
    let at = secs("2026-12-12T08:30:00Z")?;
    let mut pending_todo = todo("T1", TodoStatus::Pending, Some(at));
    pending_todo.permalink = Some("https://slack.example/archives/C1/p1".into());
    let mut blank = todo("T2", TodoStatus::Pending, None);
    blank.title = "  \t".into();
    let done = todo("T3", TodoStatus::Completed, Some(at));

    let got = plan(&[pending_todo, blank, done], &[], &ctx(&tz, &NO_MEMORY));
    let origin = |id: &str, url: Option<&str>| {
        Origin {
            kind: "import".into(),
            provider: Some("slack".into()),
            id: Some(id.into()),
            url: url.map(str::to_owned),
        }
    };
    let want = Plan {
        create: vec![
            Creation {
                todo_id: "T1".into(),
                task: NewTask {
                    title: "Call Bob".into(),
                    description: None,
                    due: Some(berlin("2026-12-12", "09:30")),
                    origin: origin("T1", Some("https://slack.example/archives/C1/p1")),
                },
                remember: pending(Some(at)),
            },
            Creation {
                todo_id: "T2".into(),
                task: NewTask { title: "Slack to-do".into(), description: None, due: None, origin: origin("T2", None) },
                remember: pending(None),
            },
        ],
        pairs: Vec::new(),
        skipped: Vec::new(),
    };
    be::eq!(got, want)?;
    Ok(())
}

/// A saved message's task starts with a link that opens the message in the Slack app, then the message's date and
/// the full text; a manual to-do, or a message to-do missing its channel or its timestamp, gets no link and no date.
/// Mutations: the link left out or put after the text, no blank line between the blocks, the team, channel or message
/// taken from the wrong value, a link made from half the address, a date on a to-do without a message.
#[test]
fn a_saved_message_links_into_the_slack_app() -> erris::Result<()> {
    let tz = zone()?;
    let made = |todo: SlackTodo| -> erris::Result<NewTask> {
        let got = plan(&[todo], &[], &ctx(&tz, &NO_MEMORY));
        Ok(be::some!(got.create.into_iter().next())?.task)
    };

    let one_line = made(message("Call Bob"))?;
    be::eq!(one_line.title, format!("{DATE}: Call Bob"))?;
    be::eq!(one_line.description, Some(format!("{APP_LINK}\n\n{DATE}\n\nCall Bob")))?;

    let multi_line = made(message("Call Bob\nabout the &lt;budget&gt;"))?;
    be::eq!(multi_line.description, Some(format!("{APP_LINK}\n\n{DATE}\n\nCall Bob\nabout the <budget>")))?;

    let manual = made(todo("T1", TodoStatus::Pending, None))?;
    be::eq!((manual.title.as_str(), manual.description), ("Call Bob", None))?;
    let no_ts = made(SlackTodo { message_ts: None, ..message("Call Bob") })?;
    be::eq!((no_ts.title.as_str(), no_ts.description), ("Call Bob", None))?;
    let no_channel = made(SlackTodo { channel_id: None, ..message("Call Bob\nand Ann") })?;
    be::eq!((no_channel.title.as_str(), no_channel.description.as_deref()), ("Call Bob", Some("Call Bob\nand Ann")))?;
    Ok(())
}

/// The values of the Slack app link are percent-encoded: the unreserved characters pass, every other byte is `%XX`.
/// Mutations: a value written raw (a `&` or `=` in it would end the parameter), a multi-byte character encoded as one
/// escape or in lower case, an unreserved character escaped.
#[test]
fn the_slack_app_link_encodes_its_values() -> erris::Result<()> {
    let tz = zone()?;
    let memory = BTreeMap::new();
    let odd = Context { team_id: "T-._~ /ü", ..ctx(&tz, &memory) };
    let todo = SlackTodo {
        channel_id: Some("C1?".into()),
        message_ts: Some("1700000000.000100&x=1".into()),
        ..message("Call Bob")
    };
    let got = plan(&[todo], &[], &odd);
    let made = be::some!(got.create.first())?;
    be::eq!(
        made.task.description.as_deref().and_then(|description| description.lines().next()),
        Some("[Open in Slack](slack://channel?team=T-._~%20%2F%C3%BC&id=C1%3F&message=1700000000.000100%26x%3D1)")
    )?;
    Ok(())
}

/// Slack completing or reopening a to-do moves the task with it, never Slack. Mutations: `completed_at` not set or
/// set to another time, a reopened task left completed, a Slack update echoed back, the memory not advanced.
#[test]
fn a_status_changed_in_slack_moves_the_task() -> erris::Result<()> {
    let tz = zone()?;
    let memory = remembers(pending(None));
    let got = plan(&[todo("T1", TodoStatus::Completed, None)], &[task("k1", "T1")], &ctx(&tz, &memory));
    let patch = TaskPatch { completed_at: Some(Some(NOW_MS)), due: None };
    be::eq!(got, only_pairs(vec![pair(None, Some(patch), Some(completed(None)))]))?;

    let memory = remembers(completed(None));
    let mut done = task("k1", "T1");
    done.completed_at = Some(5);
    let reopened = plan(&[todo("T1", TodoStatus::Pending, None)], &[done], &ctx(&tz, &memory));
    let patch = TaskPatch { completed_at: Some(None), due: None };
    be::eq!(reopened, only_pairs(vec![pair(None, Some(patch), Some(pending(None)))]))?;
    Ok(())
}

/// OpenTodo completing or reopening a task moves the to-do, and only the memory learns the new state. Mutations:
/// the Slack status not sent or inverted, `completed_at` rewritten on the task, the memory left behind.
#[test]
fn a_status_changed_in_opentodo_moves_the_todo() -> erris::Result<()> {
    let tz = zone()?;
    let memory = remembers(pending(None));
    let mut done = task("k1", "T1");
    done.completed_at = Some(5);
    let got = plan(&[todo("T1", TodoStatus::Pending, None)], &[done], &ctx(&tz, &memory));
    let update = TodoUpdate { status: Some(TodoStatus::Completed), date_due: None };
    be::eq!(got, only_pairs(vec![pair(Some(update), None, Some(completed(None)))]))?;

    let memory = remembers(completed(None));
    let reopened = plan(&[todo("T1", TodoStatus::Completed, None)], &[task("k1", "T1")], &ctx(&tz, &memory));
    let update = TodoUpdate { status: Some(TodoStatus::Pending), date_due: None };
    be::eq!(reopened, only_pairs(vec![pair(Some(update), None, Some(pending(None)))]))?;
    Ok(())
}

/// When both sides changed an attribute, Slack wins: two different new dues give the task Slack's, and a status
/// both sides moved sends nothing to Slack. Mutations: the OpenTodo branch checked first, either side's change
/// echoed to the other.
#[test]
fn when_both_sides_changed_slack_wins() -> erris::Result<()> {
    let tz = zone()?;
    let old = secs("2026-12-12T08:30:00Z")?;
    let slack_new = secs("2026-12-13T16:00:00Z")?;
    let memory = remembers(pending(Some(old)));
    let mut moved = task("k1", "T1");
    moved.due = Some(berlin("2026-12-20", "11:00"));
    let got = plan(&[todo("T1", TodoStatus::Pending, Some(slack_new))], &[moved], &ctx(&tz, &memory));
    let patch = TaskPatch { due: Some(Some(berlin("2026-12-13", "17:00"))), ..TaskPatch::default() };
    be::eq!(got, only_pairs(vec![pair(None, Some(patch), Some(pending(Some(slack_new))))]))?;

    let memory = remembers(pending(None));
    let mut done = task("k1", "T1");
    done.completed_at = Some(5);
    let got = plan(&[todo("T1", TodoStatus::Completed, None)], &[done], &ctx(&tz, &memory));
    be::eq!(got, only_pairs(vec![pair(None, None, Some(completed(None)))]))?;
    Ok(())
}

/// A due moved in Slack is written on the task in the zone; one moved in OpenTodo (with its own zone, or date-only
/// at the default time) or cleared there goes to Slack; Slack's cleared form reads as no due. Mutations: the task
/// due written in UTC, the task's own `tz` ignored, `default_time` ignored, a clear sent as `None` instead of `0`,
/// `date_due == date_created` read as a due.
#[test]
fn a_due_changed_on_one_side_moves_the_other() -> erris::Result<()> {
    let tz = zone()?;
    let at = secs("2026-12-12T08:30:00Z")?;
    let memory = remembers(pending(Some(at)));
    let with_due = |due: Option<Due>| {
        let mut paired = task("k1", "T1");
        paired.due = due;
        paired
    };

    let moved = secs("2026-12-13T16:00:00Z")?;
    let got = plan(
        &[todo("T1", TodoStatus::Pending, Some(moved))],
        &[with_due(Some(berlin("2026-12-12", "09:30")))],
        &ctx(&tz, &memory),
    );
    let patch = TaskPatch { due: Some(Some(berlin("2026-12-13", "17:00"))), ..TaskPatch::default() };
    be::eq!(got, only_pairs(vec![pair(None, Some(patch), Some(pending(Some(moved))))]))?;

    let cases = [
        (
            "date, time and zone",
            Some(due("2026-12-14", Some("10:15"), Some("America/New_York"))),
            "2026-12-14T15:15:00Z",
        ),
        ("date only", Some(due("2026-12-15", None, None)), "2026-12-15T08:00:00Z"),
        ("time without zone", Some(due("2026-12-15", Some("18:45"), None)), "2026-12-15T17:45:00Z"),
    ];
    for (name, task_due, want_at) in cases {
        let want = secs(want_at)?;
        let got = plan(&[todo("T1", TodoStatus::Pending, Some(at))], &[with_due(task_due)], &ctx(&tz, &memory));
        let update = TodoUpdate { status: None, date_due: Some(want) };
        be::eq!(got, only_pairs(vec![pair(Some(update), None, Some(pending(Some(want))))]), "{name}")?;
    }

    let cleared = plan(&[todo("T1", TodoStatus::Pending, Some(at))], &[with_due(None)], &ctx(&tz, &memory));
    let update = TodoUpdate { status: None, date_due: Some(0) };
    be::eq!(cleared, only_pairs(vec![pair(Some(update), None, Some(pending(None)))]))?;

    let slack_cleared = plan(
        &[todo("T1", TodoStatus::Pending, Some(CREATED))],
        &[with_due(Some(berlin("2026-12-12", "09:30")))],
        &ctx(&tz, &memory),
    );
    let patch = TaskPatch { due: Some(None), ..TaskPatch::default() };
    be::eq!(slack_cleared, only_pairs(vec![pair(None, Some(patch), Some(pending(None)))]))?;
    Ok(())
}

/// Slack's seconds are dropped: the task shows the minute, the memory keeps the floored value, and nothing
/// moves on the next pass. Mutations: the memory keeps the seconds (the next pass sees a Slack change every time),
/// the comparison made against the raw `date_due`.
#[test]
fn seconds_in_a_slack_due_do_not_ping_pong() -> erris::Result<()> {
    let tz = zone()?;
    let raw = secs("2026-12-12T08:30:37Z")?;
    let floored = secs("2026-12-12T08:30:00Z")?;
    let mut todos = vec![todo("T1", TodoStatus::Pending, Some(raw))];
    let mut tasks = Vec::new();
    let mut memory = BTreeMap::new();
    let first = plan(&todos, &tasks, &ctx(&tz, &memory));
    let created = be::some!(first.create.first())?;
    be::eq!(created.task.due, Some(berlin("2026-12-12", "09:30")))?;
    be::eq!(created.remember, pending(Some(floored)))?;

    apply(&mut todos, &mut tasks, &mut memory, &first)?;
    be::eq!(plan(&todos, &tasks, &ctx(&tz, &memory)), empty())?;
    Ok(())
}

/// `exact_due` keeps Slack's seconds where the pass's own reading floors the same due to the minute, and reads no
/// due from an absent one, zero, a negative one or one equal to the creation time (Slack's cleared due). Mutations:
/// the exact due floored, the cleared form or a non-positive value read as a due.
#[test]
fn an_exact_due_keeps_the_seconds_and_no_cleared_due() -> erris::Result<()> {
    let raw = secs("2026-12-12T08:30:37Z")?;
    let due = todo("T1", TodoStatus::Pending, Some(raw));
    be::eq!(exact_due(&due), Some(raw))?;
    be::eq!(crate::slack_due(&due), Some(secs("2026-12-12T08:30:00Z")?))?;
    for none in [None, Some(0), Some(-60), Some(CREATED)] {
        be::eq!(exact_due(&todo("T1", TodoStatus::Pending, none)), None, "{none:?}")?;
    }
    Ok(())
}

/// A task in the Trash completes its pending to-do once (from the oldest tombstone) and is never patched or
/// recreated; the memory learns the to-do as completed; a completed to-do with a trashed task is left alone.
/// Mutations: a `NewTask` for a trashed pair, a task patch on a tombstone, the newer tombstone picked, the memory not
/// returned, a completed to-do sent again.
#[test]
fn a_trashed_task_completes_its_todo_and_is_never_recreated() -> erris::Result<()> {
    let tz = zone()?;
    let memory = remembers(pending(None));
    let mut newer = task("k2", "T1");
    newer.created_at = 9;
    newer.deleted_at = Some(10);
    let mut older = task("k1", "T1");
    older.deleted_at = Some(11);
    let tasks = vec![newer, older];

    let got = plan(&[todo("T1", TodoStatus::Pending, None)], &tasks, &ctx(&tz, &memory));
    let update = TodoUpdate { status: Some(TodoStatus::Completed), date_due: None };
    be::eq!(got, only_pairs(vec![pair(Some(update), None, Some(completed(None)))]))?;

    be::eq!(plan(&[todo("T1", TodoStatus::Completed, None)], &tasks, &ctx(&tz, &memory)), empty())?;
    Ok(())
}

/// The Trash completes a to-do once. Reopened in Slack afterwards, it stays open: only its owner can have done
/// that. Taken back out of the Trash, the task reads as reopened in OpenTodo and reopens the to-do. Mutations:
/// the memory not read for a trashed task (the to-do is completed again on every pass), a restored task completed
/// because Slack is.
#[test]
fn the_trash_completes_a_todo_once_and_a_restore_reopens_it() -> erris::Result<()> {
    let tz = zone()?;
    let memory = remembers(completed(None));
    let mut trashed = task("k1", "T1");
    trashed.deleted_at = Some(10);
    let reopened_in_slack = plan(&[todo("T1", TodoStatus::Pending, None)], &[trashed], &ctx(&tz, &memory));
    be::eq!(reopened_in_slack, only_skips(vec![skip("T1", "k1", SkipReason::ReopenedAfterTrash)]))?;

    let restored = task("k1", "T1");
    let got = plan(&[todo("T1", TodoStatus::Completed, None)], &[restored], &ctx(&tz, &memory));
    let reopen = TodoUpdate { status: Some(TodoStatus::Pending), date_due: None };
    be::eq!(got, only_pairs(vec![pair(Some(reopen), None, Some(pending(None)))]))?;
    Ok(())
}

/// A trashed task keeps the due it remembered, so a due Slack moved before the Trash still reaches the task when it
/// is restored; a trashed task in the Inbox completes its to-do the same way. Mutations: the Trash memory taking
/// Slack's current due (the restore then sends the task's old due to Slack), a trashed Inbox task left alone.
#[test]
fn the_trash_keeps_the_remembered_due_also_in_the_inbox() -> erris::Result<()> {
    let tz = zone()?;
    let moved = secs("2026-12-12T08:30:00Z")?;
    let memory = remembers(pending(Some(1_765_000_800)));
    let mut trashed = task("k1", "T1");
    trashed.deleted_at = Some(10);
    let update = TodoUpdate { status: Some(TodoStatus::Completed), date_due: None };
    let want = only_pairs(vec![pair(Some(update), None, Some(completed(Some(1_765_000_800))))]);
    let got = plan(&[todo("T1", TodoStatus::Pending, Some(moved))], &[trashed.clone()], &ctx(&tz, &memory));
    be::eq!(got, want)?;

    trashed.project_id = None;
    let got = plan(&[todo("T1", TodoStatus::Pending, Some(moved))], &[trashed], &ctx(&tz, &memory));
    be::eq!(got, want)?;
    Ok(())
}

/// A to-do Slack lists twice, as it may when the list shifts between pages, makes one task and one change of a
/// pair. Mutation: the second sight planned like the first.
#[test]
fn a_todo_listed_twice_makes_one_task() -> erris::Result<()> {
    let tz = zone()?;
    let twice = [todo("T1", TodoStatus::Pending, None), todo("T1", TodoStatus::Pending, None)];
    be::eq!(plan(&twice, &[], &ctx(&tz, &NO_MEMORY)).create.len(), 1)?;

    let memory = remembers(pending(None));
    let mut done = task("k1", "T1");
    done.completed_at = Some(5);
    be::eq!(plan(&twice, &[done], &ctx(&tz, &memory)).pairs.len(), 1)?;
    Ok(())
}

/// When Slack refuses an update, what Slack itself changed still reaches the task, and the memory learns that
/// much only. Here the task's due moved (for Slack) while the to-do was completed in Slack (for the task).
/// Mutations: no fallback (one refused update holds the pair for good), a fallback that also remembers the due
/// Slack never took (the next pass would then move the task's due back).
#[test]
fn what_slack_changed_reaches_the_task_even_when_slack_refuses_the_update() -> erris::Result<()> {
    let tz = zone()?;
    let memory = remembers(pending(None));
    let mut moved = task("k1", "T1");
    moved.due = Some(berlin("2026-12-20", "11:00"));
    let got = plan(&[todo("T1", TodoStatus::Completed, None)], &[moved], &ctx(&tz, &memory));
    let at = secs("2026-12-20T10:00:00Z")?;
    let expected = PairChange {
        todo_id: "T1".into(),
        task_id: "k1".into(),
        slack: Some(TodoUpdate { status: None, date_due: Some(at) }),
        task: Some(TaskPatch { completed_at: Some(Some(NOW_MS)), due: None }),
        remember: Some(completed(Some(at))),
        task_if_refused: Some(TaskPatch { completed_at: Some(Some(NOW_MS)), due: None }),
        remember_if_refused: Some(completed(None)),
        gone: false,
        replaces: None,
    };
    be::eq!(got, only_pairs(vec![expected]))?;

    // Only OpenTodo changed: nothing came from Slack, so a refusal leaves the task and the memory as they are.
    let mut only_task = task("k1", "T1");
    only_task.completed_at = Some(5);
    let got = plan(&[todo("T1", TodoStatus::Pending, None)], &[only_task], &ctx(&tz, &memory));
    let fallback = got.pairs.first().map(|pair| (pair.task_if_refused.clone(), pair.remember_if_refused));
    be::eq!(fallback, Some((None, None)))?;
    Ok(())
}

/// A pair that only needs its memory written (none yet, and the task already matches Slack) is a change of its
/// own with nothing to send to either side. Mutations: a pair planned only when something is sent (the memory is
/// then never written, and Slack overrides every later change made in OpenTodo), something sent to either side.
#[test]
fn a_pair_without_memory_that_matches_slack_only_learns_it() -> erris::Result<()> {
    let at = secs("2026-12-12T08:30:00Z")?;
    let tz = zone()?;
    let mut matching = task("k1", "T1");
    matching.due = Some(berlin("2026-12-12", "09:30"));
    let todos = vec![todo("T1", TodoStatus::Pending, Some(at))];
    let got = plan(&todos, std::slice::from_ref(&matching), &ctx(&tz, &NO_MEMORY));
    be::eq!(got, only_pairs(vec![pair(None, None, Some(pending(Some(at))))]))?;
    converges("only the memory", todos, vec![matching], BTreeMap::new())
}

/// A task without memory whose due cannot be read keeps that due. Mutation: an unreadable due cleared because
/// Slack has none.
#[test]
fn without_memory_an_unreadable_task_due_is_kept() -> erris::Result<()> {
    let tz = zone()?;
    let mut odd = task("k1", "T1");
    odd.due = Some(due("2026-12-20", Some("11:00"), Some("Nowhere/Zone")));
    let got = plan(&[todo("T1", TodoStatus::Pending, None)], &[odd], &ctx(&tz, &NO_MEMORY));
    be::eq!(got, only_pairs(vec![pair(None, None, Some(pending(None)))]))?;
    Ok(())
}

/// A pair in the Inbox is reconciled like any other: Slack completing the to-do completes the task. Mutation: the
/// Inbox skipped.
#[test]
fn an_inbox_pair_is_reconciled() -> erris::Result<()> {
    let tz = zone()?;
    let memory = remembers(pending(None));
    let mut inbox = task("k1", "T1");
    inbox.project_id = None;
    let got = plan(&[todo("T1", TodoStatus::Completed, None)], &[inbox], &ctx(&tz, &memory));
    let patch = TaskPatch { completed_at: Some(Some(NOW_MS)), due: None };
    be::eq!(got, only_pairs(vec![pair(None, Some(patch), Some(completed(None)))]))?;
    Ok(())
}

/// Without a memory a pair is merged: a task done in OpenTodo completes its pending to-do, and where both sides have
/// a different due Slack's wins; the memory learns the state Slack will have, and a refused update leaves the task
/// with Slack's due and the memory with Slack's current state. The memory of another to-do is not this one's.
/// Mutations: the task reopened because Slack is pending (Slack as the truth), Slack's due not winning, the memory
/// taking Slack's state before the update, the fallback carrying the task's own change, the memory looked up by
/// another key.
#[test]
fn without_memory_a_pair_is_merged() -> erris::Result<()> {
    let tz = zone()?;
    let at = secs("2026-12-12T08:30:00Z")?;
    let others = BTreeMap::from([("T-other".to_owned(), completed(None)), ("k1".to_owned(), completed(None))]);
    let mut unknown = task("k1", "T1");
    unknown.completed_at = Some(5);
    unknown.due = Some(berlin("2026-12-20", "11:00"));
    let got = plan(&[todo("T1", TodoStatus::Pending, Some(at))], &[unknown], &ctx(&tz, &others));
    let patch = TaskPatch { completed_at: None, due: Some(Some(berlin("2026-12-12", "09:30"))) };
    let want = PairChange {
        slack: Some(TodoUpdate { status: Some(TodoStatus::Completed), date_due: None }),
        task: Some(patch.clone()),
        remember: Some(completed(Some(at))),
        task_if_refused: Some(patch),
        remember_if_refused: Some(pending(Some(at))),
        ..pair(None, None, None)
    };
    be::eq!(got, only_pairs(vec![want]))?;
    Ok(())
}

/// A task completed in OpenTodo whose to-do is pending and has no memory (made by the shortcut and completed before
/// the first pass) completes the to-do and is left untouched; applied, the next pass is empty. Mutation: the task
/// reopened to match Slack, which undid the person's work on the first pass.
#[test]
fn without_memory_a_task_done_in_opentodo_completes_its_todo() -> erris::Result<()> {
    let tz = zone()?;
    let done = Task { completed_at: Some(5), ..task("k1", "T1") };
    let todos = vec![todo("T1", TodoStatus::Pending, None)];
    let got = plan(&todos, std::slice::from_ref(&done), &ctx(&tz, &NO_MEMORY));
    let want = PairChange {
        remember_if_refused: Some(pending(None)),
        ..pair(Some(TodoUpdate { status: Some(TodoStatus::Completed), date_due: None }), None, Some(completed(None)))
    };
    be::eq!(got, only_pairs(vec![want]))?;
    converges("done in OpenTodo", todos, vec![done], BTreeMap::new())
}

/// A task with a due and a to-do without one, and no memory: Slack gets the task's due. The reverse, a to-do with a
/// due and a task without, gives the task Slack's. Mutations: Slack's missing due taken as the truth (the task's due
/// cleared), the due not sent to Slack, the task left without Slack's due.
#[test]
fn without_memory_a_due_only_one_side_has_goes_to_the_other() -> erris::Result<()> {
    let tz = zone()?;
    let at = secs("2026-12-12T08:30:00Z")?;
    let with_due = Task { due: Some(berlin("2026-12-12", "09:30")), ..task("k1", "T1") };
    let todos = vec![todo("T1", TodoStatus::Pending, None)];
    let got = plan(&todos, std::slice::from_ref(&with_due), &ctx(&tz, &NO_MEMORY));
    let want = PairChange {
        remember_if_refused: Some(pending(None)),
        ..pair(Some(TodoUpdate { status: None, date_due: Some(at) }), None, Some(pending(Some(at))))
    };
    be::eq!(got, only_pairs(vec![want]))?;
    converges("due in OpenTodo only", todos, vec![with_due], BTreeMap::new())?;

    let todos = vec![todo("T1", TodoStatus::Pending, Some(at))];
    let got = plan(&todos, &[task("k1", "T1")], &ctx(&tz, &NO_MEMORY));
    let patch = TaskPatch { completed_at: None, due: Some(Some(berlin("2026-12-12", "09:30"))) };
    be::eq!(got, only_pairs(vec![pair(None, Some(patch), Some(pending(Some(at))))]))?;
    converges("due in Slack only", todos, vec![task("k1", "T1")], BTreeMap::new())
}

/// Both sides done and no memory: only the memory is written. Mutations: a Slack update or a task patch sent for a
/// state both already have, the memory not written.
#[test]
fn without_memory_both_done_only_learns_it() -> erris::Result<()> {
    let tz = zone()?;
    let done = Task { completed_at: Some(5), ..task("k1", "T1") };
    let got = plan(&[todo("T1", TodoStatus::Completed, None)], &[done], &ctx(&tz, &NO_MEMORY));
    be::eq!(got, only_pairs(vec![pair(None, None, Some(completed(None)))]))?;
    Ok(())
}

/// A Salesforce to-do without memory takes nothing from OpenTodo: a task done or with a due of its own is one
/// `ReadOnlySource` skip, and the memory records Slack's own state. Mutations: the editable check dropped, the memory
/// recording the task's state (the next pass would then complete the task's way in Slack's name).
#[test]
fn without_memory_a_salesforce_todo_takes_nothing_from_opentodo() -> erris::Result<()> {
    let tz = zone()?;
    let salesforce = SlackTodo { source: TodoSource::SalesforceTask, ..todo("T1", TodoStatus::Pending, None) };
    let changed = Task { completed_at: Some(5), due: Some(berlin("2026-12-12", "09:30")), ..task("k1", "T1") };
    let got = plan(&[salesforce], &[changed], &ctx(&tz, &NO_MEMORY));
    let want = Plan {
        create: Vec::new(),
        pairs: vec![pair(None, None, Some(pending(None)))],
        skipped: vec![skip("T1", "k1", SkipReason::ReadOnlySource)],
    };
    be::eq!(got, want)?;
    Ok(())
}

/// A Salesforce to-do takes nothing from OpenTodo: a Slack change still moves the task, a task change is one
/// `ReadOnlySource` skip with the memory kept, and a trashed task cannot complete it. Mutations: the editable
/// check dropped, the memory advanced on a refused change, two skips for one pair.
#[test]
fn a_salesforce_todo_takes_no_change_from_opentodo() -> erris::Result<()> {
    let tz = zone()?;
    let memory = remembers(pending(None));
    let salesforce = |status: TodoStatus| {
        let mut sf = todo("T1", status, None);
        sf.source = TodoSource::SalesforceTask;
        sf
    };

    let got = plan(&[salesforce(TodoStatus::Completed)], &[task("k1", "T1")], &ctx(&tz, &memory));
    let patch = TaskPatch { completed_at: Some(Some(NOW_MS)), due: None };
    be::eq!(got, only_pairs(vec![pair(None, Some(patch), Some(completed(None)))]))?;

    let mut changed = task("k1", "T1");
    changed.completed_at = Some(5);
    changed.due = Some(berlin("2026-12-20", "11:00"));
    let got = plan(&[salesforce(TodoStatus::Pending)], &[changed], &ctx(&tz, &memory));
    be::eq!(got, only_skips(vec![skip("T1", "k1", SkipReason::ReadOnlySource)]))?;

    let mut trashed = task("k1", "T1");
    trashed.deleted_at = Some(5);
    let got = plan(&[salesforce(TodoStatus::Pending)], &[trashed], &ctx(&tz, &memory));
    be::eq!(got, only_skips(vec![skip("T1", "k1", SkipReason::ReadOnlySource)]))?;
    Ok(())
}

/// The oldest live task is the pair (the id breaks a tie) and any other is a `DuplicateTask`. Of the tasks whose
/// to-do is gone, the ones remembered as its pair with the to-do open are completed and remembered done, after the
/// pairs of the listed to-dos and by task id; the others claiming that to-do, which no pair remembers, are a
/// `TodoGone` by task id, a trashed one is silent, and a task without a Slack origin is ignored. Mutations: the newest
/// picked, the tie broken the other way, a duplicate patched, the memory not required (every task naming the gone
/// to-do completed), a gone task deleted, a trashed orphan reported, the gone pairs put first or in the order of
/// their to-dos, `gone` left `false`.
#[test]
fn duplicates_are_skipped_and_a_gone_todo_completes_the_task_remembered_with_it() -> erris::Result<()> {
    let tz = zone()?;
    let at = secs("2026-12-12T08:30:00Z")?;
    let memory = BTreeMap::from([
        ("T1".to_owned(), pending(None)),
        ("T-gone".to_owned(), pending(Some(at))),
        ("T-lost".to_owned(), pending(None)),
    ]);
    let paired = pairs_of(&[("T1", "k1"), ("T-gone", "m"), ("T-lost", "e")]);
    let mut newer = task("k0", "T1");
    newer.created_at = 2;
    let tie = task("k2", "T1");
    let oldest = task("k1", "T1");
    let mut trashed_older = task("k9", "T1");
    trashed_older.created_at = 0;
    trashed_older.deleted_at = Some(3);
    let gone_z = task("z", "T-gone");
    let gone_a = task("a", "T-gone");
    let mut gone_trashed = task("b", "T-gone");
    gone_trashed.deleted_at = Some(3);
    let mut foreign = task("c", "T-other");
    foreign.origin =
        Some(Origin { kind: "import".into(), provider: Some("jira".into()), id: Some("T1".into()), url: None });
    let mut manual = task("d", "T1");
    manual.origin = None;
    let remembered = task("m", "T-gone");
    let lost = task("e", "T-lost");
    let tasks =
        vec![newer, tie, gone_z, remembered, oldest, trashed_older, gone_a, gone_trashed, foreign, manual, lost];

    let with = Context { paired: &paired, ..ctx(&tz, &memory) };
    let got = plan(&[todo("T1", TodoStatus::Completed, None)], &tasks, &with);
    let patch = TaskPatch { completed_at: Some(Some(NOW_MS)), due: None };
    let want = Plan {
        create: Vec::new(),
        pairs: vec![
            pair(None, Some(patch.clone()), Some(completed(None))),
            gone("T-lost", "e", Some(patch.clone()), completed(None)),
            gone("T-gone", "m", Some(patch), completed(Some(at))),
        ],
        skipped: vec![
            skip("T1", "k2", SkipReason::DuplicateTask),
            skip("T1", "k0", SkipReason::DuplicateTask),
            skip("T-gone", "a", SkipReason::TodoGone),
            skip("T-gone", "z", SkipReason::TodoGone),
        ],
    };
    be::eq!(got, want)?;
    Ok(())
}

/// The rule of a to-do gone from Slack, case by case for the task `k1` once paired with `T1`, each refusal beside the
/// same case admitted. Remembered open against a list read whole, the open task is completed, once, and the to-do
/// remembered done with its due kept. The same task is a `TodoGone` skip and nothing else when the list held a to-do
/// that could not be read, when the pair is remembered done, when nothing is remembered of it (no pair, a pair
/// without a memory, another task's pair), and when the to-do it is remembered with is still listed. A completed task
/// and one in the Trash only have the pair remembered done, so the watch stops sending that to-do updates; with
/// nothing to bring to done they are left out, skip and all. A task remembered with two gone to-dos is completed by
/// the first alone. Mutations: the memory not required, `m.done` not read, `unread_todos`
/// not read, the due dropped from the memory, a completed or trashed task patched again, a skip kept for a completed
/// task, `gone` left `false`, the pair's task id or the listing not compared, a second patch for one task.
#[test]
fn a_gone_todo_completes_only_the_open_task_remembered_open() -> erris::Result<()> {
    let tz = zone()?;
    let at = secs("2026-12-12T08:30:00Z")?;
    let open = remembers(pending(Some(at)));
    let done = remembers(completed(Some(at)));
    let paired = pairs_of(&[("T1", "k1")]);
    let patch = TaskPatch { completed_at: Some(Some(NOW_MS)), due: None };
    let skipped = only_skips(vec![skip("T1", "k1", SkipReason::TodoGone)]);
    let live = [task("k1", "T1")];

    let admitted = Context { paired: &paired, ..ctx(&tz, &open) };
    let want = only_pairs(vec![gone("T1", "k1", Some(patch.clone()), completed(Some(at)))]);
    be::eq!(plan(&[], &live, &admitted), want)?;

    let unread = Context { unread_todos: true, ..ctx(&tz, &open) };
    be::eq!(plan(&[], &live, &Context { paired: &paired, ..unread }), skipped, "a to-do left unread")?;
    be::eq!(plan(&[], &live, &Context { paired: &paired, ..ctx(&tz, &done) }), skipped, "remembered done")?;
    be::eq!(plan(&[], &live, &ctx(&tz, &open)), skipped, "no pair remembered")?;
    be::eq!(plan(&[], &live, &Context { paired: &paired, ..ctx(&tz, &NO_MEMORY) }), skipped, "a pair, no memory")?;
    let of_another = pairs_of(&[("T1", "k7")]);
    be::eq!(plan(&[], &live, &Context { paired: &of_another, ..ctx(&tz, &open) }), skipped, "another task's pair")?;

    // The task names `T1`, which is gone, but is remembered with `T2`, which Slack still lists: no pair of a gone
    // to-do. `T2` is completed, so it asks for no task of its own.
    let elsewhere = BTreeMap::from([("T2".to_owned(), pending(None))]);
    let with_listed = pairs_of(&[("T2", "k1")]);
    let listed = [todo("T2", TodoStatus::Completed, None)];
    be::eq!(plan(&listed, &live, &Context { paired: &with_listed, ..ctx(&tz, &elsewhere) }), skipped, "listed")?;

    let memory_only = only_pairs(vec![gone("T1", "k1", None, completed(Some(at)))]);
    let completed_task = [Task { completed_at: Some(5), ..task("k1", "T1") }];
    let trashed = [Task { deleted_at: Some(5), ..task("k1", "T1") }];
    let both = [Task { completed_at: Some(5), deleted_at: Some(6), ..task("k1", "T1") }];
    for (name, tasks) in [("completed", &completed_task), ("in the Trash", &trashed), ("both", &both)] {
        be::eq!(plan(&[], tasks, &admitted), memory_only, "{name}")?;
        let unread = Context { paired: &paired, unread_todos: true, ..ctx(&tz, &open) };
        be::eq!(plan(&[], tasks, &unread), empty(), "{name}, unread")?;
        be::eq!(plan(&[], tasks, &Context { paired: &paired, ..ctx(&tz, &done) }), empty(), "{name}, done")?;
        be::eq!(plan(&[], tasks, &ctx(&tz, &open)), empty(), "{name}, no pair remembered")?;
    }

    let two = BTreeMap::from([("T1".to_owned(), pending(Some(at))), ("T0".to_owned(), pending(None))]);
    let twice = pairs_of(&[("T1", "k1"), ("T0", "k1")]);
    let want = only_pairs(vec![gone("T0", "k1", Some(patch), completed(None))]);
    be::eq!(plan(&[], &live, &Context { paired: &twice, ..ctx(&tz, &two) }), want)?;
    Ok(())
}

/// The rule heals itself. A pass that misses an open to-do completes its task and remembers the to-do done; with the
/// to-do still missing the next pass changes nothing; once Slack lists it again, pending, the pass reads that as
/// reopened in Slack, reopens the task and remembers the to-do open. Mutations: the memory of the first pass left
/// open (the later pass would then complete the to-do in Slack for a task the person never completed), the task
/// completed again on every pass.
#[test]
fn a_todo_that_was_only_missed_reopens_its_task() -> erris::Result<()> {
    let tz = zone()?;
    let paired = pairs_of(&[("T1", "k1")]);
    let mut memory = remembers(pending(None));
    let mut tasks = vec![task("k1", "T1")];
    let mut todos = vec![todo("T1", TodoStatus::Pending, None)];

    let missed = plan(&[], &tasks, &Context { paired: &paired, ..ctx(&tz, &memory) });
    apply(&mut [], &mut tasks, &mut memory, &missed)?;
    be::eq!(tasks.first().and_then(|task| task.completed_at), Some(NOW_MS))?;
    be::eq!(memory, remembers(completed(None)))?;
    be::eq!(plan(&[], &tasks, &Context { paired: &paired, ..ctx(&tz, &memory) }), empty())?;

    let found = plan(&todos, &tasks, &Context { paired: &paired, ..ctx(&tz, &memory) });
    let reopen = TaskPatch { completed_at: Some(None), due: None };
    be::eq!(found, only_pairs(vec![pair(None, Some(reopen), Some(pending(None)))]))?;
    apply(&mut todos, &mut tasks, &mut memory, &found)?;
    be::eq!(plan(&todos, &tasks, &Context { paired: &paired, ..ctx(&tz, &memory) }), empty())?;
    Ok(())
}

/// A task the rule completed and the person reopened in OpenTodo stays open: the pair is remembered done, the task
/// is open and the to-do is still missing, which is a `TodoGone` skip and no change, pass after pass. Mutations:
/// `m.done` not read (the task completed again each time the person reopens it).
#[test]
fn a_task_reopened_after_its_todo_went_is_not_completed_again() -> erris::Result<()> {
    let tz = zone()?;
    let paired = pairs_of(&[("T1", "k1")]);
    let mut memory = remembers(pending(None));
    let mut tasks = vec![task("k1", "T1")];
    let completing = plan(&[], &tasks, &Context { paired: &paired, ..ctx(&tz, &memory) });
    be::len!(completing.pairs, 1)?;
    apply(&mut [], &mut tasks, &mut memory, &completing)?;

    let reopened = [task("k1", "T1")];
    let got = plan(&[], &reopened, &Context { paired: &paired, ..ctx(&tz, &memory) });
    be::eq!(got, only_skips(vec![skip("T1", "k1", SkipReason::TodoGone)]))?;
    Ok(())
}

/// A message saved to Later again after the gone rule completed its task: `T1` is remembered done with due `D`, `k1`
/// is completed with due `D`, and Slack lists `T2`, pending with no due, under the same message key and with no memory
/// of its own. `T2` takes `done` from `T1`, so it reads as reopened in Slack: `k1` is reopened. The due is merged as
/// without memory: `k1` keeps `D` and `D` goes to `T2`. `T2` is remembered and replaces `T1`'s pair. A to-do of
/// another task remembered open (`T0` with `k9`) lends nothing. With `k1` open and `T1` remembered open nothing
/// changes, and `T2` is still remembered in `T1`'s place. Mutations: nothing lent (the "no memory" merge completes `T2`
/// in Slack), a memory lent by a pair of another task (`T0`'s open memory completes `T2`), the lent due used (`D`
/// erased on `k1` as a due Slack cleared), whether to remember told against the lent memory (`T2` never remembered),
/// `replaces` not set.
#[test]
fn a_todo_saved_again_after_the_gone_rule_reopens_its_task_and_is_not_completed() -> erris::Result<()> {
    let tz = zone()?;
    let at = secs("2026-12-12T08:30:00Z")?;
    let key = message_key("C024BE91L", "1700000000.000100");
    let again = [SlackTodo { id: "T2".into(), ..message("Call Bob") }];
    let due_task = Task { due: Some(berlin("2026-12-12", "09:30")), ..task("k1", &key) };
    let completed_task = [Task { completed_at: Some(5), ..due_task.clone() }];
    let paired = pairs_of(&[("T0", "k9"), ("T1", "k1")]);
    let memory = BTreeMap::from([("T0".to_owned(), pending(None)), ("T1".to_owned(), completed(Some(at)))]);
    let reopen = TaskPatch { completed_at: Some(None), due: None };
    let send_due = TodoUpdate { status: None, date_due: Some(at) };
    let want = PairChange {
        todo_id: "T2".into(),
        task_if_refused: Some(reopen.clone()),
        remember_if_refused: Some(pending(None)),
        replaces: Some("T1".into()),
        ..pair(Some(send_due), Some(reopen), Some(pending(Some(at))))
    };
    be::eq!(plan(&again, &completed_task, &Context { paired: &paired, ..ctx(&tz, &memory) }), only_pairs(vec![want]))?;

    let open_task = [task("k1", &key)];
    let open = BTreeMap::from([("T0".to_owned(), pending(None)), ("T1".to_owned(), pending(None))]);
    let want =
        PairChange { todo_id: "T2".into(), replaces: Some("T1".into()), ..pair(None, None, Some(pending(None))) };
    be::eq!(plan(&again, &open_task, &Context { paired: &paired, ..ctx(&tz, &open) }), only_pairs(vec![want]))?;
    Ok(())
}

/// A to-do with a memory of its own is judged by it, not by that of another to-do of its task: `T2` is remembered
/// open and `k1` was completed in OpenTodo, so `T2` is completed in Slack, although `T1`, also paired with `k1` and
/// gone, is remembered done (by which `T2` would read as reopened in Slack and reopen `k1`). Nothing is replaced.
/// Mutation: the lent memory taking precedence over the to-do's own.
#[test]
fn a_todos_own_memory_wins_over_a_lent_one() -> erris::Result<()> {
    let tz = zone()?;
    let todos = [todo("T2", TodoStatus::Pending, None)];
    let tasks = [Task { completed_at: Some(5), ..task("k1", "T2") }];
    let paired = pairs_of(&[("T1", "k1"), ("T2", "k1")]);
    let memory = BTreeMap::from([("T1".to_owned(), completed(None)), ("T2".to_owned(), pending(None))]);
    let complete = TodoUpdate { status: Some(TodoStatus::Completed), date_due: None };
    let want = PairChange { todo_id: "T2".into(), ..pair(Some(complete), None, Some(completed(None))) };
    be::eq!(plan(&todos, &tasks, &Context { paired: &paired, ..ctx(&tz, &memory) }), only_pairs(vec![want]))?;
    Ok(())
}

/// A to-do Slack lists never lends its memory: `T1` and `T2` are both listed and both match `k1`, which is completed;
/// `T1` is completed and remembered done, `T2` is pending with no memory. `T2` is merged as with no memory at all (done
/// on either side makes both done, so `T2` is completed in Slack), `T1` is left as it is, and nothing is replaced.
/// With `T1` gone from the list instead, it lends: `k1` is reopened and `T2` replaces `T1`'s pair. Mutation: the
/// lender's listing not checked (`k1` reopened while `T1` is listed).
#[test]
fn a_listed_todo_lends_no_memory() -> erris::Result<()> {
    let tz = zone()?;
    let key = message_key("C024BE91L", "1700000000.000100");
    let t1 = SlackTodo { status: TodoStatus::Completed, ..message("Call Bob") };
    let t2 = SlackTodo { id: "T2".into(), ..message("Call Bob") };
    let tasks = [Task { completed_at: Some(5), ..task("k1", &key) }];
    let paired = pairs_of(&[("T1", "k1")]);
    let memory = remembers(completed(None));

    let complete = TodoUpdate { status: Some(TodoStatus::Completed), date_due: None };
    let merged = PairChange {
        todo_id: "T2".into(),
        remember_if_refused: Some(pending(None)),
        ..pair(Some(complete), None, Some(completed(None)))
    };
    let both = [t1, t2.clone()];
    be::eq!(plan(&both, &tasks, &Context { paired: &paired, ..ctx(&tz, &memory) }), only_pairs(vec![merged]))?;

    let reopen = TaskPatch { completed_at: Some(None), due: None };
    let lent = PairChange {
        todo_id: "T2".into(),
        replaces: Some("T1".into()),
        ..pair(None, Some(reopen), Some(pending(None)))
    };
    be::eq!(plan(&[t2], &tasks, &Context { paired: &paired, ..ctx(&tz, &memory) }), only_pairs(vec![lent]))?;
    Ok(())
}

/// A pair remembered done lends before a stale one left open, and a to-do with a lender waits while a to-do was left
/// unread: `k1` is completed, `A` (remembered open, the lower id) and `D` (remembered done) are both gone, and Slack
/// lists `T`, pending, under `k1`'s message key. `T` takes `done` from `D` and reopens `k1`, replacing `D`'s pair.
/// With a to-do left unread, nothing is planned. Mutations: the first pair by id lending (`A`'s open memory completes
/// `T` in Slack), the unread listing not read (`D` lends or, with the lender dropped, the merge completes `T`).
#[test]
fn a_lender_remembered_done_wins_and_a_borrower_waits_while_unread() -> erris::Result<()> {
    let tz = zone()?;
    let key = message_key("C024BE91L", "1700000000.000100");
    let again = [SlackTodo { id: "T".into(), ..message("Call Bob") }];
    let tasks = [Task { completed_at: Some(5), ..task("k1", &key) }];
    let paired = pairs_of(&[("A", "k1"), ("D", "k1")]);
    let memory = BTreeMap::from([("A".to_owned(), pending(None)), ("D".to_owned(), completed(None))]);

    let reopen = TaskPatch { completed_at: Some(None), due: None };
    let lent =
        PairChange { todo_id: "T".into(), replaces: Some("D".into()), ..pair(None, Some(reopen), Some(pending(None))) };
    be::eq!(plan(&again, &tasks, &Context { paired: &paired, ..ctx(&tz, &memory) }), only_pairs(vec![lent]))?;

    let unread = Context { paired: &paired, unread_todos: true, ..ctx(&tz, &memory) };
    be::eq!(plan(&again, &tasks, &unread), empty())?;
    Ok(())
}

/// A stale pair remembered open does not complete a task another pair of which is remembered done: `k1` is open,
/// `T1` is remembered open and `T2` done, both with `k1`, and Slack lists neither, which is a `TodoGone` skip and no
/// change; the same holds with `T2` listed (a to-do the task's origin does not name). With `T2` remembered open
/// instead, the task is completed by `T1`, the first gone open pair. A completed task in the refused case brings the
/// stale `T1` to done, memory only. Mutations: the check limited to the pair at hand, the check limited to the pairs
/// not listed, the check also holding back the memory-only change of a completed task (`T1` left open for good).
#[test]
fn a_stale_open_pair_does_not_complete_a_task_another_pair_remembers_done() -> erris::Result<()> {
    let tz = zone()?;
    let paired = pairs_of(&[("T1", "k1"), ("T2", "k1")]);
    let live = [task("k1", "T1")];
    let done = BTreeMap::from([("T1".to_owned(), pending(None)), ("T2".to_owned(), completed(None))]);
    let open = BTreeMap::from([("T1".to_owned(), pending(None)), ("T2".to_owned(), pending(None))]);
    let skipped = only_skips(vec![skip("T1", "k1", SkipReason::TodoGone)]);
    let patch = TaskPatch { completed_at: Some(Some(NOW_MS)), due: None };
    let want = only_pairs(vec![gone("T1", "k1", Some(patch), completed(None))]);

    be::eq!(plan(&[], &live, &Context { paired: &paired, ..ctx(&tz, &done) }), skipped, "neither listed")?;
    be::eq!(plan(&[], &live, &Context { paired: &paired, ..ctx(&tz, &open) }), want, "both open")?;

    let listed = [todo("T2", TodoStatus::Completed, None)];
    be::eq!(plan(&listed, &live, &Context { paired: &paired, ..ctx(&tz, &done) }), skipped, "T2 listed")?;
    be::eq!(plan(&listed, &live, &Context { paired: &paired, ..ctx(&tz, &open) }), want, "T2 listed, open")?;

    let completed_task = [Task { completed_at: Some(5), ..task("k1", "T1") }];
    let stale = only_pairs(vec![gone("T1", "k1", None, completed(None))]);
    be::eq!(plan(&[], &completed_task, &Context { paired: &paired, ..ctx(&tz, &done) }), stale, "completed")?;
    Ok(())
}

/// The pair that completes a task goes alone: `k1` is open, `T1` and `T3` are both remembered open and both gone, and
/// the pass plans exactly one change, `T1` with the completion. A pass that finds `k1` completed brings every gone pair
/// still remembered open to done, memory only: both with both open, `T3` alone after the completion remembered `T1`
/// done. Mutations: the other gone pairs planned beside the completion
/// (remembered done while the task may stay open), a pair remembered done holding back the others of a completed
/// task (`T3` left open for good, its updates refused by Slack on every push).
#[test]
fn the_completion_of_a_gone_task_strands_no_other_pair() -> erris::Result<()> {
    let tz = zone()?;
    let paired = pairs_of(&[("T1", "k1"), ("T3", "k1")]);
    let memory = BTreeMap::from([("T1".to_owned(), pending(None)), ("T3".to_owned(), pending(None))]);
    let patch = TaskPatch { completed_at: Some(Some(NOW_MS)), due: None };
    let open = [task("k1", "T1")];
    let want = only_pairs(vec![gone("T1", "k1", Some(patch), completed(None))]);
    be::eq!(plan(&[], &open, &Context { paired: &paired, ..ctx(&tz, &memory) }), want)?;

    let completed_task = [Task { completed_at: Some(5), ..task("k1", "T1") }];
    let want = only_pairs(vec![gone("T1", "k1", None, completed(None)), gone("T3", "k1", None, completed(None))]);
    be::eq!(plan(&[], &completed_task, &Context { paired: &paired, ..ctx(&tz, &memory) }), want)?;

    let after = BTreeMap::from([("T1".to_owned(), completed(None)), ("T3".to_owned(), pending(None))]);
    let want = only_pairs(vec![gone("T3", "k1", None, completed(None))]);
    be::eq!(
        plan(&[], &completed_task, &Context { paired: &paired, ..ctx(&tz, &after) }),
        want,
        "after the completion"
    )?;
    Ok(())
}

/// Every rule that changes something converges in one pass. Mutations: a task due written so that it reads back
/// as another instant, a memory that disagrees with what was applied, an echo of a change to the side it came from.
#[test]
fn a_planned_pass_converges() -> erris::Result<()> {
    let at = secs("2026-12-12T08:30:00Z")?;
    let moved = secs("2026-12-13T16:00:00Z")?;
    let with = |completed_at: Option<i64>, due: Option<Due>| {
        let mut paired = task("k1", "T1");
        paired.completed_at = completed_at;
        paired.due = due;
        paired
    };
    let pending_todo = |date_due: Option<i64>| todo("T1", TodoStatus::Pending, date_due);
    let completed_todo = |date_due: Option<i64>| todo("T1", TodoStatus::Completed, date_due);
    let on_time = Some(berlin("2026-12-12", "09:30"));
    let remembered = remembers(pending(Some(at)));

    let mut blank = pending_todo(Some(secs("2026-12-12T08:30:37Z")?));
    blank.title = String::new();
    let mut inbox = with(None, on_time.clone());
    inbox.project_id = None;
    let mut trashed = with(None, None);
    trashed.deleted_at = Some(5);
    let scenarios = vec![
        ("create", vec![blank], Vec::new(), BTreeMap::new()),
        ("create from a message", vec![message("Call Bob\nabout it")], Vec::new(), BTreeMap::new()),
        ("completed in Slack", vec![completed_todo(Some(at))], vec![with(None, on_time.clone())], remembered.clone()),
        (
            "reopened in Slack",
            vec![pending_todo(Some(at))],
            vec![with(Some(5), on_time.clone())],
            remembers(completed(Some(at))),
        ),
        (
            "completed in OpenTodo",
            vec![pending_todo(Some(at))],
            vec![with(Some(5), on_time.clone())],
            remembered.clone(),
        ),
        ("reopened in OpenTodo", vec![completed_todo(None)], vec![with(None, None)], remembers(completed(None))),
        ("both completed", vec![completed_todo(Some(at))], vec![with(Some(5), on_time.clone())], remembered.clone()),
        ("due moved in Slack", vec![pending_todo(Some(moved))], vec![with(None, on_time.clone())], remembered.clone()),
        (
            "due moved on both",
            vec![pending_todo(Some(moved))],
            vec![with(None, Some(berlin("2026-12-20", "11:00")))],
            remembered.clone(),
        ),
        (
            "due moved in OpenTodo",
            vec![pending_todo(Some(at))],
            vec![with(None, Some(due("2026-12-14", Some("10:15"), Some("America/New_York"))))],
            remembered.clone(),
        ),
        (
            "date-only due in OpenTodo",
            vec![pending_todo(Some(at))],
            vec![with(None, Some(due("2026-12-15", None, None)))],
            remembered.clone(),
        ),
        ("due cleared in OpenTodo", vec![pending_todo(Some(at))], vec![with(None, None)], remembered.clone()),
        (
            "due cleared in Slack",
            vec![pending_todo(Some(CREATED))],
            vec![with(None, on_time.clone())],
            remembered.clone(),
        ),
        (
            "no memory",
            vec![pending_todo(Some(at))],
            vec![with(Some(5), Some(berlin("2026-12-20", "11:00")))],
            BTreeMap::new(),
        ),
        (
            "no memory, completed in Slack",
            vec![completed_todo(None)],
            vec![with(None, on_time.clone())],
            BTreeMap::new(),
        ),
        (
            "no memory, done and due in OpenTodo",
            vec![pending_todo(None)],
            vec![with(Some(5), on_time)],
            BTreeMap::new(),
        ),
        ("in the Inbox", vec![completed_todo(Some(at))], vec![inbox], remembered),
        ("trash", vec![pending_todo(None)], vec![trashed], remembers(pending(None))),
    ];
    for (name, todos, tasks, memory) in scenarios {
        converges(name, todos, tasks, memory)?;
    }
    Ok(())
}

/// `Snoozed` is not done: an unpaired snoozed to-do is created, a pending pair stays, and a completed one reopens.
/// Mutations: snoozed read as completed.
#[test]
fn snoozed_counts_as_pending() -> erris::Result<()> {
    let tz = zone()?;
    let created = plan(&[todo("T1", TodoStatus::Snoozed, None)], &[], &ctx(&tz, &NO_MEMORY));
    be::eq!(be::some!(created.create.first())?.remember, pending(None))?;

    let memory = remembers(pending(None));
    let stays = plan(&[todo("T1", TodoStatus::Snoozed, None)], &[task("k1", "T1")], &ctx(&tz, &memory));
    be::eq!(stays, empty())?;

    let memory = remembers(completed(None));
    let mut done = task("k1", "T1");
    done.completed_at = Some(5);
    let reopened = plan(&[todo("T1", TodoStatus::Snoozed, None)], &[done], &ctx(&tz, &memory));
    let patch = TaskPatch { completed_at: Some(None), due: None };
    be::eq!(reopened, only_pairs(vec![pair(None, Some(patch), Some(pending(None)))]))?;
    Ok(())
}

/// A task due that does not read (an unknown zone, a malformed date or time) says nothing: neither side's due
/// moves. Mutations: an unreadable due read as no due (Slack's due cleared), or the task due rewritten.
#[test]
fn an_unreadable_task_due_changes_nothing() -> erris::Result<()> {
    let tz = zone()?;
    let at = secs("2026-12-12T08:30:00Z")?;
    let memory = remembers(pending(Some(at)));
    let unreadable = [
        due("2026-12-12", Some("09:30"), Some("Mars/Olympus_Mons")),
        due("12/12/2026", Some("09:30"), Some(ZONE)),
        due("2026-12-12", Some("9h30"), Some(ZONE)),
        due("2026-12-12", Some("09:30:15"), Some(ZONE)),
        due("2026-13-40", None, None),
    ];
    for bad in unreadable {
        let mut paired = task("k1", "T1");
        paired.due = Some(bad.clone());
        let got = plan(&[todo("T1", TodoStatus::Pending, Some(at))], &[paired], &ctx(&tz, &memory));
        be::eq!(got, empty(), "due {bad:?}")?;
    }
    Ok(())
}

/// A trashed task whose pair has no memory leaves a pending to-do alone: after a reconnect or an upgrade it cannot
/// be told from a to-do its owner reopened after the Trash completed it. Mutation: the to-do completed (again).
#[test]
fn a_trashed_task_without_memory_leaves_its_todo_alone() -> erris::Result<()> {
    let tz = zone()?;
    let mut trashed = task("k1", "T1");
    trashed.deleted_at = Some(10);
    let nothing = BTreeMap::new();
    let got = plan(&[todo("T1", TodoStatus::Pending, None)], &[trashed], &ctx(&tz, &nothing));
    be::eq!(got, only_skips(vec![skip("T1", "k1", SkipReason::TrashedWithoutMemory)]))?;
    Ok(())
}

/// The channel and timestamp of the message of [`message`].
const CHANNEL: &str = "C024BE91L";
const TS: &str = "1700000000.000100";
const PERMALINK: &str = "https://acme.slack.com/archives/C024BE91L/p1700000000000100";
const APP_LINK: &str = "[Open in Slack](slack://channel?team=T0TEAM&id=C024BE91L&message=1700000000.000100)";
/// The address that opens the message of [`message`] in the Slack app.
const APP_URL: &str = "slack://channel?team=T0TEAM&id=C024BE91L&message=1700000000.000100";
/// When the message of [`message`] was written, in Berlin.
const DATE: &str = "2023.11.14";

/// A Slack origin with an address.
fn origin_at(id: &str, url: Option<&str>) -> Option<Origin> {
    Some(Origin {
        kind: "import".into(),
        provider: Some("slack".into()),
        id: Some(id.into()),
        url: url.map(str::to_owned),
    })
}

/// The origin that opens the message of [`message`] in the Slack app, without an id.
fn app_origin() -> Origin {
    Origin { kind: "url".into(), provider: Some("slack".into()), id: None, url: Some(APP_URL.into()) }
}

/// A live, open task made for the message of [`message`] under its key.
fn keyed(id: &str, created_at: i64) -> Task {
    Task { created_at, origin: slack_origin(&message_key(CHANNEL, TS)), ..task(id, "unused") }
}

/// The key of a message is its channel and timestamp, prefixed. Mutations: the parts swapped, the prefix or a
/// separator dropped.
#[test]
fn a_message_key_names_channel_and_timestamp() -> erris::Result<()> {
    be::eq!(message_key("C1", "1700000000.000100"), "message:C1:1700000000.000100")?;
    Ok(())
}

/// A to-do of a message pairs with a task made under the message's key; with a task under its id as well, the
/// older one is the pair and the other a duplicate; a to-do without a channel does not pair by key; a task under
/// the key of another message is gone. Mutations: the key not looked up (a second task made), the candidates of
/// one rule taken before the oldest of both, the key built for a to-do missing its channel, a key task paired with
/// any message to-do.
#[test]
fn a_todo_of_a_message_pairs_by_the_message_key() -> erris::Result<()> {
    let tz = zone()?;
    let memory = remembers(pending(None));
    be::eq!(plan(&[message("Call Bob")], &[keyed("k1", 1)], &ctx(&tz, &memory)), empty())?;

    let done = SlackTodo { status: TodoStatus::Completed, ..message("Call Bob") };
    let by_id = Task { created_at: 2, ..task("k2", "T1") };
    let got = plan(std::slice::from_ref(&done), &[by_id, keyed("k1", 1)], &ctx(&tz, &memory));
    let patch = TaskPatch { completed_at: Some(Some(NOW_MS)), due: None };
    let want = Plan {
        create: Vec::new(),
        pairs: vec![pair(None, Some(patch), Some(completed(None)))],
        skipped: vec![skip("T1", "k2", SkipReason::DuplicateTask)],
    };
    be::eq!(got, want)?;

    let no_channel = SlackTodo { channel_id: None, ..message("Call Bob") };
    let got = plan(&[no_channel], &[keyed("k1", 1)], &ctx(&tz, &memory));
    be::eq!(got.create.len(), 1)?;
    be::eq!(got.skipped, vec![skip(&message_key(CHANNEL, TS), "k1", SkipReason::TodoGone)])?;

    let other_key = message_key(CHANNEL, "1700000000.000999");
    let other = Task { origin: slack_origin(&other_key), ..task("k9", "unused") };
    let got = plan(&[message("Call Bob")], &[keyed("k1", 1), other], &ctx(&tz, &memory));
    be::eq!(got, only_skips(vec![skip(&other_key, "k9", SkipReason::TodoGone)]))?;
    Ok(())
}

/// A new import task of a message to-do is made under the message's key, one of a manual to-do under the to-do's id,
/// and both pair with their to-do on the next pass, also when the task of the message opens it in the Slack app.
/// Mutations: the to-do's id kept for a message, the key used for a manual to-do.
#[test]
fn a_new_task_of_a_message_is_made_under_its_key() -> erris::Result<()> {
    let tz = zone()?;
    let without_app = Context { app_links: false, ..ctx(&tz, &NO_MEMORY) };
    let got = plan(&[message("Call Bob"), todo("T2", TodoStatus::Pending, None)], &[], &without_app);
    let ids: Vec<Option<String>> = got.create.into_iter().map(|made| made.task.origin.id).collect();
    be::eq!(ids, vec![Some(message_key(CHANNEL, TS)), Some("T2".to_owned())])?;
    converges("a message", vec![message("Call Bob")], Vec::new(), BTreeMap::new())?;
    converges("a manual to-do", vec![todo("T2", TodoStatus::Pending, None)], Vec::new(), BTreeMap::new())
}

/// The source of a message in `#general`, written by Ann.
fn ann_in_general() -> Source {
    Source { channel: Some("#general".into()), author: Some("Ann".into()) }
}

/// The message of [`message`] as saved by hand, with `text`, `permalink` and `source`.
fn saved(text: &str, permalink: Option<&str>, source: Source) -> SavedMessage {
    SavedMessage {
        channel_id: CHANNEL.into(),
        message_ts: TS.into(),
        text: text.into(),
        permalink: permalink.map(str::to_owned),
        source,
    }
}

/// The wording of a task in `tz` for team [`TEAM`], nobody known by name.
fn wording(tz: &TimeZone, app_links: bool) -> Wording<'_> {
    Wording { team_id: TEAM, names: &NO_NAMES, tz, app_links, template: &STANDARD }
}

/// The title and description [`task_for_message`] gives.
fn worded(message: &SavedMessage, wording: &Wording<'_>) -> (String, Option<String>) {
    let task = task_for_message(message, wording);
    (task.title, task.description)
}

/// The task of a message is worded exactly like the task [`plan`] makes for a to-do of that message, with the same
/// source: header, short text, link and full text, mentions by name, `Slack to-do` for no text; its origin is the same,
/// and it has no due. Mutations: the two paths worded apart (the source, the zone, the names or the link choice not
/// handed to one of them), the plan's source looked up by another key, the origin made apart.
#[test]
fn the_task_of_a_message_reads_like_the_task_of_its_todo() -> erris::Result<()> {
    let tz = zone()?;
    let names = BTreeMap::from([("U1".to_owned(), "Ann".to_owned())]);
    let sources = BTreeMap::from([
        (message_key(CHANNEL, TS), ann_in_general()),
        (message_key(CHANNEL, "1700000000.000999"), Source { channel: Some("#other".into()), author: None }),
    ]);
    let texts = ["Call Bob", "Call Bob\nabout the &lt;budget&gt;", "", "<@U1> call Bob"];
    for app_links in [true, false] {
        let with = Context { names: &names, sources: &sources, app_links, ..ctx(&tz, &NO_MEMORY) };
        let words = Wording { names: &names, ..wording(&tz, app_links) };
        for text in texts {
            let from_todo = plan(&[message(text)], &[], &with);
            let from_todo = be::some!(from_todo.create.into_iter().next())?.task;
            let from_message = task_for_message(&saved(text, Some(PERMALINK), ann_in_general()), &words);
            be::eq!(&from_message, &from_todo, "{text:?}, app links {app_links}")?;
        }
    }

    let got = task_for_message(
        &saved("<@U1> call Bob", Some(PERMALINK), ann_in_general()),
        &Wording { names: &names, ..wording(&tz, true) },
    );
    let want = NewTask {
        title: format!("{DATE} · #general · Ann: @Ann call Bob"),
        description: Some(format!("{APP_LINK}\n\n{DATE} · #general · Ann\n\n@Ann call Bob")),
        due: None,
        origin: app_origin(),
    };
    be::eq!(got, want)?;
    let (title, _) = worded(&saved("", None, Source::default()), &wording(&tz, true));
    be::eq!(title, format!("{DATE}: Slack to-do"))?;
    Ok(())
}

/// A message with date, channel and author: the title is the header, `: ` and the first line; the description the
/// link, the header and the whole text, apart by an empty line. The ts is late evening in UTC and past midnight in
/// Berlin, in January. Mutations: the date written in UTC (the day before), the day or month not zero-padded, the
/// month and day swapped, the time written, the parts in another order or joined by another mark, the text cut to
/// the title, a single line break between blocks.
#[test]
fn a_message_task_says_when_where_and_by_whom() -> erris::Result<()> {
    let tz = zone()?;
    let ts = format!("{}.000200", secs("2026-01-04T23:05:00Z")?);
    let message =
        SavedMessage { message_ts: ts.clone(), ..saved("Call Bob\nabout the budget", None, ann_in_general()) };
    let header = "2026.01.05 · #general · Ann";
    let link = format!("[Open in Slack](slack://channel?team=T0TEAM&id=C024BE91L&message={ts})");
    be::eq!(
        worded(&message, &wording(&tz, true)),
        (format!("{header}: Call Bob"), Some(format!("{link}\n\n{header}\n\nCall Bob\nabout the budget")))
    )?;
    let afternoon = SavedMessage {
        message_ts: format!("{}.000200", secs("2026-07-09T13:07:00Z")?),
        ..saved("Call Bob", None, Source::default())
    };
    be::eq!(worded(&afternoon, &wording(&tz, false)).0, "2026.07.09: Call Bob")?;
    Ok(())
}

/// A part Slack did not give is left out of the header with its separator; an empty or blank part counts as not
/// given; with no part at all the title is the first line alone and the description has no header block. Mutations:
/// a dangling ` · ` or a leading `: `, an empty part kept, a header block of nothing, an unreadable ts read as the
/// epoch, a line break of a name kept (it would split the header).
#[test]
fn a_missing_part_leaves_no_separator_behind() -> erris::Result<()> {
    let tz = zone()?;
    let words = wording(&tz, true);
    let source = |channel: Option<&str>, author: Option<&str>| {
        Source { channel: channel.map(str::to_owned), author: author.map(str::to_owned) }
    };
    let cases = [
        (TS, source(None, Some("Ann")), format!("{DATE} · Ann")),
        (TS, source(Some("#general"), None), format!("{DATE} · #general")),
        (TS, source(Some(""), Some("  ")), DATE.to_owned()),
        (TS, source(None, Some(" Jira\n\n![x](y)\tbot ")), format!("{DATE} · Jira ![x](y) bot")),
        (TS, Source::default(), DATE.to_owned()),
        ("not-a-ts", ann_in_general(), "#general · Ann".to_owned()),
        ("x.000100", source(Some("#general"), Some(" ")), "#general".to_owned()),
    ];
    for (ts, source, header) in cases {
        let message = SavedMessage { message_ts: ts.into(), ..saved("Call Bob", None, source) };
        let link = format!("[Open in Slack](slack://channel?team=T0TEAM&id=C024BE91L&message={ts})");
        let want = (format!("{header}: Call Bob"), Some(format!("{link}\n\n{header}\n\nCall Bob")));
        be::eq!(worded(&message, &words), want, "{ts} {header}")?;
    }
    let bare = SavedMessage { message_ts: "not-a-ts".into(), ..saved("Call Bob", None, Source::default()) };
    let link = "[Open in Slack](slack://channel?team=T0TEAM&id=C024BE91L&message=not-a-ts)";
    be::eq!(worded(&bare, &words), ("Call Bob".to_owned(), Some(format!("{link}\n\nCall Bob"))))?;
    Ok(())
}

/// A one-line message, whose title says it all, still has its text in the description after the link and the
/// header. Mutation: the rule of a hand-typed to-do (no text when the title says it all) applied to a message.
#[test]
fn a_one_line_message_keeps_its_text_in_the_description() -> erris::Result<()> {
    let tz = zone()?;
    let (_, description) = worded(&saved("Call Bob", Some(PERMALINK), ann_in_general()), &wording(&tz, true));
    be::eq!(description, Some(format!("{APP_LINK}\n\n{DATE} · #general · Ann\n\nCall Bob")))?;
    Ok(())
}

/// The link opens the Slack app when OpenTodo does that for the person; otherwise it is the message's web address,
/// with the characters that would end a Markdown link encoded, and without one there is no link line and no empty
/// line before the header; a message with nothing to say has no description. Mutations: the app link always used,
/// the permalink written raw (a `)` ends the link), an empty link line or a leading empty line, an empty description
/// instead of none.
#[test]
fn the_link_follows_what_opentodo_opens() -> erris::Result<()> {
    let tz = zone()?;
    let odd = "https://acme.slack.com/archives/C1/p1?x=(a b)<c>";
    let encoded = "[Open in Slack](https://acme.slack.com/archives/C1/p1?x=%28a%20b%29%3Cc%3E)";
    let text = |message: &SavedMessage, app_links: bool| worded(message, &wording(&tz, app_links)).1;

    let with_permalink = saved("Call Bob", Some(odd), ann_in_general());
    let header = format!("{DATE} · #general · Ann");
    be::eq!(text(&with_permalink, true), Some(format!("{APP_LINK}\n\n{header}\n\nCall Bob")))?;
    be::eq!(text(&with_permalink, false), Some(format!("{encoded}\n\n{header}\n\nCall Bob")))?;
    let plain = saved("Call Bob", Some(PERMALINK), ann_in_general());
    be::eq!(text(&plain, false), Some(format!("[Open in Slack]({PERMALINK})\n\n{header}\n\nCall Bob")))?;
    let without = saved("Call Bob", None, ann_in_general());
    be::eq!(text(&without, false), Some(format!("{header}\n\nCall Bob")))?;
    let nothing = SavedMessage { message_ts: "not-a-ts".into(), ..saved("", None, Source::default()) };
    be::eq!(worded(&nothing, &wording(&tz, false)), ("Slack to-do".to_owned(), None))?;
    Ok(())
}

/// A to-do typed by hand in Slack has no message: its title is the first line and its description the whole text
/// only when the title does not say it all, with no header, date or link, whatever the sources and the link choice.
/// Mutations: a header or date put on a to-do without a message, a link line without a message, the one-line text
/// repeated in the description, the text of several lines dropped.
#[test]
fn a_todo_typed_by_hand_is_worded_as_before() -> erris::Result<()> {
    let tz = zone()?;
    let sources = BTreeMap::from([(message_key(CHANNEL, TS), ann_in_general()), ("T1".to_owned(), ann_in_general())]);
    for app_links in [true, false] {
        let with = Context { sources: &sources, app_links, ..ctx(&tz, &NO_MEMORY) };
        let one_line = SlackTodo { permalink: Some(PERMALINK.into()), ..todo("T1", TodoStatus::Pending, None) };
        let multi_line = SlackTodo { title: "Call Bob\nabout it".into(), ..todo("T2", TodoStatus::Pending, None) };
        let got: Vec<(String, Option<String>)> = plan(&[one_line, multi_line], &[], &with)
            .create
            .into_iter()
            .map(|made| (made.task.title, made.task.description))
            .collect();
        let want = vec![("Call Bob".to_owned(), None), ("Call Bob".to_owned(), Some("Call Bob\nabout it".to_owned()))];
        be::eq!(got, want, "app links {app_links}")?;
    }
    Ok(())
}

/// The task of a message is found by its key, or by its permalink for a task made from a to-do before the key
/// existed; of several the oldest; never one in the Trash, one of another provider, or by an address the caller
/// does not have. Mutations: the permalink rule dropped, the newest picked, a tombstone returned, any origin with
/// the address accepted, `None` matching a task without an address.
#[test]
fn the_task_of_a_message_is_found_by_key_or_permalink() -> erris::Result<()> {
    let found = |tasks: &[Task], permalink: Option<&str>| {
        task_of_message(tasks, CHANNEL, TS, permalink).map(|task| task.id.clone())
    };
    let by_key = keyed("k1", 2);
    let legacy = Task { origin: origin_at("Topaque", Some(PERMALINK)), ..task("k2", "unused") };
    let no_address = Task { origin: origin_at("Topaque", None), ..task("k3", "unused") };

    be::eq!(found(std::slice::from_ref(&by_key), Some(PERMALINK)), Some("k1".to_owned()))?;
    be::eq!(found(std::slice::from_ref(&legacy), Some(PERMALINK)), Some("k2".to_owned()))?;
    be::eq!(found(&[by_key.clone(), legacy.clone()], Some(PERMALINK)), Some("k2".to_owned()))?;
    be::eq!(found(&[Task { deleted_at: Some(3), ..by_key.clone() }], Some(PERMALINK)), None)?;
    let jira =
        Origin { provider: Some("jira".into()), ..be::some!(origin_at(&message_key(CHANNEL, TS), Some(PERMALINK)))? };
    be::eq!(found(&[Task { origin: Some(jira), ..task("k4", "unused") }], Some(PERMALINK)), None)?;
    be::eq!(found(&[legacy, no_address], None), None)?;
    Ok(())
}

/// A new task of a message carries, for a person whose OpenTodo opens links into the Slack app, an origin of kind
/// `url` with the app address and no id; otherwise the import origin under the message's key with the permalink. The
/// task of a saved message gets the same. Mutations: the link choice ignored or inverted, the id kept on the `url`
/// origin (OpenTodo would show it as the label), the permalink put into the `url` origin, one path choosing apart.
#[test]
fn a_new_task_of_a_message_opens_it_in_the_slack_app_when_opentodo_does() -> erris::Result<()> {
    let tz = zone()?;
    let import = be::some!(origin_at(&message_key(CHANNEL, TS), Some(PERMALINK)))?;
    for (app_links, want) in [(true, app_origin()), (false, import)] {
        let with = Context { app_links, ..ctx(&tz, &NO_MEMORY) };
        let made = be::some!(plan(&[message("Call Bob")], &[], &with).create.into_iter().next())?;
        be::eq!(&made.task.origin, &want, "plan, app links {app_links}")?;
        let saved_task =
            task_for_message(&saved("Call Bob", Some(PERMALINK), Source::default()), &wording(&tz, app_links));
        be::eq!(&saved_task.origin, &want, "saved message, app links {app_links}")?;
    }
    Ok(())
}

/// A to-do typed by hand, or one of a message Slack gave no timestamp for, keeps the import origin under the to-do's
/// id even when OpenTodo opens links into the Slack app: there is no message to open. Mutations: the `url` origin made
/// without a message, the to-do's id dropped.
#[test]
fn a_todo_without_a_message_keeps_the_import_origin() -> erris::Result<()> {
    let tz = zone()?;
    let by_hand = SlackTodo { permalink: Some(PERMALINK.into()), ..todo("T2", TodoStatus::Pending, None) };
    let no_ts = SlackTodo { id: "T3".into(), message_ts: None, ..message("Call Bob") };
    let got: Vec<Origin> =
        plan(&[by_hand, no_ts], &[], &ctx(&tz, &NO_MEMORY)).create.into_iter().map(|made| made.task.origin).collect();
    let want = vec![be::some!(origin_at("T2", Some(PERMALINK)))?, be::some!(origin_at("T3", Some(PERMALINK)))?];
    be::eq!(got, want)?;
    Ok(())
}

/// The address of the Slack app reads back as the channel and timestamp it was made of, values that needed escaping
/// included; any other address reads as nothing. Mutations: a value not decoded, a member read by position whatever
/// its name, a missing or extra member accepted, a broken or truncated escape read as text, an empty value accepted,
/// the https permalink read as an app address.
#[test]
fn an_app_address_reads_back_as_its_message() -> erris::Result<()> {
    be::eq!(address_message(&app_address(TEAM, CHANNEL, TS)), Some((CHANNEL.to_owned(), TS.to_owned())))?;
    be::eq!(address_message(APP_URL), Some((CHANNEL.to_owned(), TS.to_owned())))?;
    let (team, channel, ts) = ("T-._~ /ü", "C1?&id=x", "1700000000.000100&message=1%");
    be::eq!(address_message(&app_address(team, channel, ts)), Some((channel.to_owned(), ts.to_owned())))?;
    let refused = [
        PERMALINK,
        "slack://user?team=T0TEAM&id=C1&message=1",
        "slack://channel?team=T0TEAM&id=C1",
        "slack://channel?team=T0TEAM&id=C1&message=1&extra=2",
        "slack://channel?team=T0TEAM&message=1&id=C1",
        "slack://channel?team=T0TEAM&id=C1%2&message=1",
        "slack://channel?team=T0TEAM&id=C1%zz&message=1",
        "slack://channel?team=T0TEAM&id=C1%FF&message=1",
        "slack://channel?team=T0TEAM&id=&message=1",
        "slack://channel?team=&id=C1&message=1",
    ];
    for address in refused {
        be::eq!(address_message(address), None, "{address}")?;
    }
    Ok(())
}

/// A task whose origin opens its message in the Slack app pairs with the to-do of that message, under either link
/// choice, and is the message's task when asked without a permalink; one of another message is gone, reported under
/// that message's key. Mutations: the pair read from the origin id alone (a second task made for the message), the
/// `url` kind not taken as this service's, the gone skip without its key.
#[test]
fn a_task_opening_its_message_in_the_slack_app_is_its_pair() -> erris::Result<()> {
    let tz = zone()?;
    let memory = remembers(pending(None));
    let linked = Task { origin: Some(app_origin()), ..task("k1", "unused") };
    for app_links in [true, false] {
        let with = Context { app_links, ..ctx(&tz, &memory) };
        be::eq!(plan(&[message("Call Bob")], std::slice::from_ref(&linked), &with), empty(), "app links {app_links}")?;
    }
    let found = task_of_message(std::slice::from_ref(&linked), CHANNEL, TS, None).map(|task| task.id.as_str());
    be::eq!(found, Some("k1"))?;

    let other_ts = "1700000000.000999";
    let elsewhere = Origin { url: Some(app_address(TEAM, CHANNEL, other_ts)), ..app_origin() };
    let other = Task { origin: Some(elsewhere), ..task("k9", "unused") };
    let got = plan(&[message("Call Bob")], &[linked, other], &ctx(&tz, &memory));
    be::eq!(got, only_skips(vec![skip(&message_key(CHANNEL, other_ts), "k9", SkipReason::TodoGone)]))?;
    Ok(())
}

fn paired(todo_id: &str, task_id: &str, memory: Memory) -> Paired {
    Paired { todo_id: todo_id.into(), task_id: task_id.into(), memory }
}

/// What [`push`] sends for one pair: a Slack update and the memory to keep, never a task change.
fn pushed(todo_id: &str, task_id: &str, update: TodoUpdate, remember: Memory) -> PairChange {
    PairChange {
        todo_id: todo_id.into(),
        task_id: task_id.into(),
        slack: Some(update),
        task: None,
        remember: Some(remember),
        task_if_refused: None,
        remember_if_refused: None,
        gone: false,
        replaces: None,
    }
}

/// A task with a done state and a due, paired with `T1`.
fn changed(completed_at: Option<i64>, due: Option<Due>) -> Task {
    Task { completed_at, due, ..task("k1", "T1") }
}

/// What changed on a task reaches Slack without Slack's list: done state, due (in its own zone or date-only at the
/// default time), a cleared due, both at once; an unreadable due, an unchanged task, a pair whose task is missing,
/// and a trashed task whose to-do was completed already send nothing; the Trash completes a pending one. Mutations:
/// the status inverted or always sent, the due read in UTC or `default_time` ignored, a clear sent as `None`, two
/// changes for one pair, an unreadable due read as cleared, the Trash ignored or repeated, a missing task read as
/// trashed, the due of a trashed pair forgotten, a task patch planned, the order of `pairs` lost.
#[test]
fn push_sends_what_changed_in_opentodo() -> erris::Result<()> {
    let tz = zone()?;
    let at = secs("2026-12-12T08:30:00Z")?;
    let on_time = Some(berlin("2026-12-12", "09:30"));
    let one = |task: Task, memory: Memory| push(&[task], &[paired("T1", "k1", memory)], &ctx(&tz, &NO_MEMORY));
    let status = |status: TodoStatus| TodoUpdate { status: Some(status), date_due: None };
    let due_to = |secs: i64| TodoUpdate { status: None, date_due: Some(secs) };

    be::eq!(
        one(changed(Some(5), None), pending(None)),
        vec![pushed("T1", "k1", status(TodoStatus::Completed), completed(None))]
    )?;
    be::eq!(
        one(changed(None, None), completed(None)),
        vec![pushed("T1", "k1", status(TodoStatus::Pending), pending(None))]
    )?;
    let new_york = secs("2026-12-14T15:15:00Z")?;
    be::eq!(
        one(changed(None, Some(due("2026-12-14", Some("10:15"), Some("America/New_York")))), pending(Some(at))),
        vec![pushed("T1", "k1", due_to(new_york), pending(Some(new_york)))]
    )?;
    let date_only = secs("2026-12-15T08:00:00Z")?;
    be::eq!(
        one(changed(None, Some(due("2026-12-15", None, None))), pending(Some(at))),
        vec![pushed("T1", "k1", due_to(date_only), pending(Some(date_only)))]
    )?;
    be::eq!(one(changed(None, None), pending(Some(at))), vec![pushed("T1", "k1", due_to(0), pending(None))])?;
    let both = TodoUpdate { status: Some(TodoStatus::Completed), date_due: Some(date_only) };
    be::eq!(
        one(changed(Some(5), Some(due("2026-12-15", None, None))), pending(Some(at))),
        vec![pushed("T1", "k1", both, completed(Some(date_only)))]
    )?;
    let unreadable = Some(due("2026-12-12", Some("09:30"), Some("Mars/Olympus_Mons")));
    be::eq!(one(changed(None, unreadable.clone()), pending(Some(at))), Vec::new())?;
    be::eq!(
        one(changed(Some(5), unreadable), pending(Some(at))),
        vec![pushed("T1", "k1", status(TodoStatus::Completed), completed(Some(at)))]
    )?;
    be::eq!(one(changed(None, on_time.clone()), pending(Some(at))), Vec::new())?;

    let trashed = Task { deleted_at: Some(10), ..changed(None, None) };
    be::eq!(
        one(trashed.clone(), pending(Some(at))),
        vec![pushed("T1", "k1", status(TodoStatus::Completed), completed(Some(at)))]
    )?;
    be::eq!(one(trashed, completed(Some(at))), Vec::new())?;
    be::eq!(push(&[], &[paired("T1", "k1", pending(None))], &ctx(&tz, &NO_MEMORY)), Vec::new())?;

    let second = Task { completed_at: Some(5), ..task("k2", "T2") };
    let tasks = [changed(Some(5), on_time), second];
    let pairs =
        [paired("T2", "k2", pending(None)), paired("T9", "k9", pending(None)), paired("T1", "k1", pending(Some(at)))];
    be::eq!(
        push(&tasks, &pairs, &ctx(&tz, &NO_MEMORY)),
        vec![
            pushed("T2", "k2", status(TodoStatus::Completed), completed(None)),
            pushed("T1", "k1", status(TodoStatus::Completed), completed(Some(at))),
        ]
    )?;
    Ok(())
}

/// What push sent and remembered is what the next full pass finds, so that pass changes nothing: the two paths do
/// not undo each other. Mutations: a memory from push that disagrees with what was sent (a due not floored to
/// Slack's form, the Trash memory taking the task's due), a cleared due remembered as `0`.
#[test]
fn a_full_pass_after_push_changes_nothing() -> erris::Result<()> {
    let tz = zone()?;
    let at = secs("2026-12-12T08:30:00Z")?;
    let on_time = Some(berlin("2026-12-12", "09:30"));
    let scenarios = [
        (
            "completed and moved",
            TodoStatus::Pending,
            changed(Some(5), Some(due("2026-12-14", Some("10:15"), Some("America/New_York")))),
            pending(Some(at)),
        ),
        ("date only", TodoStatus::Pending, changed(None, Some(due("2026-12-15", None, None))), pending(Some(at))),
        ("cleared", TodoStatus::Pending, changed(None, None), pending(Some(at))),
        ("reopened", TodoStatus::Completed, changed(None, on_time), completed(Some(at))),
        ("trashed", TodoStatus::Pending, Task { deleted_at: Some(10), ..changed(None, None) }, pending(Some(at))),
    ];
    for (name, status, task, remembered) in scenarios {
        let mut todos = vec![todo("T1", status, Some(at))];
        let mut tasks = vec![task];
        let mut memory = remembers(remembered);
        let sent = push(&tasks, &[paired("T1", "k1", remembered)], &ctx(&tz, &memory));
        be::sure!(!sent.is_empty(), "{name}: push sent nothing")?;
        apply(&mut todos, &mut tasks, &mut memory, &only_pairs(sent))?;
        be::eq!(plan(&todos, &tasks, &ctx(&tz, &memory)), empty(), "{name}")?;
    }
    Ok(())
}

fn reword(todo_id: &str, task_id: &str, rewrite: &Rewrite) -> Reword {
    Reword { todo_id: todo_id.into(), task_id: task_id.into(), rewrite: rewrite.clone() }
}

/// A re-import words the task of a message to-do exactly as [`plan`] words a new task of that to-do (one expectation
/// for both): an old wording in a project is rewritten; the same task already reading so and in the Inbox is left
/// out; reading so but in a project, or differing in the description alone, it is still listed, since it must move or
/// read right. Mutations: the two wordings apart (another template, source, link choice or names), the project not
/// compared (a task in a project never moved), the description not compared, a task already right listed (a rewrite
/// on every pass).
#[test]
fn a_reimport_words_the_task_as_a_new_one_and_moves_it_to_the_inbox() -> erris::Result<()> {
    let tz = zone()?;
    let names = BTreeMap::from([("U1".to_owned(), "Ann".to_owned())]);
    let sources = BTreeMap::from([(message_key(CHANNEL, TS), ann_in_general())]);
    let with = Context { names: &names, sources: &sources, ..ctx(&tz, &NO_MEMORY) };
    let todos = [message("<@U1> call Bob")];
    let want = Rewrite {
        title: format!("{DATE} · #general · Ann: @Ann call Bob"),
        description: Some(format!("{APP_LINK}\n\n{DATE} · #general · Ann\n\n@Ann call Bob")),
        origin: Some(app_origin()),
    };
    let made = be::some!(plan(&todos, &[], &with).create.into_iter().next())?.task;
    be::eq!(Rewrite { title: made.title, description: made.description, origin: Some(made.origin) }, want.clone())?;

    let old = Task { title: "Call Bob".into(), description: Some("old text".into()), ..keyed("k1", 1) };
    be::eq!(rewords(&todos, std::slice::from_ref(&old), &with), vec![reword("T1", "k1", &want)])?;
    let right = Task {
        title: want.title.clone(),
        description: want.description.clone(),
        project_id: None,
        origin: want.origin.clone(),
        ..old
    };
    be::empty!(rewords(&todos, std::slice::from_ref(&right), &with))?;
    let unchanged = Rewrite { origin: None, ..want };
    let in_project = Task { project_id: Some("project-1".into()), ..right.clone() };
    be::eq!(rewords(&todos, &[in_project], &with), vec![reword("T1", "k1", &unchanged)])?;
    let other_description = Task { description: None, ..right };
    be::eq!(rewords(&todos, &[other_description], &with), vec![reword("T1", "k1", &unchanged)])?;
    Ok(())
}

/// A re-import brings the origin of a task to the one a new task of its to-do carries today, in both directions of
/// the link choice, when both name the same message; once brought, it asks nothing more. Mutations: the origin not
/// compared (a task kept on the old form), the origin rewritten on every pass, the link choice not followed back to
/// the import form, the permalink or key left out of it.
#[test]
fn a_reimport_brings_the_origin_to_todays_form() -> erris::Result<()> {
    let tz = zone()?;
    let todos = [message("Call Bob")];
    let cases = [
        (true, keyed("k1", 1).origin, Some(app_origin())),
        (false, Some(app_origin()), origin_at(&message_key(CHANNEL, TS), Some(PERMALINK))),
    ];
    for (app_links, before, after) in cases {
        let with = Context { app_links, ..ctx(&tz, &NO_MEMORY) };
        let made = be::some!(plan(&todos, &[], &with).create.into_iter().next())?.task;
        let old = Task {
            title: made.title.clone(),
            description: made.description.clone(),
            project_id: None,
            origin: before,
            ..task("k1", "unused")
        };
        let want = Rewrite { title: made.title, description: made.description, origin: after.clone() };
        let got = rewords(&todos, std::slice::from_ref(&old), &with);
        be::eq!(got, vec![reword("T1", "k1", &want)], "app links {app_links}")?;
        let brought = Task { origin: after, ..old };
        be::empty!(rewords(&todos, &[brought], &with), "app links {app_links}")?;
    }
    Ok(())
}

/// A task whose origin names the to-do's opaque id, not its message's key, keeps its origin on a re-import: the new
/// form would name another key. Right in words and in the Inbox, it is not listed at all; in a project, it is moved
/// with its origin left alone. Mutations: the keys not compared (the to-do's id lost), a kept origin counted as wrong
/// (a rewrite on every pass).
#[test]
fn a_reimport_keeps_an_origin_under_the_todo_id() -> erris::Result<()> {
    let tz = zone()?;
    let todos = [message("Call Bob")];
    for app_links in [true, false] {
        let with = Context { app_links, ..ctx(&tz, &NO_MEMORY) };
        let made = be::some!(plan(&todos, &[], &with).create.into_iter().next())?.task;
        let opaque = Task {
            title: made.title.clone(),
            description: made.description.clone(),
            project_id: None,
            origin: origin_at("T1", Some(PERMALINK)),
            ..task("k1", "unused")
        };
        be::empty!(rewords(&todos, std::slice::from_ref(&opaque), &with), "app links {app_links}")?;
        let in_project = Task { project_id: Some("project-1".into()), ..opaque };
        let want = Rewrite { title: made.title, description: made.description, origin: None };
        be::eq!(rewords(&todos, &[in_project], &with), vec![reword("T1", "k1", &want)], "app links {app_links}")?;
    }
    Ok(())
}

/// A re-import never takes the web address off a task: when Slack gives no permalink this time, the origin a new task
/// would carry has none, and the task keeps its own. Mutation: an origin without an address written over one with.
#[test]
fn a_reimport_never_drops_the_address_of_an_origin() -> erris::Result<()> {
    let tz = zone()?;
    let with = Context { app_links: false, ..ctx(&tz, &NO_MEMORY) };
    let todos = [SlackTodo { permalink: None, ..message("Call Bob") }];
    let made = be::some!(plan(&todos, &[], &with).create.into_iter().next())?.task;
    be::eq!(&made.origin.url, &None)?;
    let addressed = Task {
        title: made.title,
        description: made.description,
        project_id: None,
        origin: origin_at(&message_key(CHANNEL, TS), Some(PERMALINK)),
        ..task("k1", "unused")
    };
    be::empty!(rewords(&todos, &[addressed], &with))?;
    Ok(())
}

/// A task in the Trash whose origin opens its message in the Slack app still stands for the to-do: no second task is
/// made. Mutation: the Trash matched by the origin id alone.
#[test]
fn a_trashed_task_opening_its_message_in_the_slack_app_is_never_recreated() -> erris::Result<()> {
    let tz = zone()?;
    let memory = remembers(pending(None));
    let trashed = Task { origin: Some(app_origin()), deleted_at: Some(10), ..task("k1", "unused") };
    let got = plan(&[message("Call Bob")], &[trashed], &ctx(&tz, &memory));
    be::empty!(got.create)?;
    Ok(())
}

/// The web address finds only an import task: a link someone attached by hand to the same message, kept by OpenTodo as
/// a `url` origin of provider `slack`, is not this service's task of it. Mutation: the address compared on any kind.
#[test]
fn a_hand_made_link_to_the_message_is_not_its_task() -> erris::Result<()> {
    let by_hand = Origin { kind: "url".into(), provider: Some("slack".into()), id: None, url: Some(PERMALINK.into()) };
    let linked = Task { origin: Some(by_hand), ..task("k1", "unused") };
    be::none!(task_of_message(&[linked], CHANNEL, TS, Some(PERMALINK)))?;
    let import = Task { origin: origin_at("T1", Some(PERMALINK)), ..task("k2", "unused") };
    let found =
        task_of_message(std::slice::from_ref(&import), CHANNEL, TS, Some(PERMALINK)).map(|task| task.id.as_str());
    be::eq!(found, Some("k2"))?;
    Ok(())
}

/// A re-import never touches a completed task, a task in the Trash, a task whose to-do Slack no longer lists, or the
/// second task claiming a to-do; the pair it does touch is the one [`plan`] pairs (the older). Mutations: the
/// completed or trashed filter dropped, an orphan reworded, a duplicate reworded, the newer of two taken as the pair.
#[test]
fn a_reimport_leaves_completed_trashed_and_todo_less_tasks_alone() -> erris::Result<()> {
    let tz = zone()?;
    let todos = [
        todo("T1", TodoStatus::Pending, None),
        todo("T2", TodoStatus::Pending, None),
        todo("T4", TodoStatus::Pending, None),
    ];
    let tasks = [
        Task { completed_at: Some(5), ..task("k1", "T1") },
        Task { deleted_at: Some(5), ..task("k2", "T2") },
        task("k3", "T9"),
        Task { created_at: 2, ..task("k5", "T4") },
        task("k4", "T4"),
    ];
    let got = rewords(&todos, &tasks, &ctx(&tz, &NO_MEMORY));
    be::eq!(got, vec![reword("T4", "k4", &Rewrite { title: "Call Bob".into(), description: None, origin: None })])?;
    let pairs: Vec<(&str, &str)> =
        open_pairs(&todos, &tasks).into_iter().map(|(todo, task)| (todo.id.as_str(), task.id.as_str())).collect();
    be::eq!(pairs, vec![("T4", "k4")])?;
    Ok(())
}

/// The task of a to-do typed by hand gets the plain wording, its first line and the rest only when there is more,
/// whatever the template, the sources and the link choice. Mutations: a header, a date or a link put on a to-do
/// without a message, the template applied to it.
#[test]
fn a_reimported_hand_typed_todo_gets_the_plain_wording() -> erris::Result<()> {
    let tz = zone()?;
    let sources = BTreeMap::from([("T2".to_owned(), ann_in_general())]);
    let own = be::some!(Template::parse("{author}: {short-text}", "{link}\n{text}").ok())?;
    let multi_line = SlackTodo { title: "Call Bob\nabout it".into(), ..todo("T2", TodoStatus::Pending, None) };
    let old = Task { title: "Slack: Call Bob".into(), description: Some("old".into()), ..task("k2", "T2") };
    let want = Rewrite { title: "Call Bob".into(), description: Some("Call Bob\nabout it".into()), origin: None };
    for app_links in [true, false] {
        let with = Context { sources: &sources, app_links, template: &own, ..ctx(&tz, &NO_MEMORY) };
        let got = rewords(std::slice::from_ref(&multi_line), std::slice::from_ref(&old), &with);
        be::eq!(got, vec![reword("T2", "k2", &want)], "app links {app_links}")?;
    }
    Ok(())
}
