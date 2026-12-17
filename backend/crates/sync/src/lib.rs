//! The reconciliation of one pass: pure, no network, no clock of its own.
//!
//! A to-do and a task are a pair when the task's origin names the to-do. Slack keeps no modification time, so
//! what Slack said on the last pass (its [`Memory`]) tells which side changed. The caller keeps that memory: it
//! hands it in through [`Context::memory`] and stores what the plan says to remember once the changes it belongs
//! to went through. When both sides changed the same attribute, Slack wins. On doubt (a second task for one to-do,
//! a to-do missing from Slack's list that nothing shows to be gone, a due that cannot be read) the pass changes
//! nothing and reports a [`Skip`] or leaves the attribute as it is: it never deletes a task and never completes a
//! to-do it is unsure about.
//!
//! A to-do is gone from Slack beyond doubt in one case only: the caller remembers its pair with the to-do open
//! ([`Context::paired`], [`Context::memory`]) and a list Slack gave whole ([`Context::unread_todos`]) no longer has
//! it. Slack sends no word when a person removes a to-do, and one the service itself saw cannot vanish unless its
//! owner removed it, so its task is completed, once ([`plan`]). A task that only names a to-do by its origin, with
//! no such memory (after a reconnect, say), stays a `TodoGone` skip.
//!
//! A task can also be made from a message before the message is a to-do: [`task_for_message`] makes it and
//! [`task_of_message`] finds the one that already stands for a message, so a second request makes no second task.
//! Such a task names the message by [`message_key`], its channel and timestamp, since Slack's to-do ids are opaque
//! and the to-do does not exist yet; a to-do saved from that message later pairs with it by the same key.
//!
//! [`push`] is the cheap half of a pass: what a person changed on their tasks goes to Slack without listing Slack's
//! to-dos. It cannot see what changed in Slack meanwhile, so it never touches a task; the next full [`plan`] does,
//! and Slack still wins there.
//!
//! [`rewords`] is what a re-import asks for: the open tasks of the pairs [`plan`] finds, worded again exactly as a new
//! task of their to-do would be, and moved to the Inbox. The task stays, with its comments and history: a task in the
//! Trash is never made again, so deleting and recreating is no way to reword one.

use jiff::tz::TimeZone;
use jiff::{Timestamp, civil};
use model::{Due, NewTask, Origin, Rewrite, SlackTodo, Task, TaskPatch, TodoSource, TodoStatus, TodoUpdate};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

#[cfg(test)]
mod lib_tests;
mod template;
#[cfg(test)]
mod template_tests;
mod text;

use template::Values;
pub use template::{Template, TemplateError};
pub use text::mentioned_users;

/// The origin `kind` and `provider` of a task this service created.
const ORIGIN_KIND: &str = "import";
const ORIGIN_PROVIDER: &str = "slack";
/// The origin `kind` of a task whose origin opens its message in the Slack app.
const LINK_KIND: &str = "url";
/// The start of an address that opens a message in the Slack app, up to its query.
const APP_ADDRESS: &str = "slack://channel?";
/// The title of a task whose to-do has none.
const UNTITLED: &str = "Slack to-do";
/// The text of the link that opens a saved message in Slack.
const OPEN_IN_SLACK: &str = "Open in Slack";
/// The source of a message Slack told nothing about.
static NO_SOURCE: Source = Source { author: None, channel: None };

/// What Slack said about a to-do on the last pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Memory {
    pub done: bool,
    /// Unix seconds floored to the minute.
    pub due: Option<i64>,
}

/// What a pass needs besides the two lists.
pub struct Context<'a> {
    /// The zone a Slack due time is written in on a task, and a task's date-only due is read in.
    pub tz: &'a TimeZone,
    /// Its IANA name, written into a task's `due.tz`.
    pub tz_name: &'a str,
    /// The wall time a date-only task due stands for in Slack.
    pub default_time: civil::Time,
    /// Unix milliseconds, for `completed_at`.
    pub now_ms: i64,
    /// Slack user ids to the names shown for them; a mention of an id that is not here stays the id.
    pub names: &'a BTreeMap<String, String>,
    /// The memory of this person's to-dos, by Slack to-do id. A to-do that is not here takes `done` from the memory
    /// of a gone to-do of its task (`paired`); with none, and for the due always, its pair is merged, so that neither
    /// side's work is undone (see [`plan`]).
    pub memory: &'a BTreeMap<String, Memory>,
    /// The Slack workspace of the person, for links into the Slack app.
    pub team_id: &'a str,
    /// What Slack told about each message beyond its text, by [`message_key`]; a message that is not here has
    /// [`Source::default`].
    pub sources: &'a BTreeMap<String, Source>,
    /// Whether OpenTodo opens this person's links into the Slack app; otherwise a task links to the message's web
    /// address.
    pub app_links: bool,
    /// How the person's tasks of messages are worded.
    pub template: &'a Template,
    /// The task each remembered to-do is paired with, by Slack to-do id: the keys of `memory`.
    pub paired: &'a BTreeMap<String, String>,
    /// Slack listed a to-do the caller could not read: it is missing from the list without being gone, so a pass
    /// that saw one completes no task for a to-do it does not find.
    pub unread_todos: bool,
}

/// What Slack told about the message a task is made from, beyond its text. A `None` is a part Slack did not give;
/// the task is made without it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Source {
    /// The author's name as people see it.
    pub author: Option<String>,
    /// The conversation with its sign: `#general` for a channel, `@Ann` for a direct conversation.
    pub channel: Option<String>,
}

/// What the text of a task needs besides the message itself.
#[derive(Debug, Clone, Copy)]
pub struct Wording<'a> {
    pub team_id: &'a str,
    pub names: &'a BTreeMap<String, String>,
    /// The zone the message's time is written in.
    pub tz: &'a TimeZone,
    pub app_links: bool,
    /// How the task of a message is worded; a to-do typed by hand is worded without it.
    pub template: &'a Template,
}

/// The changes of one pass and what it left alone on doubt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub create: Vec<Creation>,
    /// What the pairs of the listed to-dos need, then what the pairs whose to-do is gone from Slack need
    /// ([`PairChange::gone`]): their task completed, or only their memory brought to done.
    pub pairs: Vec<PairChange>,
    pub skipped: Vec<Skip>,
}

/// A task to make and what to remember once it is made, under the id OpenTodo gives it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Creation {
    pub todo_id: String,
    pub task: NewTask,
    pub remember: Memory,
}

impl Plan {
    /// Nothing to send to either side; skips may still be there.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.create.is_empty() && self.pairs.is_empty()
    }
}

/// What one pair needs. The caller sends `slack` first, sends `task` only when that succeeded (or was `None`), and
/// stores `remember` only when both went through: were the memory to hold a change Slack then refused, the next pass
/// would read Slack's old state as a change made there and undo the task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairChange {
    pub todo_id: String,
    pub task_id: String,
    pub slack: Option<TodoUpdate>,
    pub task: Option<TaskPatch>,
    /// What to remember once `slack` and `task` (those that are `Some`) were sent. `None`: the memory is already
    /// right.
    pub remember: Option<Memory>,
    /// What the task still needs when Slack refused `slack`: the changes Slack itself made. Without it one update
    /// Slack keeps refusing (a due in the past, say) would hold back everything Slack changes on that to-do. `None`
    /// when `slack` is `None` or nothing came from Slack.
    pub task_if_refused: Option<TaskPatch>,
    /// What to remember when Slack refused `slack` and `task_if_refused`, if any, went through: the memory of Slack's
    /// own changes only. `None` with `slack: None`, or when the memory is already right.
    pub remember_if_refused: Option<Memory>,
    /// The to-do of this pair is no longer in Slack's list; `slack` is then always `None`.
    pub gone: bool,
    /// The to-do whose pair this one takes over: the pair of the same task whose memory decided `done` because this
    /// to-do had none of its own and that one is gone from Slack's list. The caller forgets that pair when it stores
    /// `remember` or `remember_if_refused`. `None` for any other change.
    pub replaces: Option<String>,
}

/// A to-do or task the pass left alone, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skip {
    pub todo_id: Option<String>,
    pub task_id: Option<String>,
    pub reason: SkipReason,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkipReason {
    /// A second live task claims the same to-do.
    DuplicateTask,
    /// OpenTodo changed something Slack does not let this to-do take (a Salesforce task).
    ReadOnlySource,
    /// The to-do of an open task is no longer in Slack's list, and nothing lets the pass complete the task for it:
    /// no pair remembered with the to-do open, or a list with a to-do that could not be read.
    TodoGone,
    /// The task is in the Trash and its to-do was completed for that already; the to-do is pending again, which
    /// only its owner can have done.
    ReopenedAfterTrash,
    /// The task is in the Trash, its to-do is pending and nothing is remembered of the pair: it cannot be told
    /// whether the to-do was reopened on purpose.
    TrashedWithoutMemory,
}

/// The origin id of a task made from a Slack message: `message:<channel_id>:<message_ts>`. A message is known by
/// its channel and timestamp before it is a to-do and after; the to-do's own id is opaque and comes later.
#[must_use]
pub fn message_key(channel_id: &str, message_ts: &str) -> String {
    format!("message:{channel_id}:{message_ts}")
}

/// Plans one pass over the user's to-dos and every task of theirs, tombstones included. The result is
/// deterministic: creates, pairs and skips follow the order of `todos`, then the pairs and skips of tasks whose to-do
/// is gone follow by task id (a task's pairs by to-do id). Applying the plan to both sides and planning again gives
/// an empty plan.
///
/// A task belongs to a to-do when its origin names the to-do's id or, for a to-do of a message, the message's
/// [`message_key`]; a new task for a message to-do is made under that key, so asking for the message again finds it.
///
/// A live pair whose to-do has no memory of its own takes `done` from the memory of a pair of its task whose to-do is
/// gone from the list, the first by to-do id: a message saved to Later again is a to-do with a new id, and the old
/// pair says whether the service last knew the task done. The due is merged as without memory, since the lent one is
/// another to-do's. The pair change remembers the new to-do and [`PairChange::replaces`] the old pair. Two to-dos
/// the list holds for one task never lend to each other.
///
/// A live pair with no memory at all (a task made from a message, a reconnect) cannot tell which side changed, and
/// full passes are rare, so taking either side as the truth would undo work done on the other. It is merged attribute
/// by attribute instead: done on either side makes both done; a due only one side has goes to the other; two
/// different dues take Slack's; a task due that cannot be read is left alone. A to-do Slack does not let change (a
/// Salesforce task) is a `ReadOnlySource` skip, and its memory records Slack's own state.
///
/// A task of this service whose origin names no listed to-do, one in the Trash included, is judged by its remembered
/// pairs: the entries of `ctx.paired` for this task whose to-do is not listed and has a memory. A pair remembered
/// open, with no to-do of the list left unread and no pair of the task remembered done, is a [`PairChange`] with
/// `gone`: it completes an open task, by the first such pair alone (the others wait for a pass that finds the task
/// completed), and remembers the to-do as done, its due kept; for a task already completed or in the Trash it only
/// remembers, so [`push`] stops sending that to-do updates Slack refuses. An open task nothing completes is a
/// `TodoGone` skip under its origin's key: no remembered pair, any pair of the task remembered done, listed or not
/// (the person reopened a task this rule completed; it is never completed a second time, not even by a stale pair
/// left open), or an unread to-do in the list. Any other task is left out.
#[must_use]
pub fn plan(todos: &[SlackTodo], tasks: &[Task], ctx: &Context<'_>) -> Plan {
    let mut out = Plan { create: Vec::new(), pairs: Vec::new(), skipped: Vec::new() };
    let Matched { todos: found, gone } = matched(todos, tasks);
    let listed: BTreeSet<&str> = todos.iter().map(|todo| todo.id.as_str()).collect();
    for (todo, found) in found {
        match found {
            Found::Live { pair, others } => {
                for other in others {
                    out.skipped.push(skip(Some(&todo.id), Some(&other.id), SkipReason::DuplicateTask));
                }
                reconcile(todo, pair, &listed, ctx, &mut out);
            }
            Found::Trashed(task) => in_trash(todo, task, ctx, &mut out),
            Found::Nothing => create(todo, ctx, &mut out),
        }
    }
    for task in gone {
        todo_gone(task, &listed, ctx, &mut out);
    }
    out
}

/// A task whose to-do Slack no longer lists (see [`plan`]). A pair remembered open against a list read whole says
/// the owner removed the to-do, so the task is completed and the pair remembered done. The rule heals itself: were
/// the to-do only missed by one listing, the next pass finds it open against a memory that says done, reads that as
/// reopened in Slack, and reopens the task through [`reconcile`].
///
/// An open task any pair of which, listed or not, is remembered done is never completed by this rule: the rule
/// completed it already, or the person did and reopened it, and a stale pair left open must not complete it again.
///
/// An open task is completed by its first gone pair alone, and its other gone pairs get nothing in that pass: were
/// they remembered done and the completion failed, they would hold the task done while it stays open. A pass that
/// finds the task completed or in the Trash brings every gone pair still remembered open to done, memory only, so
/// [`push`] stops sending them updates Slack refuses.
fn todo_gone(task: &Task, listed: &BTreeSet<&str>, ctx: &Context<'_>, out: &mut Plan) {
    let open = task.completed_at.is_none() && task.deleted_at.is_none();
    let mut completed = false;
    let pairs: Vec<&String> =
        ctx.paired.iter().filter(|(_, task_id)| **task_id == task.id).map(|(todo_id, _)| todo_id).collect();
    let remembered_done = pairs.iter().any(|todo_id| ctx.memory.get(*todo_id).is_some_and(|m| m.done));
    let judged: &[&String] = if remembered_done && open { &[] } else { &pairs };
    for &todo_id in judged {
        if listed.contains(todo_id.as_str()) {
            continue;
        }
        let Some(remembered) = ctx.memory.get(todo_id).copied() else { continue };
        // Remembered done, the to-do's end was already told; with a to-do left unread, this one may be that to-do,
        // still in Slack.
        if remembered.done || ctx.unread_todos {
            continue;
        }
        let patch = open.then(|| TaskPatch { completed_at: Some(Some(ctx.now_ms)), ..TaskPatch::default() });
        out.pairs.push(PairChange {
            todo_id: todo_id.clone(),
            task_id: task.id.clone(),
            slack: None,
            task: patch,
            remember: Some(Memory { done: true, due: remembered.due }),
            task_if_refused: None,
            remember_if_refused: None,
            gone: true,
            replaces: None,
        });
        if open {
            completed = true;
            break;
        }
    }
    if open && !completed {
        let todo_id = slack_origin(task).and_then(origin_key);
        out.skipped.push(skip(todo_id.as_deref(), Some(&task.id), SkipReason::TodoGone));
    }
}

/// What a re-import does to one pair, if anything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reword {
    pub todo_id: String,
    pub task_id: String,
    pub rewrite: Rewrite,
}

/// The pairs a re-import looks at: every to-do with a live (not in the Trash), not completed task of this service, in
/// the order of `todos`, the task found exactly as [`plan`] finds a to-do's pair. Completed tasks, tasks in the Trash,
/// the duplicates of a pair and tasks whose to-do Slack no longer lists are never among them.
#[must_use]
pub fn open_pairs<'a>(todos: &'a [SlackTodo], tasks: &'a [Task]) -> Vec<(&'a SlackTodo, &'a Task)> {
    matched(todos, tasks)
        .todos
        .into_iter()
        .filter_map(|(todo, found)| {
            match found {
                Found::Live { pair, .. } if pair.completed_at.is_none() => Some((todo, pair)),
                _ => None,
            }
        })
        .collect()
}

/// The rewrites a re-import asks for: for every pair of [`open_pairs`], the task's title and description as a new
/// task of that to-do would be worded today (`ctx.template`, `ctx.sources`, `ctx.app_links`, the names), when the task
/// differs from that in title, description or by being outside the Inbox. A task that already reads so and is in the
/// Inbox is left out. Decides nothing about dues, completion or memory; reads only the wording parts of `ctx`.
///
/// The origin is brought to the one a new task would carry only when both name the same key, so the pair is found
/// again; a task whose origin names the to-do's opaque id keeps it. An origin without an address is never written:
/// Slack may give no permalink this time, and the task would lose the one it has.
#[must_use]
pub fn rewords(todos: &[SlackTodo], tasks: &[Task], ctx: &Context<'_>) -> Vec<Reword> {
    let mut out = Vec::new();
    for (todo, task) in open_pairs(todos, tasks) {
        let (title, description) = todo_words(todo, ctx);
        let wanted = todo_origin(todo, ctx);
        let same_key = task.origin.as_ref().and_then(origin_key) == origin_key(&wanted);
        let brings = same_key && wanted.url.is_some() && task.origin.as_ref() != Some(&wanted);
        let origin = brings.then_some(wanted);
        let right =
            task.title == title && task.description == description && task.project_id.is_none() && origin.is_none();
        if !right {
            let rewrite = Rewrite { title, description, origin };
            out.push(Reword { todo_id: todo.id.clone(), task_id: task.id.clone(), rewrite });
        }
    }
    out
}

/// What the tasks hold for each to-do, and the tasks whose to-do is gone.
struct Matched<'a> {
    /// Each to-do once, in the order of the list, with what it found.
    todos: Vec<(&'a SlackTodo, Found<'a>)>,
    /// Tasks of this service whose origin names no listed to-do, those in the Trash included, by task id.
    gone: Vec<&'a Task>,
}

/// The tasks of this service that claim one to-do.
enum Found<'a> {
    /// The oldest live task is the pair; the others claim the same to-do.
    Live {
        pair: &'a Task,
        others: Vec<&'a Task>,
    },
    /// No live task; the oldest of those in the Trash.
    Trashed(&'a Task),
    Nothing,
}

/// The one matching of to-dos and tasks, shared by [`plan`] and the re-import. A task belongs to a to-do when the
/// key its origin names ([`origin_key`]: its id, or the message its app address opens) is the to-do's id or, for a
/// to-do of a message, the message's [`message_key`].
fn matched<'a>(todos: &'a [SlackTodo], tasks: &'a [Task]) -> Matched<'a> {
    let keys: Vec<(&SlackTodo, Option<String>)> = todos.iter().map(|todo| (todo, todo_message_key(todo))).collect();
    let mut known: BTreeSet<&str> = BTreeSet::new();
    for (todo, key) in &keys {
        known.insert(todo.id.as_str());
        if let Some(key) = key {
            known.insert(key.as_str());
        }
    }
    let mut candidates: BTreeMap<String, Vec<&Task>> = BTreeMap::new();
    let mut orphans: Vec<&Task> = Vec::new();
    for task in tasks {
        let Some(origin) = slack_origin(task) else { continue };
        match origin_key(origin) {
            Some(key) if known.contains(key.as_str()) => candidates.entry(key).or_default().push(task),
            _ => orphans.push(task),
        }
    }

    let mut out = Vec::new();
    // Slack may repeat a to-do when its list shifts between two pages; the second sight would make a second task.
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    for (todo, key) in &keys {
        let todo = *todo;
        let first_sight = seen.insert(todo.id.as_str());
        if !first_sight {
            continue;
        }
        let by_key = key.as_deref().filter(|key| *key != todo.id).and_then(|key| candidates.get(key));
        let found: Vec<&Task> = candidates.get(todo.id.as_str()).into_iter().chain(by_key).flatten().copied().collect();
        let mut live: Vec<&Task> = found.iter().copied().filter(|task| task.deleted_at.is_none()).collect();
        live.sort_by(|a, b| oldest_first(a, b));
        let found = match live.split_first() {
            Some((pair, others)) => Found::Live { pair, others: others.to_vec() },
            None => {
                let trashed = found.iter().copied().min_by(|a, b| oldest_first(a, b));
                trashed.map_or(Found::Nothing, Found::Trashed)
            }
        };
        out.push((todo, found));
    }

    orphans.sort_by(|a, b| a.id.cmp(&b.id));
    Matched { todos: out, gone: orphans }
}

/// The origin of a task this service created, whatever its to-do id: an import or a link into the Slack app.
fn slack_origin(task: &Task) -> Option<&Origin> {
    task.origin.as_ref().filter(|origin| {
        (origin.kind == ORIGIN_KIND || origin.kind == LINK_KIND) && origin.provider.as_deref() == Some(ORIGIN_PROVIDER)
    })
}

/// The to-do id or [`message_key`] an origin names: its id when it has one, else the message its app address opens.
/// `None` when it names neither.
fn origin_key(origin: &Origin) -> Option<String> {
    match (&origin.id, origin.kind.as_str()) {
        (Some(id), _) => Some(id.clone()),
        (None, LINK_KIND) => {
            let (channel, ts) = address_message(origin.url.as_deref()?)?;
            Some(message_key(&channel, &ts))
        }
        (None, _) => None,
    }
}

/// The older task first; the id settles a tie.
fn oldest_first(a: &Task, b: &Task) -> Ordering {
    (a.created_at, &a.id).cmp(&(b.created_at, &b.id))
}

fn skip(todo_id: Option<&str>, task_id: Option<&str>, reason: SkipReason) -> Skip {
    Skip { todo_id: todo_id.map(str::to_owned), task_id: task_id.map(str::to_owned), reason }
}

/// A to-do with no task at all: a pending one gets its task, a completed one is history and stays out.
fn create(todo: &SlackTodo, ctx: &Context<'_>, out: &mut Plan) {
    if slack_done(todo) {
        return;
    }
    let s_due = slack_due(todo);
    let (title, description) = todo_words(todo, ctx);
    // A due jiff cannot hold is left off the task; the memory keeps Slack's value, so later passes leave the due
    // alone instead of clearing it in Slack.
    let due = s_due.and_then(|secs| to_task(secs, ctx));
    out.create.push(Creation {
        todo_id: todo.id.clone(),
        task: NewTask { title, description, due, origin: todo_origin(todo, ctx) },
        remember: Memory { done: false, due: s_due },
    });
}

/// A Slack message a person asked to turn into a task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedMessage {
    pub channel_id: String,
    pub message_ts: String,
    /// Slack's raw text of the message, markup included.
    pub text: String,
    /// Its web address, when Slack gave one.
    pub permalink: Option<String>,
    pub source: Source,
}

/// The task for a message, made the way [`plan`] makes one for a to-do of that message: the same title, description
/// and origin (one that names the message's [`message_key`]), and no due (a message has none). A to-do saved from the
/// message later pairs with this task instead of making a second one.
#[must_use]
pub fn task_for_message(message: &SavedMessage, wording: &Wording<'_>) -> NewTask {
    let linked = message_of(Some(&message.channel_id), Some(&message.message_ts));
    let (title, description) = words(&message.text, linked, message.permalink.as_deref(), &message.source, wording);
    let key = message_key(&message.channel_id, &message.message_ts);
    let origin = new_origin(key, linked, message.permalink.as_deref(), wording.team_id, wording.app_links);
    NewTask { title, description, due: None, origin }
}

/// The live task that already stands for a message, if any: one of this service's tasks whose origin names the
/// message's [`message_key`] ([`origin_key`]), or whose origin address is `permalink` (a task made from a to-do of the
/// message before the key existed carries the to-do's opaque id but the same address). Of several, the oldest. A task
/// in the Trash never counts.
#[must_use]
pub fn task_of_message<'a>(
    tasks: &'a [Task],
    channel_id: &str,
    message_ts: &str,
    permalink: Option<&str>,
) -> Option<&'a Task> {
    let key = message_key(channel_id, message_ts);
    tasks
        .iter()
        .filter(|task| task.deleted_at.is_none())
        .filter(|task| {
            slack_origin(task).is_some_and(|origin| {
                origin_key(origin).as_deref() == Some(key.as_str())
                    || (origin.kind == ORIGIN_KIND && permalink.is_some_and(|url| origin.url.as_deref() == Some(url)))
            })
        })
        .min_by(|a, b| oldest_first(a, b))
}

/// A pair as the store remembers it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paired {
    pub todo_id: String,
    pub task_id: String,
    pub memory: Memory,
}

/// What to send to Slack for the tasks a person changed in OpenTodo since the memory was written, without reading
/// Slack. For each remembered pair whose task is in `tasks`: a live task whose done state or due (as Slack would
/// store it, read in `ctx`) differs from the memory sends that to Slack (`0` clears the due); a task in the Trash
/// completes a to-do remembered as pending, once, as in [`plan`]; anything else sends nothing. A pair whose task is
/// not in `tasks`, and a due that cannot be read, are left alone.
///
/// The result holds only pairs with something to send, in the order of `pairs`, each with the memory to keep once
/// Slack took it and no task change: Slack was not read, so a change made there since the memory was written is not
/// seen here. It waits for the next full [`plan`], where Slack wins as always. Only `tz` and `default_time` of
/// `ctx` are read.
#[must_use]
pub fn push(tasks: &[Task], pairs: &[Paired], ctx: &Context<'_>) -> Vec<PairChange> {
    let mut out = Vec::new();
    for paired in pairs {
        let Some(task) = tasks.iter().find(|task| task.id == paired.task_id) else { continue };
        let m = paired.memory;
        let mut update = TodoUpdate::default();
        let remember = if task.deleted_at.is_some() {
            if !m.done {
                update.status = Some(TodoStatus::Completed);
            }
            // The due stays as remembered, as in the Trash rule of a full pass.
            Memory { done: true, due: m.due }
        } else {
            let o_done = task.completed_at.is_some();
            if o_done != m.done {
                update.status = Some(if o_done { TodoStatus::Completed } else { TodoStatus::Pending });
            }
            let due = match task_due(task, ctx) {
                Ok(due) if due != m.due => {
                    update.date_due = Some(due.unwrap_or(0));
                    due
                }
                _ => m.due,
            };
            Memory { done: o_done, due }
        };
        if update != TodoUpdate::default() {
            out.push(PairChange {
                todo_id: paired.todo_id.clone(),
                task_id: paired.task_id.clone(),
                slack: Some(update),
                task: None,
                remember: Some(remember),
                task_if_refused: None,
                remember_if_refused: None,
                gone: false,
                replaces: None,
            });
        }
    }
    out
}

/// The origin of a new task under `key`. A task of a message, for a person whose OpenTodo opens links into the Slack
/// app, gets the address that opens the message there and no id: OpenTodo would show an id as the origin's label, and
/// the address names the message anyway ([`origin_key`]). Any other gets an import origin with `key` as its id and the
/// message's web address.
fn new_origin(
    key: String,
    message: Option<(&str, &str)>,
    permalink: Option<&str>,
    team_id: &str,
    app_links: bool,
) -> Origin {
    let provider = Some(ORIGIN_PROVIDER.to_owned());
    match message {
        Some((channel, ts)) if app_links => {
            Origin { kind: LINK_KIND.to_owned(), provider, id: None, url: Some(app_address(team_id, channel, ts)) }
        }
        _ => Origin { kind: ORIGIN_KIND.to_owned(), provider, id: Some(key), url: permalink.map(str::to_owned) },
    }
}

/// The origin a new task of `todo` carries, as [`create`] makes it and [`rewords`] brings a re-imported one to: under
/// the message's [`message_key`] for a to-do of a message, else under the to-do's id.
fn todo_origin(todo: &SlackTodo, ctx: &Context<'_>) -> Origin {
    let message = message_of(todo.channel_id.as_deref(), todo.message_ts.as_deref());
    let key = message.map_or_else(|| todo.id.clone(), |(channel, ts)| message_key(channel, ts));
    new_origin(key, message, todo.permalink.as_deref(), ctx.team_id, ctx.app_links)
}

/// The channel and timestamp of a message, when both are there.
fn message_of<'a>(channel_id: Option<&'a str>, message_ts: Option<&'a str>) -> Option<(&'a str, &'a str)> {
    let channel = channel_id.filter(|id| !id.is_empty())?;
    let message = message_ts.filter(|ts| !ts.is_empty())?;
    Some((channel, message))
}

/// The [`message_key`] of a to-do of a message, when it names its channel and timestamp.
fn todo_message_key(todo: &SlackTodo) -> Option<String> {
    message_of(todo.channel_id.as_deref(), todo.message_ts.as_deref()).map(|(channel, ts)| message_key(channel, ts))
}

/// The title and description of the task of `todo`, as [`create`] words a new one and [`rewords`] a re-imported one:
/// a to-do of a message by the template, with the source `ctx.sources` holds for its message.
fn todo_words(todo: &SlackTodo, ctx: &Context<'_>) -> (String, Option<String>) {
    let message = message_of(todo.channel_id.as_deref(), todo.message_ts.as_deref());
    let source = message.and_then(|(channel, ts)| ctx.sources.get(&message_key(channel, ts))).unwrap_or(&NO_SOURCE);
    let wording = Wording {
        team_id: ctx.team_id,
        names: ctx.names,
        tz: ctx.tz,
        app_links: ctx.app_links,
        template: ctx.template,
    };
    words(&todo.title, message, todo.permalink.as_deref(), source, &wording)
}

/// A task's title and description from Slack's raw text. The short text is the cleaned first line (`Slack to-do`
/// when there is no text).
///
/// For a to-do typed by hand (`message` is `None`) the title is the short text and the description the full text
/// when the title does not say it all. A message is worded by the template of `wording`.
fn words(
    raw: &str,
    message: Option<(&str, &str)>,
    permalink: Option<&str>,
    source: &Source,
    wording: &Wording<'_>,
) -> (String, Option<String>) {
    let cleaned = text::title_and_text(raw, wording.names);
    let short = cleaned.as_ref().map_or(UNTITLED, |(title, _)| title.as_str());
    let full = cleaned.as_ref().map(|(_, text)| text.as_str());
    let Some((channel_id, message_ts)) = message else {
        let description = full.filter(|text| *text != short).map(str::to_owned);
        return (short.to_owned(), description);
    };
    let date = message_date(message_ts, wording.tz);
    let (channel, author) = (present(source.channel.as_deref()), present(source.author.as_deref()));
    let link = if wording.app_links {
        Some(app_link(wording.team_id, channel_id, message_ts))
    } else {
        permalink.map(web_link)
    };
    wording.template.render(&Values {
        date: date.as_deref(),
        channel: channel.as_deref(),
        author: author.as_deref(),
        short_text: short,
        text: full,
        link: link.as_deref(),
    })
}

/// A part of a message's source that says something, on one line: a bot posts under any name it likes, and a line
/// break in it would split the header.
fn present(part: Option<&str>) -> Option<String> {
    let line = part?.split_whitespace().collect::<Vec<&str>>().join(" ");
    (!line.is_empty()).then_some(line)
}

/// The day a message was written, as `YYYY.MM.DD` in `tz`; `None` when its timestamp does not read.
fn message_date(message_ts: &str, tz: &TimeZone) -> Option<String> {
    let seconds = message_ts.split_once('.').map_or(message_ts, |(seconds, _)| seconds);
    let at = Timestamp::from_second(seconds.parse().ok()?).ok()?;
    let wall = tz.to_datetime(at);
    Some(format!("{:04}.{:02}.{:02}", wall.year(), wall.month(), wall.day()))
}

/// The Markdown link that opens a message in the Slack app. The https permalink opens a browser first; this one
/// goes straight to the app.
fn app_link(team_id: &str, channel_id: &str, message_ts: &str) -> String {
    format!("[{OPEN_IN_SLACK}]({})", app_address(team_id, channel_id, message_ts))
}

/// The address that opens a message in the Slack app.
fn app_address(team_id: &str, channel_id: &str, message_ts: &str) -> String {
    let (team, channel, message) = (encode(team_id), encode(channel_id), encode(message_ts));
    format!("{APP_ADDRESS}team={team}&id={channel}&message={message}")
}

/// The channel id and message timestamp of an address [`app_address`] wrote; `None` for any other address, a member
/// missing or empty, or a broken escape.
fn address_message(address: &str) -> Option<(String, String)> {
    let query = address.strip_prefix(APP_ADDRESS)?;
    let members: Vec<&str> = query.split('&').collect();
    let [team, channel, message] = members.as_slice() else { return None };
    decode(team.strip_prefix("team=")?)?;
    let channel = decode(channel.strip_prefix("id=")?)?;
    let message = decode(message.strip_prefix("message=")?)?;
    Some((channel, message))
}

/// The value [`encode`] wrote; `None` when it is empty, an escape is broken or the bytes are not UTF-8.
fn decode(value: &str) -> Option<String> {
    let mut out = Vec::with_capacity(value.len());
    let mut bytes = value.bytes();
    while let Some(byte) = bytes.next() {
        if byte == b'%' {
            let high = hex_digit(bytes.next()?)?;
            let low = hex_digit(bytes.next()?)?;
            out.push(high * 16 + low);
        } else {
            out.push(byte);
        }
    }
    let text = String::from_utf8(out).ok()?;
    (!text.is_empty()).then_some(text)
}

/// The value of one hexadecimal digit.
fn hex_digit(byte: u8) -> Option<u8> {
    let digit = char::from(byte).to_digit(16)?;
    u8::try_from(digit).ok()
}

/// The Markdown link to a message's web address. The characters that could end the link's target or the link itself
/// are percent-encoded.
fn web_link(permalink: &str) -> String {
    let mut target = String::with_capacity(permalink.len());
    for ch in permalink.chars() {
        match ch {
            '(' => target.push_str("%28"),
            ')' => target.push_str("%29"),
            ' ' => target.push_str("%20"),
            '<' => target.push_str("%3C"),
            '>' => target.push_str("%3E"),
            _ => target.push(ch),
        }
    }
    format!("[{OPEN_IN_SLACK}]({target})")
}

/// `value` percent-encoded for a query: the unreserved characters of RFC 3986 pass, every other byte is `%XX`.
fn encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// A to-do whose task is in the Trash: the user threw the task away, so the to-do is completed, once. The memory
/// then holds it as completed, so a to-do its owner reopens in Slack is not completed again on every pass, and a
/// task taken back out of the Trash reads as reopened in OpenTodo. The task is never recreated.
fn in_trash(todo: &SlackTodo, task: &Task, ctx: &Context<'_>, out: &mut Plan) {
    if slack_done(todo) {
        return;
    }
    // Without memory nothing tells a to-do the Trash never completed from one its owner reopened afterwards: after
    // a reconnect or an upgrade both look like this, and completing the second would undo what the person did.
    let Some(remembered) = ctx.memory.get(&todo.id).copied() else {
        out.skipped.push(skip(Some(&todo.id), Some(&task.id), SkipReason::TrashedWithoutMemory));
        return;
    };
    if remembered.done {
        out.skipped.push(skip(Some(&todo.id), Some(&task.id), SkipReason::ReopenedAfterTrash));
        return;
    }
    if !editable(todo) {
        out.skipped.push(skip(Some(&todo.id), Some(&task.id), SkipReason::ReadOnlySource));
        return;
    }
    // The due stays as remembered: a due either side moved and the other has not seen yet is then still told apart
    // when the task comes back out of the Trash.
    let memory = Memory { done: true, due: remembered.due };
    out.pairs.push(PairChange {
        todo_id: todo.id.clone(),
        task_id: task.id.clone(),
        slack: Some(TodoUpdate { status: Some(TodoStatus::Completed), date_due: None }),
        task: None,
        remember: Some(memory),
        task_if_refused: None,
        remember_if_refused: None,
        gone: false,
        replaces: None,
    });
}

/// One live pair: rules for a missing memory and a remembered state. `listed` holds the ids of the to-dos Slack
/// listed, which never lend a memory ([`lender`]).
fn reconcile(todo: &SlackTodo, task: &Task, listed: &BTreeSet<&str>, ctx: &Context<'_>, out: &mut Plan) {
    let s_done = slack_done(todo);
    let s_due = slack_due(todo);
    // `None`: Slack's due is beyond what a task can hold, so the due is left as it is on both sides.
    let s_task_due: Option<Option<Due>> = match s_due {
        None => Some(None),
        Some(secs) => to_task(secs, ctx).map(Some),
    };
    let o_done = task.completed_at.is_some();
    let o_due = task_due(task, ctx);
    // Whether anything is to be remembered is told against the to-do's own memory, so a to-do judged by a lent one
    // gets one of its own.
    let own = ctx.memory.get(&todo.id).copied();
    let lent = if own.is_none() { lender(todo, task, listed, ctx) } else { None };
    // With a to-do of the list left unread, the lender may be that to-do, still in Slack: neither its memory nor the
    // merge without one can be trusted, so this to-do waits for a list read whole.
    if lent.is_some() && ctx.unread_todos {
        return;
    }
    let done_memory = own.or(lent.map(|(_, memory)| memory));

    let mut patch = TaskPatch::default();
    let mut update = TodoUpdate::default();
    let mut read_only = false;

    let done = match done_memory {
        // Nothing tells which side changed since the pair was made, so neither side's work is undone: a done on
        // either side makes both done.
        None => {
            if s_done == o_done {
                s_done
            } else if s_done {
                patch.completed_at = Some(Some(ctx.now_ms));
                true
            } else if editable(todo) {
                update.status = Some(TodoStatus::Completed);
                true
            } else {
                read_only = true;
                s_done
            }
        }
        Some(m) => {
            if s_done != m.done {
                if s_done != o_done {
                    patch.completed_at = Some(s_done.then_some(ctx.now_ms));
                }
                s_done
            } else if o_done != m.done {
                if editable(todo) {
                    let status = if o_done { TodoStatus::Completed } else { TodoStatus::Pending };
                    update.status = Some(status);
                    o_done
                } else {
                    read_only = true;
                    m.done
                }
            } else {
                m.done
            }
        }
    };

    // The due goes by the to-do's own memory only: a lent due is another to-do's, and read against this one it would
    // take a due the new to-do never had for one Slack cleared. The second value is the due as Slack's own changes
    // leave it.
    let (due, slack_side_due) = match own {
        // A due only one side has goes to the other, and where both have a due and they differ Slack wins. A task due
        // that cannot be read is left as it is on both sides.
        None => {
            let due = match (s_due, o_due) {
                (None, Ok(Some(task_due))) => {
                    if editable(todo) {
                        update.date_due = Some(task_due);
                        Some(task_due)
                    } else {
                        read_only = true;
                        None
                    }
                }
                (Some(_), Ok(task_due)) if task_due != s_due => {
                    if let Some(due) = s_task_due {
                        patch.due = Some(due);
                    }
                    s_due
                }
                _ => s_due,
            };
            (due, s_due)
        }
        Some(m) => {
            let slack_moved_due = s_due != m.due && s_task_due.is_some();
            let due = if s_due != m.due {
                match s_task_due {
                    Some(due) => {
                        if o_due != Ok(s_due) {
                            patch.due = Some(due);
                        }
                        s_due
                    }
                    None => m.due,
                }
            } else {
                match o_due {
                    Ok(d) if d != m.due => {
                        if editable(todo) {
                            update.date_due = Some(d.unwrap_or(0));
                            d
                        } else {
                            read_only = true;
                            m.due
                        }
                    }
                    _ => m.due,
                }
            };
            (due, if slack_moved_due { s_due } else { m.due })
        }
    };
    let new_memory = Memory { done, due };
    // The memory as it would be were only Slack's own changes taken: what the task learns when Slack refuses the
    // update planned for it.
    let from_slack = Memory { done: s_done, due: slack_side_due };

    let remember = (own != Some(new_memory)).then_some(new_memory);
    if read_only {
        out.skipped.push(skip(Some(&todo.id), Some(&task.id), SkipReason::ReadOnlySource));
    }
    let slack = (update != TodoUpdate::default()).then_some(update);
    let task_patch = (patch != TaskPatch::default()).then_some(patch);
    // The task patch holds only what Slack changed, so it is also what the task needs when Slack refuses.
    let (task_if_refused, remember_if_refused) = match &slack {
        Some(_) => (task_patch.clone(), (own != Some(from_slack)).then_some(from_slack)),
        None => (None, None),
    };
    if slack.is_some() || task_patch.is_some() || remember.is_some() {
        out.pairs.push(PairChange {
            todo_id: todo.id.clone(),
            task_id: task.id.clone(),
            slack,
            task: task_patch,
            remember,
            task_if_refused,
            remember_if_refused,
            gone: false,
            replaces: lent.map(|(todo_id, _)| todo_id.to_owned()),
        });
    }
}

/// The pair whose memory a listed to-do without one of its own is judged by, as its to-do id and memory: a pair of
/// the same task whose to-do Slack did not list, one remembered done first, then the first by to-do id. A message
/// saved to Later again is a to-do with a new id, and its task may be one the gone rule of [`plan`] completed for the
/// old to-do; the old pair's memory says whether the service last knew the task done, so the new pending to-do reads
/// as reopened in Slack instead of being merged with the done task and completed. A pair remembered done wins over a
/// stale one left open, as it does for the gone rule. Only `done` is lent, never the due.
/// A listed to-do never lends: two to-dos Slack lists for one task each keep their own memory. While a to-do of the
/// list was left unread, [`reconcile`] plans nothing for a to-do that has a lender.
fn lender<'a>(todo: &SlackTodo, task: &Task, listed: &BTreeSet<&str>, ctx: &Context<'a>) -> Option<(&'a str, Memory)> {
    let gone: Vec<(&'a str, Memory)> = ctx
        .paired
        .iter()
        .filter(|(todo_id, task_id)| **task_id == task.id && **todo_id != todo.id && !listed.contains(todo_id.as_str()))
        .filter_map(|(todo_id, _)| ctx.memory.get(todo_id).map(|memory| (todo_id.as_str(), *memory)))
        .collect();
    let done = gone.iter().find(|(_, memory)| memory.done).copied();
    done.or_else(|| gone.first().copied())
}

/// `Snoozed` is not done.
fn slack_done(todo: &SlackTodo) -> bool {
    todo.status == TodoStatus::Completed
}

/// The to-do's due in unix seconds, exactly as Slack has it; `None` when it has none (absent, not positive, or
/// equal to the creation time, which is how Slack stores a cleared due).
#[must_use]
pub fn exact_due(todo: &SlackTodo) -> Option<i64> {
    let secs = todo.date_due?;
    if secs <= 0 || secs == todo.date_created {
        return None;
    }
    Some(secs)
}

/// Slack's due to the minute, a task's precision.
fn slack_due(todo: &SlackTodo) -> Option<i64> {
    exact_due(todo).map(|secs| secs - secs.rem_euclid(60))
}

/// Slack refuses to complete, reopen or reschedule a Salesforce task.
fn editable(todo: &SlackTodo) -> bool {
    todo.source != TodoSource::SalesforceTask
}

/// A Slack due as a task's due in the user's zone; `None` beyond the range jiff holds.
fn to_task(secs: i64, ctx: &Context<'_>) -> Option<Due> {
    let at = Timestamp::from_second(secs).ok()?;
    let wall = ctx.tz.to_datetime(at);
    Some(Due {
        date: wall.date().to_string(),
        time: Some(format!("{:02}:{:02}", wall.hour(), wall.minute())),
        tz: Some(ctx.tz_name.to_owned()),
    })
}

/// A task's due as Slack would store it; `None` when its date, time or zone does not read.
fn to_slack(due: &Due, ctx: &Context<'_>) -> Option<i64> {
    let date = civil::Date::strptime("%Y-%m-%d", &due.date).ok()?;
    let Some(time_text) = &due.time else {
        let at = ctx.tz.to_timestamp(date.to_datetime(ctx.default_time)).ok()?;
        return Some(at.as_second());
    };
    let time = civil::Time::strptime("%H:%M", time_text).ok()?;
    let zone = match &due.tz {
        Some(name) => TimeZone::get(name).ok()?,
        None => ctx.tz.clone(),
    };
    let at = zone.to_timestamp(date.to_datetime(time)).ok()?;
    Some(at.as_second())
}

/// The task's due cannot be read, so it says nothing about what changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CannotTell;

/// The task's due as Slack would see it.
fn task_due(task: &Task, ctx: &Context<'_>) -> Result<Option<i64>, CannotTell> {
    match &task.due {
        None => Ok(None),
        Some(due) => to_slack(due, ctx).map(Some).ok_or(CannotTell),
    }
}
