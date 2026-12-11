//! Unit tests for [`crate::plan`]: one pass over hand-made to-dos and tasks, in Berlin's winter time (UTC+1).

use crate::{Context, PairChange, Plan, Skip, SkipReason, plan};
use erris::be;
use erris::prelude::*;
use jiff::tz::TimeZone;
use jiff::{Timestamp, civil};
use model::{Due, NewTask, Origin, SlackTodo, Task, TaskPatch, TodoSource, TodoStatus, TodoUpdate};
use std::collections::BTreeMap;

const FIELD: &str = "slack-state";
const PROJECT: &str = "project-1";
const ZONE: &str = "Europe/Berlin";
const NOW_MS: i64 = 1_765_500_000_000;
/// When every test to-do was created; Slack writes a cleared due as this value.
const CREATED: i64 = 1_765_000_000;

fn zone() -> erris::Result<TimeZone> {
    Ok(TimeZone::get(ZONE)?)
}

/// Nobody is known by name.
static NO_NAMES: BTreeMap<String, String> = BTreeMap::new();

fn ctx(tz: &TimeZone) -> Context<'_> {
    Context {
        names: &NO_NAMES,
        project_id: PROJECT,
        field_id: FIELD,
        tz,
        tz_name: ZONE,
        default_time: civil::time(9, 0, 0, 0),
        now_ms: NOW_MS,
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

fn todo(id: &str, status: TodoStatus, date_due: Option<i64>) -> SlackTodo {
    SlackTodo {
        id: id.into(),
        title: "Call Bob".into(),
        status,
        date_created: CREATED,
        date_due,
        source: TodoSource::Manual,
        permalink: None,
    }
}

fn slack_origin(todo_id: &str) -> Option<Origin> {
    Some(Origin { kind: "import".into(), provider: Some("slack".into()), id: Some(todo_id.into()), url: None })
}

/// A live, open task in the project, paired with `todo_id`, remembering `memory`.
fn task(id: &str, todo_id: &str, memory: Option<&str>) -> Task {
    Task {
        id: id.into(),
        title: "Call Bob".into(),
        project_id: Some(PROJECT.into()),
        due: None,
        completed_at: None,
        deleted_at: None,
        created_at: 1,
        origin: slack_origin(todo_id),
        fields: memory.map(|text| BTreeMap::from([(FIELD.to_owned(), text.to_owned())])).unwrap_or_default(),
    }
}

fn memory(text: &str) -> BTreeMap<String, String> {
    BTreeMap::from([(FIELD.to_owned(), text.to_owned())])
}

fn pair(slack: Option<TodoUpdate>, task: Option<TaskPatch>) -> PairChange {
    PairChange { todo_id: "T1".into(), task_id: "k1".into(), slack, task, task_if_refused: None }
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

/// Applies a plan the way the two services would: a created task gets an id, Slack writes a cleared due as the
/// creation time, a patch merges its fields.
fn apply(todos: &mut [SlackTodo], tasks: &mut Vec<Task>, plan: &Plan) -> erris::Result<()> {
    for (n, new) in plan.create.iter().enumerate() {
        tasks.push(Task {
            id: format!("new-{n}"),
            title: new.title.clone(),
            project_id: Some(new.project_id.clone()),
            due: new.due.clone(),
            completed_at: None,
            deleted_at: None,
            created_at: NOW_MS,
            origin: Some(new.origin.clone()),
            fields: new.fields.clone(),
        });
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
            task.fields.extend(patch.fields.clone());
        }
    }
    Ok(())
}

/// Plans, applies, plans again: the first pass must change something and the second nothing.
fn converges(name: &str, mut todos: Vec<SlackTodo>, mut tasks: Vec<Task>) -> erris::Result<()> {
    let tz = zone()?;
    let first = plan(&todos, &tasks, &ctx(&tz));
    be::sure!(!first.is_empty(), "{name}: the first pass changed nothing")?;
    apply(&mut todos, &mut tasks, &first)?;
    let second = plan(&todos, &tasks, &ctx(&tz));
    be::sure!(second.is_empty(), "{name}: the second pass is not empty: {second:?}")?;
    Ok(())
}

/// A pending to-do without a task gets one with its origin, its due in the zone and its memory; a completed one
/// gets nothing; a blank title becomes `Slack to-do`. Mutations: origin or permalink dropped, the due written in
/// UTC, memory not set, a completed to-do created, a blank title kept.
#[test]
fn a_new_pending_todo_gets_a_task_and_a_completed_one_nothing() -> erris::Result<()> {
    let tz = zone()?;
    let at = secs("2026-12-12T08:30:00Z")?;
    let mut pending = todo("T1", TodoStatus::Pending, Some(at));
    pending.permalink = Some("https://slack.example/archives/C1/p1".into());
    let mut blank = todo("T2", TodoStatus::Pending, None);
    blank.title = "  \t".into();
    let done = todo("T3", TodoStatus::Completed, Some(at));

    let got = plan(&[pending, blank, done], &[], &ctx(&tz));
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
            NewTask {
                title: "Call Bob".into(),
                description: None,
                project_id: PROJECT.into(),
                due: Some(berlin("2026-12-12", "09:30")),
                origin: origin("T1", Some("https://slack.example/archives/C1/p1")),
                fields: memory(&format!("pending {at}")),
            },
            NewTask {
                title: "Slack to-do".into(),
                description: None,
                project_id: PROJECT.into(),
                due: None,
                origin: origin("T2", None),
                fields: memory("pending -"),
            },
        ],
        pairs: Vec::new(),
        skipped: Vec::new(),
    };
    be::eq!(got, want)?;
    Ok(())
}

/// Slack completing or reopening a to-do moves the task with it, never Slack. Mutations: `completed_at` not set or
/// set to another time, a reopened task left completed, a Slack update echoed back, memory not rewritten.
#[test]
fn a_status_changed_in_slack_moves_the_task() -> erris::Result<()> {
    let tz = zone()?;
    let completed = plan(&[todo("T1", TodoStatus::Completed, None)], &[task("k1", "T1", Some("pending -"))], &ctx(&tz));
    let patch = TaskPatch { completed_at: Some(Some(NOW_MS)), due: None, fields: memory("completed -") };
    be::eq!(completed, only_pairs(vec![pair(None, Some(patch))]))?;

    let mut done = task("k1", "T1", Some("completed -"));
    done.completed_at = Some(5);
    let reopened = plan(&[todo("T1", TodoStatus::Pending, None)], &[done], &ctx(&tz));
    let patch = TaskPatch { completed_at: Some(None), due: None, fields: memory("pending -") };
    be::eq!(reopened, only_pairs(vec![pair(None, Some(patch))]))?;
    Ok(())
}

/// OpenTodo completing or reopening a task moves the to-do, and the task only learns the new memory. Mutations:
/// the Slack status not sent or inverted, `completed_at` rewritten on the task, memory left behind.
#[test]
fn a_status_changed_in_opentodo_moves_the_todo() -> erris::Result<()> {
    let tz = zone()?;
    let mut done = task("k1", "T1", Some("pending -"));
    done.completed_at = Some(5);
    let completed = plan(&[todo("T1", TodoStatus::Pending, None)], &[done], &ctx(&tz));
    let update = TodoUpdate { status: Some(TodoStatus::Completed), date_due: None };
    let patch = TaskPatch { fields: memory("completed -"), ..TaskPatch::default() };
    be::eq!(completed, only_pairs(vec![pair(Some(update), Some(patch))]))?;

    let open = task("k1", "T1", Some("completed -"));
    let reopened = plan(&[todo("T1", TodoStatus::Completed, None)], &[open], &ctx(&tz));
    let update = TodoUpdate { status: Some(TodoStatus::Pending), date_due: None };
    let patch = TaskPatch { fields: memory("pending -"), ..TaskPatch::default() };
    be::eq!(reopened, only_pairs(vec![pair(Some(update), Some(patch))]))?;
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
    let mut moved = task("k1", "T1", Some(&format!("pending {old}")));
    moved.due = Some(berlin("2026-12-20", "11:00"));
    let got = plan(&[todo("T1", TodoStatus::Pending, Some(slack_new))], &[moved], &ctx(&tz));
    let patch = TaskPatch {
        due: Some(Some(berlin("2026-12-13", "17:00"))),
        fields: memory(&format!("pending {slack_new}")),
        ..TaskPatch::default()
    };
    be::eq!(got, only_pairs(vec![pair(None, Some(patch))]))?;

    let mut done = task("k1", "T1", Some("pending -"));
    done.completed_at = Some(5);
    let got = plan(&[todo("T1", TodoStatus::Completed, None)], &[done], &ctx(&tz));
    let patch = TaskPatch { fields: memory("completed -"), ..TaskPatch::default() };
    be::eq!(got, only_pairs(vec![pair(None, Some(patch))]))?;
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
    let remembered = format!("pending {at}");
    let with_due = |due: Option<Due>| {
        let mut paired = task("k1", "T1", Some(&remembered));
        paired.due = due;
        paired
    };

    let moved = secs("2026-12-13T16:00:00Z")?;
    let got = plan(
        &[todo("T1", TodoStatus::Pending, Some(moved))],
        &[with_due(Some(berlin("2026-12-12", "09:30")))],
        &ctx(&tz),
    );
    let patch = TaskPatch {
        due: Some(Some(berlin("2026-12-13", "17:00"))),
        fields: memory(&format!("pending {moved}")),
        ..TaskPatch::default()
    };
    be::eq!(got, only_pairs(vec![pair(None, Some(patch))]))?;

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
        let got = plan(&[todo("T1", TodoStatus::Pending, Some(at))], &[with_due(task_due)], &ctx(&tz));
        let update = TodoUpdate { status: None, date_due: Some(want) };
        let patch = TaskPatch { fields: memory(&format!("pending {want}")), ..TaskPatch::default() };
        be::eq!(got, only_pairs(vec![pair(Some(update), Some(patch))]), "{name}")?;
    }

    let cleared = plan(&[todo("T1", TodoStatus::Pending, Some(at))], &[with_due(None)], &ctx(&tz));
    let update = TodoUpdate { status: None, date_due: Some(0) };
    let patch = TaskPatch { fields: memory("pending -"), ..TaskPatch::default() };
    be::eq!(cleared, only_pairs(vec![pair(Some(update), Some(patch))]))?;

    let slack_cleared = plan(
        &[todo("T1", TodoStatus::Pending, Some(CREATED))],
        &[with_due(Some(berlin("2026-12-12", "09:30")))],
        &ctx(&tz),
    );
    let patch = TaskPatch { due: Some(None), fields: memory("pending -"), ..TaskPatch::default() };
    be::eq!(slack_cleared, only_pairs(vec![pair(None, Some(patch))]))?;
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
    let first = plan(&todos, &tasks, &ctx(&tz));
    let created = be::some!(first.create.first())?;
    be::eq!(created.due, Some(berlin("2026-12-12", "09:30")))?;
    be::eq!(created.fields, memory(&format!("pending {floored}")))?;

    apply(&mut todos, &mut tasks, &first)?;
    be::eq!(plan(&todos, &tasks, &ctx(&tz)), empty())?;
    Ok(())
}

/// A task in the Trash completes its pending to-do once (from the oldest tombstone) and is never patched or
/// recreated; a completed to-do with a trashed task is left alone. Mutations: a `NewTask` for a trashed pair, a
/// task patch on a tombstone, the newer tombstone picked, a completed to-do sent again.
#[test]
fn a_trashed_task_completes_its_todo_and_is_never_recreated() -> erris::Result<()> {
    let tz = zone()?;
    let mut newer = task("k2", "T1", Some("pending -"));
    newer.created_at = 9;
    newer.deleted_at = Some(10);
    let mut older = task("k1", "T1", Some("pending -"));
    older.deleted_at = Some(11);
    let tasks = vec![newer, older];

    let got = plan(&[todo("T1", TodoStatus::Pending, None)], &tasks, &ctx(&tz));
    let update = TodoUpdate { status: Some(TodoStatus::Completed), date_due: None };
    let remember = TaskPatch { fields: memory("completed -"), ..TaskPatch::default() };
    be::eq!(got, only_pairs(vec![pair(Some(update), Some(remember))]))?;

    be::eq!(plan(&[todo("T1", TodoStatus::Completed, None)], &tasks, &ctx(&tz)), empty())?;
    Ok(())
}

/// The Trash completes a to-do once. Reopened in Slack afterwards, it stays open: only its owner can have done
/// that. Taken back out of the Trash, the task reads as reopened in OpenTodo and reopens the to-do. Mutations:
/// the memory not written on the trashed task (the to-do is completed again on every pass), a restored task
/// completed because Slack is.
#[test]
fn the_trash_completes_a_todo_once_and_a_restore_reopens_it() -> erris::Result<()> {
    let tz = zone()?;
    let mut trashed = task("k1", "T1", Some("completed -"));
    trashed.deleted_at = Some(10);
    let reopened_in_slack = plan(&[todo("T1", TodoStatus::Pending, None)], &[trashed], &ctx(&tz));
    be::eq!(reopened_in_slack, only_skips(vec![skip("T1", "k1", SkipReason::ReopenedAfterTrash)]))?;

    let restored = task("k1", "T1", Some("completed -"));
    let got = plan(&[todo("T1", TodoStatus::Completed, None)], &[restored], &ctx(&tz));
    let reopen = TodoUpdate { status: Some(TodoStatus::Pending), date_due: None };
    let remember = TaskPatch { fields: memory("pending -"), ..TaskPatch::default() };
    be::eq!(got, only_pairs(vec![pair(Some(reopen), Some(remember))]))?;
    Ok(())
}

/// A trashed task keeps the due it remembered, so a due Slack moved before the Trash still reaches the task when it
/// is restored; in the Inbox, where the memory cannot be written, a trashed task is left alone. Mutations: the
/// Trash memory taking Slack's current due (the restore then sends the task's old due to Slack), a to-do
/// completed for a trashed Inbox task (again on every pass, since nothing remembers it).
#[test]
fn the_trash_keeps_the_remembered_due_and_leaves_the_inbox_alone() -> erris::Result<()> {
    let tz = zone()?;
    let moved = secs("2026-12-12T08:30:00Z")?;
    let mut trashed = task("k1", "T1", Some("pending 1765000800"));
    trashed.deleted_at = Some(10);
    let got = plan(&[todo("T1", TodoStatus::Pending, Some(moved))], &[trashed.clone()], &ctx(&tz));
    let update = TodoUpdate { status: Some(TodoStatus::Completed), date_due: None };
    let remember = TaskPatch { fields: memory("completed 1765000800"), ..TaskPatch::default() };
    be::eq!(got, only_pairs(vec![pair(Some(update), Some(remember))]))?;

    trashed.project_id = None;
    let got = plan(&[todo("T1", TodoStatus::Pending, None)], &[trashed], &ctx(&tz));
    be::eq!(got, only_skips(vec![skip("T1", "k1", SkipReason::InboxTask)]))?;
    Ok(())
}

/// A to-do Slack lists twice, as it may when the list shifts between pages, makes one task and one change of a
/// pair. Mutation: the second
/// sight planned like the first.
#[test]
fn a_todo_listed_twice_makes_one_task() -> erris::Result<()> {
    let tz = zone()?;
    let twice = [todo("T1", TodoStatus::Pending, None), todo("T1", TodoStatus::Pending, None)];
    be::eq!(plan(&twice, &[], &ctx(&tz)).create.len(), 1)?;

    let mut done = task("k1", "T1", Some("pending -"));
    done.completed_at = Some(5);
    be::eq!(plan(&twice, &[done], &ctx(&tz)).pairs.len(), 1)?;
    Ok(())
}

/// When Slack refuses an update, what Slack itself changed still reaches the task, and the memory learns that
/// much only. Here the task's due moved (for Slack) while the to-do was completed in Slack (for the task).
/// Mutations: no fallback (one refused update holds the pair for good), a fallback that also remembers the due
/// Slack never took (the next pass would then move the task's due back).
#[test]
fn what_slack_changed_reaches_the_task_even_when_slack_refuses_the_update() -> erris::Result<()> {
    let tz = zone()?;
    let mut moved = task("k1", "T1", Some("pending -"));
    moved.due = Some(berlin("2026-12-20", "11:00"));
    let got = plan(&[todo("T1", TodoStatus::Completed, None)], &[moved], &ctx(&tz));
    let at = secs("2026-12-20T10:00:00Z")?;
    let expected = PairChange {
        todo_id: "T1".into(),
        task_id: "k1".into(),
        slack: Some(TodoUpdate { status: None, date_due: Some(at) }),
        task: Some(TaskPatch {
            completed_at: Some(Some(NOW_MS)),
            due: None,
            fields: memory(&format!("completed {at}")),
        }),
        task_if_refused: Some(TaskPatch { completed_at: Some(Some(NOW_MS)), due: None, fields: memory("completed -") }),
    };
    be::eq!(got, only_pairs(vec![expected]))?;

    // Only OpenTodo changed: nothing came from Slack, so a refusal leaves the task as it is.
    let mut only_task = task("k1", "T1", Some("pending -"));
    only_task.completed_at = Some(5);
    let got = plan(&[todo("T1", TodoStatus::Pending, None)], &[only_task], &ctx(&tz));
    be::eq!(got.pairs.first().map(|pair| pair.task_if_refused.clone()), Some(None))?;
    Ok(())
}

/// A task without memory whose due cannot be read keeps that due. Mutation: an unreadable due cleared because
/// Slack has none.
#[test]
fn without_memory_an_unreadable_task_due_is_kept() -> erris::Result<()> {
    let tz = zone()?;
    let mut odd = task("k1", "T1", None);
    odd.due = Some(due("2026-12-20", Some("11:00"), Some("Nowhere/Zone")));
    let got = plan(&[todo("T1", TodoStatus::Pending, None)], &[odd], &ctx(&tz));
    let remember = TaskPatch { fields: memory("pending -"), ..TaskPatch::default() };
    be::eq!(got, only_pairs(vec![pair(None, Some(remember))]))?;
    Ok(())
}

/// A pair in the Inbox is skipped even when the sides differ. Mutations: the Inbox check dropped or moved after
/// the changes are planned.
#[test]
fn an_inbox_pair_is_skipped() -> erris::Result<()> {
    let tz = zone()?;
    let mut inbox = task("k1", "T1", Some("pending -"));
    inbox.project_id = None;
    inbox.due = Some(berlin("2026-12-20", "11:00"));
    let got = plan(&[todo("T1", TodoStatus::Completed, None)], &[inbox], &ctx(&tz));
    be::eq!(got, only_skips(vec![skip("T1", "k1", SkipReason::InboxTask)]))?;
    Ok(())
}

/// Without a readable memory Slack is the truth: the task takes Slack's status and due and learns the memory, and
/// Slack gets nothing. Malformed memories read the same as none. Mutations: a lenient parser (extra words, `+5`,
/// another status, a double space), a Slack update sent, the due or status not matched.
#[test]
fn without_memory_the_task_is_made_to_match_slack() -> erris::Result<()> {
    let tz = zone()?;
    let at = secs("2026-12-12T08:30:00Z")?;
    let malformed = [
        None,
        Some(""),
        Some("pending"),
        Some("pending  -"),
        Some("done -"),
        Some("Pending -"),
        Some("pending 12x"),
        Some("pending +5"),
        Some("pending 05"),
        Some("completed - extra"),
    ];
    for stored in malformed {
        let mut unknown = task("k1", "T1", stored);
        unknown.completed_at = Some(5);
        unknown.due = Some(berlin("2026-12-20", "11:00"));
        let got = plan(&[todo("T1", TodoStatus::Pending, Some(at))], &[unknown], &ctx(&tz));
        let patch = TaskPatch {
            completed_at: Some(None),
            due: Some(Some(berlin("2026-12-12", "09:30"))),
            fields: memory(&format!("pending {at}")),
        };
        be::eq!(got, only_pairs(vec![pair(None, Some(patch))]), "memory {stored:?}")?;
    }
    Ok(())
}

/// A Salesforce to-do takes nothing from OpenTodo: a Slack change still moves the task, a task change is one
/// `ReadOnlySource` skip with the memory kept, and a trashed task cannot complete it. Mutations: the editable
/// check dropped, the memory advanced on a refused change, two skips for one pair.
#[test]
fn a_salesforce_todo_takes_no_change_from_opentodo() -> erris::Result<()> {
    let tz = zone()?;
    let salesforce = |status: TodoStatus| {
        let mut sf = todo("T1", status, None);
        sf.source = TodoSource::SalesforceTask;
        sf
    };

    let got = plan(&[salesforce(TodoStatus::Completed)], &[task("k1", "T1", Some("pending -"))], &ctx(&tz));
    let patch = TaskPatch { completed_at: Some(Some(NOW_MS)), due: None, fields: memory("completed -") };
    be::eq!(got, only_pairs(vec![pair(None, Some(patch))]))?;

    let mut changed = task("k1", "T1", Some("pending -"));
    changed.completed_at = Some(5);
    changed.due = Some(berlin("2026-12-20", "11:00"));
    let got = plan(&[salesforce(TodoStatus::Pending)], &[changed], &ctx(&tz));
    be::eq!(got, only_skips(vec![skip("T1", "k1", SkipReason::ReadOnlySource)]))?;

    let mut trashed = task("k1", "T1", Some("pending -"));
    trashed.deleted_at = Some(5);
    let got = plan(&[salesforce(TodoStatus::Pending)], &[trashed], &ctx(&tz));
    be::eq!(got, only_skips(vec![skip("T1", "k1", SkipReason::ReadOnlySource)]))?;
    Ok(())
}

/// The oldest live task is the pair (the id breaks a tie) and any other is a `DuplicateTask`; a live task whose
/// to-do is gone is a `TodoGone`, ordered by task id, a trashed one is silent, and a task without a Slack origin
/// is ignored. Mutations: the newest picked, the tie broken the other way, a duplicate patched, a gone task
/// completed or deleted, a trashed orphan reported.
#[test]
fn duplicates_and_gone_todos_are_skipped() -> erris::Result<()> {
    let tz = zone()?;
    let mut newer = task("k0", "T1", Some("pending -"));
    newer.created_at = 2;
    let tie = task("k2", "T1", Some("pending -"));
    let oldest = task("k1", "T1", Some("pending -"));
    let mut trashed_older = task("k9", "T1", Some("pending -"));
    trashed_older.created_at = 0;
    trashed_older.deleted_at = Some(3);
    let gone_z = task("z", "T-gone", Some("pending -"));
    let gone_a = task("a", "T-gone", Some("pending -"));
    let mut gone_trashed = task("b", "T-gone", Some("pending -"));
    gone_trashed.deleted_at = Some(3);
    let mut foreign = task("c", "T-other", None);
    foreign.origin =
        Some(Origin { kind: "import".into(), provider: Some("jira".into()), id: Some("T1".into()), url: None });
    let mut manual = task("d", "T1", None);
    manual.origin = None;
    let tasks = vec![newer, tie, gone_z, oldest, trashed_older, gone_a, gone_trashed, foreign, manual];

    let got = plan(&[todo("T1", TodoStatus::Completed, None)], &tasks, &ctx(&tz));
    let patch = TaskPatch { completed_at: Some(Some(NOW_MS)), due: None, fields: memory("completed -") };
    let want = Plan {
        create: Vec::new(),
        pairs: vec![pair(None, Some(patch))],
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

/// Every rule that changes something converges in one pass. Mutations: a task due written so that it reads back
/// as another instant, a memory that disagrees with what was applied, an echo of a change to the side it came from.
#[test]
fn a_planned_pass_converges() -> erris::Result<()> {
    let at = secs("2026-12-12T08:30:00Z")?;
    let moved = secs("2026-12-13T16:00:00Z")?;
    let remembered = format!("pending {at}");
    let with = |memory: Option<&str>, completed_at: Option<i64>, due: Option<Due>| {
        let mut paired = task("k1", "T1", memory);
        paired.completed_at = completed_at;
        paired.due = due;
        paired
    };
    let pending = |date_due: Option<i64>| todo("T1", TodoStatus::Pending, date_due);
    let completed = |date_due: Option<i64>| todo("T1", TodoStatus::Completed, date_due);
    let on_time = Some(berlin("2026-12-12", "09:30"));

    let mut blank = pending(Some(secs("2026-12-12T08:30:37Z")?));
    blank.title = String::new();
    let scenarios = vec![
        ("create", vec![blank], Vec::new()),
        ("completed in Slack", vec![completed(Some(at))], vec![with(Some(&remembered), None, on_time.clone())]),
        (
            "reopened in Slack",
            vec![pending(Some(at))],
            vec![with(Some(&format!("completed {at}")), Some(5), on_time.clone())],
        ),
        ("completed in OpenTodo", vec![pending(Some(at))], vec![with(Some(&remembered), Some(5), on_time.clone())]),
        ("reopened in OpenTodo", vec![completed(None)], vec![with(Some("completed -"), None, None)]),
        ("both completed", vec![completed(Some(at))], vec![with(Some(&remembered), Some(5), on_time.clone())]),
        ("due moved in Slack", vec![pending(Some(moved))], vec![with(Some(&remembered), None, on_time.clone())]),
        (
            "due moved on both",
            vec![pending(Some(moved))],
            vec![with(Some(&remembered), None, Some(berlin("2026-12-20", "11:00")))],
        ),
        (
            "due moved in OpenTodo",
            vec![pending(Some(at))],
            vec![with(Some(&remembered), None, Some(due("2026-12-14", Some("10:15"), Some("America/New_York"))))],
        ),
        (
            "date-only due in OpenTodo",
            vec![pending(Some(at))],
            vec![with(Some(&remembered), None, Some(due("2026-12-15", None, None)))],
        ),
        ("due cleared in OpenTodo", vec![pending(Some(at))], vec![with(Some(&remembered), None, None)]),
        ("due cleared in Slack", vec![pending(Some(CREATED))], vec![with(Some(&remembered), None, on_time.clone())]),
        ("no memory", vec![pending(Some(at))], vec![with(None, Some(5), Some(berlin("2026-12-20", "11:00")))]),
        ("malformed memory", vec![completed(None)], vec![with(Some("done"), None, on_time)]),
        (
            "trash",
            vec![pending(None)],
            vec![{
                let mut trashed = with(Some("pending -"), None, None);
                trashed.deleted_at = Some(5);
                trashed
            }],
        ),
    ];
    for (name, todos, tasks) in scenarios {
        converges(name, todos, tasks)?;
    }
    Ok(())
}

/// `Snoozed` is not done: an unpaired snoozed to-do is created, a pending pair stays, and a completed one reopens.
/// Mutations: snoozed read as completed.
#[test]
fn snoozed_counts_as_pending() -> erris::Result<()> {
    let tz = zone()?;
    let created = plan(&[todo("T1", TodoStatus::Snoozed, None)], &[], &ctx(&tz));
    let fields = &be::some!(created.create.first())?.fields;
    be::eq!(*fields, memory("pending -"))?;

    let stays = plan(&[todo("T1", TodoStatus::Snoozed, None)], &[task("k1", "T1", Some("pending -"))], &ctx(&tz));
    be::eq!(stays, empty())?;

    let mut done = task("k1", "T1", Some("completed -"));
    done.completed_at = Some(5);
    let reopened = plan(&[todo("T1", TodoStatus::Snoozed, None)], &[done], &ctx(&tz));
    let patch = TaskPatch { completed_at: Some(None), due: None, fields: memory("pending -") };
    be::eq!(reopened, only_pairs(vec![pair(None, Some(patch))]))?;
    Ok(())
}

/// A task due that does not read (an unknown zone, a malformed date or time) says nothing: neither side's due
/// moves. Mutations: an unreadable due read as no due (Slack's due cleared), or the task due rewritten.
#[test]
fn an_unreadable_task_due_changes_nothing() -> erris::Result<()> {
    let tz = zone()?;
    let at = secs("2026-12-12T08:30:00Z")?;
    let unreadable = [
        due("2026-12-12", Some("09:30"), Some("Mars/Olympus_Mons")),
        due("12/12/2026", Some("09:30"), Some(ZONE)),
        due("2026-12-12", Some("9h30"), Some(ZONE)),
        due("2026-12-12", Some("09:30:15"), Some(ZONE)),
        due("2026-13-40", None, None),
    ];
    for bad in unreadable {
        let mut paired = task("k1", "T1", Some(&format!("pending {at}")));
        paired.due = Some(bad.clone());
        let got = plan(&[todo("T1", TodoStatus::Pending, Some(at))], &[paired], &ctx(&tz));
        be::eq!(got, empty(), "due {bad:?}")?;
    }
    Ok(())
}
