//! One pass: read both sides, plan, send. A failure of one item never stops the others, and a pass that cannot
//! read a side sends nothing. The caller keeps the memory: it hands it in and stores what the pass gives back.
//!
//! A task made from a message says who wrote it and where ([`Sides::source_of`]): two lookups of Slack per message,
//! the channel's name cached. Slack limiting those lookups puts the rest of the pass's new message to-dos off to the
//! next pass rather than making them without their header for good, since a task's text is written once.
//!
//! A re-import ([`Reimport`]) rides on the full passes of the person who asked: after its creations and pairs, a pass
//! rewrites their open tasks with today's wording, its lookups drawing on the same budget, and puts off what does not
//! fit the same way.

use crate::config::Zone;
use crate::fleet::{PASS_TIMEOUT, TRANSIENT_CODES, rate_limited};
use crate::metrics::{Failure, Metrics};
use erris::prelude::*;
use jiff::Timestamp;
use model::{SlackTodo, TodoStatus};
use slack::{Author, Channel, Lookup};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, LazyLock, PoisonError};
use std::time::Duration;
use store::{SnapshotTodo, Store};
use sync::{Context, Memory, PairChange, Plan, Source, Template};

/// The standard wording, for a context that words no task of a message: the watch reads only its zone.
pub static TEMPLATE: LazyLock<Template> = LazyLock::new(Template::standard);

/// How the person `slack_user_id` of the workspace `slack_team_id` has a task of a message worded: their stored
/// template, or the standard one when they have none. Read from the store each time, so a template saved a moment ago
/// words the very next task. A stored template that no longer parses (it was checked when saved: a bug or a hand
/// edit) is one warning and the standard wording.
///
/// # Errors
/// The store could not be read: the caller makes no task rather than one worded the way the person did not ask.
pub async fn template_of(store: &Store, slack_team_id: &str, slack_user_id: &str) -> erris::Result<Template> {
    let stored = store.template(slack_team_id, slack_user_id).await.wrap_report("reading the task template")?;
    Ok(worded_by(stored.as_ref(), slack_team_id, slack_user_id))
}

/// The wording of `stored`, the person's template as the store keeps it: the standard one for none, and for one that
/// does not parse, with one warning.
pub fn worded_by(stored: Option<&store::Template>, slack_team_id: &str, slack_user_id: &str) -> Template {
    let Some(stored) = stored else { return Template::standard() };
    let parsed = Template::parse(&stored.title, &stored.description);
    match parsed {
        core::result::Result::Ok(template) => template,
        // The error names a word of the person's text: it stays out of the log.
        core::result::Result::Err(_) => {
            tracing::warn!(
                slack_user = %slack_user_id,
                team = %slack_team_id,
                "the stored task template does not parse; the standard wording is used",
            );
            Template::standard()
        }
    }
}

pub struct Sides {
    pub slack: slack::Client,
    pub opentodo: opentodo::Client,
    /// The person's Slack user id: what a direct conversation is called depends on who looks at it.
    pub slack_user_id: String,
    /// The person's Slack workspace, for the links that open a saved message in the Slack app.
    pub team_id: String,
    /// Whether OpenTodo opens the person's links into the Slack app; otherwise a task links to the web address.
    pub app_links: bool,
    pub zone: Zone,
    pub dry_run: bool,
    pub names: Arc<Names>,
    pub labels: Arc<Labels>,
    /// Counts each send as it is made, a dry run's none.
    pub metrics: Arc<Metrics>,
}

/// Slack user ids to names, looked up once per process and shared by every pass and command; `None` for an id Slack
/// knows no user by, so it is not asked about again. A lookup that failed is not kept: a rate limit passes, and a
/// scope one person lacks another has.
#[derive(Default)]
pub struct Names {
    known: tokio::sync::Mutex<BTreeMap<String, Option<String>>>,
}

impl Names {
    /// The names of `ids` and of everyone named before, by id. A lookup that fails leaves the id in the text: a task
    /// with an id in its title is better than no task.
    pub async fn of(&self, slack: &slack::Client, ids: Vec<String>) -> BTreeMap<String, String> {
        let mut known = self.known.lock().await;
        let mut complained = false;
        for id in ids {
            if known.contains_key(&id) {
                continue;
            }
            let asked = ask_name(slack, &id, &mut complained).await;
            if let Ok(name) = asked {
                known.insert(id, name);
            }
        }
        known.iter().filter_map(|(id, name)| name.clone().map(|name| (id.clone(), name))).collect()
    }

    /// Slack's answer about `id`, asked the first time: `None` when it knows no such user.
    ///
    /// # Errors
    /// The lookup failed or Slack refused it; already one warning.
    async fn answer(&self, slack: &slack::Client, id: &str) -> erris::Result<Option<String>> {
        let mut known = self.known.lock().await;
        if let Some(name) = known.get(id) {
            return Ok(name.clone());
        }
        let name = ask_name(slack, id, &mut false).await?;
        known.insert(id.to_owned(), name.clone());
        Ok(name)
    }
}

/// What Slack answered about one part of a message's source.
enum Answer {
    Found(String),
    /// Slack will not say: the message deleted or hidden, a scope missing, no such user.
    Unknown,
    /// Slack limited the lookup.
    Limited,
    /// The lookup ended in an error, already a warning: a new task goes without the part, and a re-import judges it
    /// ([`judged`]).
    Failed(erris::Report),
}

/// What a re-import makes of Slack's answer about one part of a message's source.
enum Part {
    /// The part, or `None` where Slack will not say: the task is rewritten without it.
    Given(Option<String>),
    Limited,
    Failed,
}

/// The one place a re-import tells a refusal from a failure. Slack refusing the lookup with a code (`missing_scope`,
/// `user_not_visible`, any code of `ok: false` that is a verdict on the request) will not say, so the task is rewritten
/// without the part, as a new task would be: a person without a scope would otherwise never get a task rewritten. A
/// rate limit (HTTP 429 or `ratelimited`) is limited. Anything else failed, and the task keeps its text for a later
/// pass, since rewritten without the part it would read poorer for good: Slack unreachable, an HTTP 5xx, an answer
/// that does not read, a code that says Slack itself is in trouble, a token Slack calls dead.
fn judged(answer: Answer) -> Part {
    match answer {
        Answer::Found(part) => Part::Given(Some(part)),
        Answer::Unknown => Part::Given(None),
        Answer::Limited => Part::Limited,
        Answer::Failed(report) => {
            if rate_limited(&report) {
                Part::Limited
            } else if slack::dead_token(&report) {
                Part::Failed
            } else {
                let verdict = slack::refused(&report).filter(|code| !TRANSIENT_CODES.contains(&code.as_str()));
                if verdict.is_some() { Part::Given(None) } else { Part::Failed }
            }
        }
    }
}

/// The source of a message as a re-import needs it: complete as far as Slack will say, or not at all.
enum Looked {
    Found(Source),
    Limited,
    Failed,
}

/// Slack's answer about `id`: the name it shows, or `None` when it knows no such user.
///
/// # Errors
/// The lookup failed or Slack refused it, with one warning per caller's batch (`complained`): without the scope every
/// lookup fails alike.
async fn ask_name(slack: &slack::Client, id: &str, complained: &mut bool) -> erris::Result<Option<String>> {
    let looked_up = slack.user_name(id).await;
    if let Err(report) = &looked_up
        && !*complained
    {
        tracing::warn!(user = %id, error = ?report, "a user could not be named");
        *complained = true;
    }
    looked_up
}

/// What conversations are called (`#general`, `@Ann`), by the Slack user id of the person looking and the channel
/// id: a direct conversation is called after the other person, so its two people call it differently. Kept for the
/// life of the process, and only what Slack named: an unknown channel may become known once the person grants a
/// scope on reconnecting, and a rate limit passes.
#[derive(Default)]
pub struct Labels {
    known: std::sync::Mutex<BTreeMap<(String, String), String>>,
}

/// How many messages one pass looks up in Slack. The lookups come before anything is sent and Slack allows about
/// fifty a minute, so a person who connects with hundreds of saved messages gets their tasks over several passes
/// instead of one pass that runs out of time with nothing sent.
pub const LOOKUPS_PER_PASS: usize = 40;

/// What a group conversation is called: Slack names one `mpdm-ann--bob--carl-1`, which reads as `@ann, @bob, @carl`.
/// `None` for any other name.
fn group_label(name: &str) -> Option<String> {
    let members = name.strip_prefix("mpdm-")?.rsplit_once('-')?.0;
    let handles: Vec<String> =
        members.split("--").filter(|handle| !handle.is_empty()).map(|handle| format!("@{handle}")).collect();
    (!handles.is_empty()).then(|| handles.join(", "))
}

/// What a pass did, for the log line and the health answer.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Outcome {
    pub created: usize,
    pub to_slack: usize,
    pub to_opentodo: usize,
    pub skipped: usize,
    pub failed: usize,
    /// New message to-dos left without a task, and tasks of a re-import left unwritten, because Slack limited the
    /// lookups of who wrote them and where or the pass's lookups were spent; the next full pass finds them again.
    pub postponed: usize,
    /// Tasks a re-import rewrote with today's wording and moved to the Inbox.
    pub reworded: usize,
}

/// A re-import the person asked for, while this process runs it: every full pass of theirs rewrites their open tasks
/// of this service with today's wording ([`sync::rewords`]) until one leaves nothing of it behind. Kept in memory only:
/// after a restart the person asks again, and what was rewritten stays so.
#[derive(Debug, Default)]
pub struct Reimport {
    /// The tasks rewritten, or found already right, by an earlier pass of this re-import: no lookup is spent on them
    /// again.
    pub handled: BTreeSet<String>,
    /// Set by a pass that put nothing of the re-import off and had no rewrite fail (or that only logged, in a dry
    /// run): the re-import is over.
    pub done: bool,
    /// Full passes in a row in which the re-import made no progress: nothing rewritten and nothing newly found right.
    /// At [`STALLED_PASSES`] the re-import is given up.
    pub idle: u32,
    /// The last pass put the re-import off without a lookup of its own, the new tasks having spent the lookups or met
    /// Slack's limit first: it only waited, and does not count as idle.
    pub waited: bool,
    /// The tasks the last pass left as they were: put off, or their rewrite failed. `None` when that pass did not reach
    /// the re-import (it failed before): how many are left is then not known.
    pub left: Option<usize>,
}

/// Full passes in a row without progress after which a re-import is given up, so one lookup or rewrite that keeps
/// failing does not keep the person's re-import, and its passes, going for good.
pub const STALLED_PASSES: u32 = 3;

impl Reimport {
    /// Readies the re-import for one more pass, forgetting what the last one counted; gives back the size of
    /// [`Reimport::handled`] for [`Reimport::count_pass`].
    pub fn start_pass(&mut self) -> usize {
        self.left = None;
        self.waited = false;
        self.handled.len()
    }

    /// Counts one full pass that ran with this re-import, `handled_before` being [`Reimport::handled`]'s size before
    /// it: a pass that handled anything new starts the count of idle passes over, and one that only
    /// [`Reimport::waited`] behind new tasks leaves it as it is.
    pub fn count_pass(&mut self, handled_before: usize) {
        if self.handled.len() > handled_before {
            self.idle = 0;
        } else if !self.waited {
            self.idle = self.idle.saturating_add(1);
        }
    }

    /// Whether so many passes in a row made no progress that the re-import is to be given up.
    pub fn stalled(&self) -> bool {
        self.idle >= STALLED_PASSES
    }
}

/// One to-do's memory to store after a pass: its paired task and what Slack said.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Remembered {
    pub todo_id: String,
    pub task_id: String,
    pub memory: Memory,
    /// The to-do whose pair this one takes over ([`PairChange::replaces`]); forgotten when this one is stored.
    pub replaces: Option<String>,
}

/// How one full pass is run, beyond its lists.
#[derive(Clone, Copy)]
pub struct Run<'a> {
    /// The plan is logged and nothing is sent, created or remembered, exactly as in a dry run, for this pass alone.
    pub show: bool,
    /// The shortest time between two requests for a page of the person's to-dos.
    pub page_gap: Duration,
    /// The longest the pass may take.
    pub time_limit: Duration,
    /// Where the person's to-dos are kept, as Slack listed them, before anything is sent. A pass that cannot keep
    /// them fails there and sends nothing.
    pub keep: Option<Keep<'a>>,
}

/// The snapshot a pass keeps: the store and the night (`YYYY-MM-DD`) it is kept under.
#[derive(Clone, Copy)]
pub struct Keep<'a> {
    pub store: &'a Store,
    pub night: &'a str,
}

impl Run<'static> {
    /// A pass as a person asks for it: sent, unpaced, inside [`PASS_TIMEOUT`], nothing kept.
    pub const fn asked() -> Self {
        Self { show: false, page_gap: Duration::ZERO, time_limit: PASS_TIMEOUT, keep: None }
    }
}

/// What a pass knows of the person's pairs besides the two lists it reads.
struct Known<'a> {
    /// What Slack said on the last pass, by to-do id.
    memory: &'a BTreeMap<String, Memory>,
    /// The task each of those to-dos is remembered with, by to-do id.
    paired: &'a BTreeMap<String, String>,
    /// Slack listed a to-do this build could not read.
    unread_todos: bool,
}

impl Sides {
    /// One pass with `memory`, what Slack said on the last pass by to-do id, and `paired`, the task each of those
    /// to-dos is remembered with; a new task of a message is worded by `template`. Gives back what was done, and adds
    /// to `remembered` the memory to store: only what the sends it belongs to made true, nothing for a send that
    /// failed and nothing in a dry run. A to-do missing from it keeps the memory it had.
    ///
    /// A to-do remembered open that Slack no longer lists has its task completed ([`sync::plan`]), but not in a pass
    /// whose listing held a to-do this build could not read: that one is missing from the list without being gone.
    ///
    /// `remembered` is the caller's, filled send by send, so a pass that is cut short (a timeout drops this future)
    /// has still handed over the memory of every send it made; lost, those pairs would be merged as if never seen on
    /// the next pass and undo what the person did in OpenTodo in between.
    ///
    /// The to-dos of messages that are to get a task are looked up in Slack first, in order (the dry run too: it only
    /// reads). Once Slack limits a lookup, that to-do and every later one of a message gets no task and no memory in
    /// this pass, and counts as [`Outcome::postponed`]; a hand-typed to-do needs no lookup and is never put off.
    ///
    /// With `reimport`, the pass then rewrites the person's open tasks of this service, from the lists it already
    /// read: the lookups of their messages share the pass's [`LOOKUPS_PER_PASS`] with the creations, which come first,
    /// and what does not fit is put off like a creation ([`Sides::rewrite`]). `reimport` is the caller's, filled
    /// rewrite by rewrite like `remembered`; [`Reimport::done`] says whether anything of it is left.
    ///
    /// `run` paces the listing ([`Run::page_gap`]). With [`Run::keep`], the to-dos as Slack listed them are kept as
    /// the person's snapshot of that night before anything is sent, in a dry run and a shown pass too, since the
    /// snapshot is the service's own; a snapshot that cannot be kept fails the pass with nothing sent, and one the
    /// night already has is left as it is. A shown pass ([`Run::show`]) goes as a dry run does and carries no
    /// re-import: `reimport` is then ignored.
    pub async fn pass(
        &self,
        memory: &BTreeMap<String, Memory>,
        paired: &BTreeMap<String, String>,
        template: &Template,
        remembered: &mut Vec<Remembered>,
        reimport: Option<&mut Reimport>,
        run: &Run<'_>,
    ) -> erris::Result<Outcome> {
        // OpenTodo is read first, so a pass whose two tokens are both dead is told apart by OpenTodo's refusal.
        let tasks = self.opentodo.list_tasks().await.wrap_report("listing the OpenTodo tasks")?;
        let listing = self.slack.list_all(run.page_gap).await.wrap_report("listing the Slack to-dos")?;
        let todos = listing.todos;
        if let Some(Keep { store, night }) = run.keep {
            let snapshot: Vec<SnapshotTodo> = todos
                .iter()
                .map(|todo| {
                    SnapshotTodo {
                        todo_id: todo.id.clone(),
                        done: todo.status == TodoStatus::Completed,
                        due: sync::exact_due(todo),
                    }
                })
                .collect();
            // `false` says the night already has this person's snapshot: the first one stays, and the pass goes on.
            store
                .keep_snapshot(&self.team_id, &self.slack_user_id, night, &snapshot)
                .await
                .wrap_report("keeping the snapshot of the to-dos")?;
        }
        let dry = self.dry_run || run.show;
        let reimport = if run.show { None } else { reimport };
        let known = Known { memory, paired, unread_todos: listing.unread > 0 };
        let mentioned = todos.iter().flat_map(|todo| sync::mentioned_users(&todo.title)).collect();
        let names = self.names.of(&self.slack, mentioned).await;
        let now_ms = Timestamp::now().as_millisecond();
        let unknown = BTreeMap::new();
        // The first plan only tells which to-dos get a task, so that only their messages are looked up.
        let first = sync::plan(&todos, &tasks, &self.context(&names, &known, &unknown, now_ms, template));
        let (mut sources, postponed) = self.sources_of(&todos, &first).await;
        let mut plan = if sources.is_empty() {
            first
        } else {
            sync::plan(&todos, &tasks, &self.context(&names, &known, &sources, now_ms, template))
        };
        plan.create.retain(|creation| !postponed.contains(&creation.todo_id));
        for skip in &plan.skipped {
            tracing::debug!(todo = ?skip.todo_id, task = ?skip.task_id, reason = ?skip.reason, "left alone");
        }
        let mut outcome = if dry { describe(&plan) } else { self.send(&plan, remembered).await };
        outcome.postponed = postponed.len();
        let Some(reimport) = reimport else { return Ok(outcome) };
        // A task this pass completed (Slack completed its to-do) is completed now: the re-import leaves it alone.
        let completed: BTreeSet<&str> = plan
            .pairs
            .iter()
            .filter(|pair| pair.task.as_ref().is_some_and(|patch| matches!(patch.completed_at, Some(Some(_)))))
            .map(|pair| pair.task_id.as_str())
            .collect();
        let candidates: Vec<(&SlackTodo, &model::Task)> = sync::open_pairs(&todos, &tasks)
            .into_iter()
            .filter(|(_, task)| !reimport.handled.contains(&task.id) && !completed.contains(task.id.as_str()))
            .collect();
        // Creations came first: what they spent of the lookups, and a limit Slack set them, holds here too.
        let (ready, put_off, looked) = self.reimport_sources(&candidates, &mut sources, !postponed.is_empty()).await;
        reimport.waited = put_off > 0 && looked == 0;
        let rewords = sync::rewords(&todos, &tasks, &self.context(&names, &known, &sources, now_ms, template));
        let handled_before = reimport.handled.len();
        let failed = self.rewrite(&rewords, &ready, reimport, &mut outcome).await;
        reimport.left = Some(candidates.len().saturating_sub(reimport.handled.len().saturating_sub(handled_before)));
        outcome.postponed += put_off;
        reimport.done = self.dry_run || (put_off == 0 && failed == 0);
        Ok(outcome)
    }

    /// The candidates of a re-import whose wording is complete, by task id in order, how many were put off, and how
    /// many lookups the re-import made itself (none, with some put off: the creations left it none). A
    /// hand-typed to-do needs no lookup; a message already in `sources` (looked up for a creation) needs no second
    /// one. The others are looked up, into `sources`, while the pass's [`LOOKUPS_PER_PASS`] last (`sources` counts
    /// them, creations included, and the lookups that failed count too) and Slack does not limit one; from then on,
    /// or from the start when `stopped` (the creations' lookups were already cut short), each is put off. A message
    /// whose lookup failed is put off alone: rewritten without the part Slack would have given, its task would read
    /// poorer for good.
    async fn reimport_sources<'t>(
        &self,
        candidates: &[(&SlackTodo, &'t model::Task)],
        sources: &mut BTreeMap<String, Source>,
        mut stopped: bool,
    ) -> (Vec<&'t str>, usize, usize) {
        let mut ready = Vec::new();
        let mut put_off = 0_usize;
        let mut failures = 0_usize;
        let mut looked = 0_usize;
        for (todo, task) in candidates {
            let Some((channel_id, message_ts)) = message_of(todo) else {
                ready.push(task.id.as_str());
                continue;
            };
            let key = sync::message_key(channel_id, message_ts);
            if sources.contains_key(&key) {
                ready.push(task.id.as_str());
                continue;
            }
            if stopped || sources.len().saturating_add(failures) >= LOOKUPS_PER_PASS {
                put_off += 1;
                continue;
            }
            looked += 1;
            let found = self.complete_source_of(channel_id, message_ts).await;
            match found {
                Looked::Found(source) => {
                    sources.insert(key, source);
                    ready.push(task.id.as_str());
                }
                Looked::Failed => {
                    tracing::info!(
                        slack_user = %self.slack_user_id,
                        task = %task.id,
                        "a lookup of the re-import failed; that task waits for the next pass",
                    );
                    failures += 1;
                    put_off += 1;
                }
                Looked::Limited => {
                    tracing::info!(
                        slack_user = %self.slack_user_id,
                        task = %task.id,
                        "Slack limited the lookups; the rest of the re-import waits for the next pass",
                    );
                    stopped = true;
                    put_off += 1;
                }
            }
        }
        (ready, put_off, looked)
    }

    /// The re-import's sends: for each task of `ready`, its rewrite from `rewords`, or nothing when it already reads
    /// right. A task rewritten or found right goes into [`Reimport::handled`]; a failed rewrite is a warning, counts as
    /// [`Outcome::failed`] and leaves the task to the next pass, and a dead token stops the rest of them. A dry run
    /// only logs what it would rewrite and handles nothing. Gives back how many rewrites failed.
    async fn rewrite(
        &self,
        rewords: &[sync::Reword],
        ready: &[&str],
        reimport: &mut Reimport,
        outcome: &mut Outcome,
    ) -> usize {
        let by_task: BTreeMap<&str, &sync::Reword> =
            rewords.iter().map(|reword| (reword.task_id.as_str(), reword)).collect();
        let mut failed = 0_usize;
        for task_id in ready {
            let Some(reword) = by_task.get(task_id) else {
                if !self.dry_run {
                    reimport.handled.insert((*task_id).to_owned());
                }
                continue;
            };
            let todo = &reword.todo_id;
            if self.dry_run {
                tracing::info!(%todo, task = %task_id, "dry run: would rewrite a task");
                outcome.reworded += 1;
                continue;
            }
            let sent = self.opentodo.rewrite_task(task_id, &reword.rewrite).await;
            match sent {
                Ok(_) => {
                    tracing::info!(%todo, task = %task_id, "task rewritten by a re-import");
                    self.metrics.task_reworded();
                    outcome.reworded += 1;
                    reimport.handled.insert((*task_id).to_owned());
                }
                Err(report) => {
                    tracing::warn!(%todo, task = %task_id, error = ?report, "rewriting a task failed");
                    self.metrics.failed(Failure::Rewrite);
                    outcome.failed += 1;
                    failed += 1;
                    // Every other rewrite would be refused the same way; the next pass meets the dead token.
                    if opentodo::dead_token(&report) {
                        break;
                    }
                }
            }
        }
        failed
    }

    fn context<'a>(
        &'a self,
        names: &'a BTreeMap<String, String>,
        known: &Known<'a>,
        sources: &'a BTreeMap<String, Source>,
        now_ms: i64,
        template: &'a Template,
    ) -> Context<'a> {
        Context {
            tz: &self.zone.tz,
            tz_name: &self.zone.name,
            default_time: self.zone.default_time,
            now_ms,
            names,
            memory: known.memory,
            team_id: &self.team_id,
            sources,
            app_links: self.app_links,
            template,
            paired: known.paired,
            unread_todos: known.unread_todos,
        }
    }

    /// The sources of the messages whose to-dos `plan` makes a task for, by [`sync::message_key`], and the to-dos
    /// put off: the one whose lookup Slack limited, or that came after [`LOOKUPS_PER_PASS`] messages, and every
    /// later to-do of a message, none of which is looked up.
    async fn sources_of(&self, todos: &[SlackTodo], plan: &Plan) -> (BTreeMap<String, Source>, BTreeSet<String>) {
        let by_id: BTreeMap<&str, &SlackTodo> = todos.iter().map(|todo| (todo.id.as_str(), todo)).collect();
        let mut sources = BTreeMap::new();
        let mut postponed = BTreeSet::new();
        for creation in &plan.create {
            let todo = by_id.get(creation.todo_id.as_str());
            let message = todo.and_then(|todo| message_of(todo));
            let Some((channel_id, message_ts)) = message else { continue };
            let key = sync::message_key(channel_id, message_ts);
            if sources.contains_key(&key) {
                continue;
            }
            if !postponed.is_empty() || sources.len() >= LOOKUPS_PER_PASS {
                postponed.insert(creation.todo_id.clone());
                continue;
            }
            let found = self.source_of(channel_id, message_ts).await;
            match found {
                Some(source) => {
                    sources.insert(key, source);
                }
                None => {
                    tracing::info!(
                        slack_user = %self.slack_user_id,
                        todo = %creation.todo_id,
                        "Slack limited the lookups; the new to-dos of messages wait for the next pass",
                    );
                    postponed.insert(creation.todo_id.clone());
                }
            }
        }
        (sources, postponed)
    }

    /// Who wrote the message `message_ts` of `channel_id` and where, as a task names them. A part Slack does not
    /// give, or whose lookup failed (one warning), is `None`. `None` as a whole when Slack limited either lookup: the
    /// caller decides whether to wait or to go without.
    pub async fn source_of(&self, channel_id: &str, message_ts: &str) -> Option<Source> {
        let asked = self.author_of(channel_id, message_ts).await;
        let author = match asked {
            Answer::Found(author) => Some(author),
            Answer::Unknown | Answer::Failed(_) => None,
            Answer::Limited => return None,
        };
        let labelled = self.label(channel_id).await;
        let channel = match labelled {
            Answer::Found(label) => Some(label),
            Answer::Unknown | Answer::Failed(_) => None,
            Answer::Limited => return None,
        };
        Some(Source { author, channel })
    }

    /// [`Sides::source_of`] for a re-import, which rewrites a task that already has a text: a part Slack will not
    /// give is left out as for a new task, but a lookup that failed or was limited gives no source at all, so the task
    /// keeps its text until a later pass learns the whole of it ([`judged`]).
    async fn complete_source_of(&self, channel_id: &str, message_ts: &str) -> Looked {
        let asked = self.author_of(channel_id, message_ts).await;
        let author = match judged(asked) {
            Part::Given(author) => author,
            Part::Limited => return Looked::Limited,
            Part::Failed => return Looked::Failed,
        };
        let labelled = self.label(channel_id).await;
        let channel = match judged(labelled) {
            Part::Given(label) => label,
            Part::Limited => return Looked::Limited,
            Part::Failed => return Looked::Failed,
        };
        Looked::Found(Source { author, channel })
    }

    /// Who wrote the message `message_ts` of `channel_id`, by the name Slack shows; a failure is one warning.
    async fn author_of(&self, channel_id: &str, message_ts: &str) -> Answer {
        let asked = self.slack.message_author(channel_id, message_ts).await;
        match asked {
            Ok(Lookup::Found(Author::User(id))) => {
                let named = self.names.answer(&self.slack, &id).await;
                match named {
                    Ok(Some(name)) => Answer::Found(name),
                    Ok(None) => Answer::Unknown,
                    Err(report) => Answer::Failed(report),
                }
            }
            Ok(Lookup::Found(Author::Named(name))) => Answer::Found(name),
            Ok(Lookup::Unknown) => Answer::Unknown,
            Ok(Lookup::Limited) => Answer::Limited,
            Err(report) => {
                let slack_user = &self.slack_user_id;
                let channel = channel_id;
                tracing::warn!(%slack_user, %channel, error = ?report, "a message's author could not be read");
                Answer::Failed(report)
            }
        }
    }

    /// What the person calls the conversation `channel_id`: `#name`, or `@` and the other person's name for a direct
    /// one. `Unknown` when Slack does not say or knows no such other person; a failure is one warning.
    async fn label(&self, channel_id: &str) -> Answer {
        let key = (self.slack_user_id.clone(), channel_id.to_owned());
        let cached = self.labels.known.lock().unwrap_or_else(PoisonError::into_inner).get(&key).cloned();
        if let Some(label) = cached {
            return Answer::Found(label);
        }
        let asked = self.slack.channel(channel_id).await;
        let label = match asked {
            Ok(Lookup::Found(Channel::Named(name))) => group_label(&name).unwrap_or_else(|| format!("#{name}")),
            Ok(Lookup::Found(Channel::Direct(user))) => {
                let named = self.names.answer(&self.slack, &user).await;
                match named {
                    Ok(Some(name)) => format!("@{name}"),
                    Ok(None) => return Answer::Unknown,
                    Err(report) => return Answer::Failed(report),
                }
            }
            Ok(Lookup::Unknown) => return Answer::Unknown,
            Ok(Lookup::Limited) => return Answer::Limited,
            Err(report) => {
                let slack_user = &self.slack_user_id;
                tracing::warn!(%slack_user, channel = %channel_id, error = ?report, "a channel could not be named");
                return Answer::Failed(report);
            }
        };
        self.labels.known.lock().unwrap_or_else(PoisonError::into_inner).insert(key, label.clone());
        Answer::Found(label)
    }

    async fn send(&self, plan: &Plan, remembered: &mut Vec<Remembered>) -> Outcome {
        let mut outcome = Outcome { skipped: plan.skipped.len(), ..Outcome::default() };
        for creation in &plan.create {
            let created = self.opentodo.create_task(&creation.task).await;
            match created {
                Ok(made) => {
                    tracing::info!(task = %made.id, todo = %creation.todo_id, "task created from a to-do");
                    self.metrics.task_created();
                    outcome.created += 1;
                    remembered.push(Remembered {
                        todo_id: creation.todo_id.clone(),
                        task_id: made.id,
                        memory: creation.remember,
                        replaces: None,
                    });
                }
                Err(report) => {
                    tracing::warn!(todo = %creation.todo_id, error = ?report, "creating a task failed");
                    self.metrics.failed(Failure::TaskCreate);
                    outcome.failed += 1;
                }
            }
        }
        for pair in &plan.pairs {
            let memory = self.send_pair(pair, &mut outcome).await;
            if let Some(memory) = memory {
                remembered.push(Remembered {
                    todo_id: pair.todo_id.clone(),
                    task_id: pair.task_id.clone(),
                    memory,
                    replaces: pair.replaces.clone(),
                });
            }
        }
        outcome
    }

    /// Slack first, and the memory only once every send it belongs to went through: were the memory to hold a
    /// change Slack then refused, the next pass would read Slack's old state as a change made there and undo the
    /// task. The memory to store, if any.
    async fn send_pair(&self, pair: &PairChange, outcome: &mut Outcome) -> Option<Memory> {
        if let Some(update) = &pair.slack {
            let sent = self.slack.update(&pair.todo_id, update).await;
            if let Err(report) = sent {
                tracing::warn!(todo = %pair.todo_id, task = %pair.task_id, error = ?report, "to-do update failed");
                self.metrics.failed(Failure::TodoUpdate);
                outcome.failed += 1;
                // What Slack itself changed still reaches the task; the refused change is planned again next pass.
                let patched = match &pair.task_if_refused {
                    Some(patch) => self.patch(pair, patch, outcome).await,
                    None => true,
                };
                return pair.remember_if_refused.filter(|_| patched);
            }
            tracing::info!(todo = %pair.todo_id, task = %pair.task_id, ?update, "to-do updated");
            self.metrics.todo_updated();
            outcome.to_slack += 1;
        }
        let patched = match &pair.task {
            Some(patch) => self.patch(pair, patch, outcome).await,
            None => true,
        };
        pair.remember.filter(|_| patched)
    }

    /// Whether the task took `patch`. A task completed because its to-do is gone from Slack says so in the log: the
    /// person did nothing to the task, and the line is how the completion is traced back to Slack.
    async fn patch(&self, pair: &PairChange, patch: &model::TaskPatch, outcome: &mut Outcome) -> bool {
        let sent = self.opentodo.patch_task(&pair.task_id, patch).await;
        match sent {
            Ok(_) => {
                let (todo, task) = (&pair.todo_id, &pair.task_id);
                if pair.gone {
                    tracing::info!(%todo, %task, "task completed: its to-do is gone from Slack");
                } else {
                    tracing::info!(%todo, %task, ?patch, "task updated");
                }
                self.metrics.task_updated();
                outcome.to_opentodo += 1;
                true
            }
            Err(report) => {
                tracing::warn!(todo = %pair.todo_id, task = %pair.task_id, error = ?report, "task update failed");
                self.metrics.failed(Failure::TaskUpdate);
                outcome.failed += 1;
                false
            }
        }
    }
}

/// The channel and timestamp of the message of `todo`. An empty id names no message, as in the plan: such a to-do is
/// hand-typed, needs no lookup and is never put off.
fn message_of(todo: &SlackTodo) -> Option<(&str, &str)> {
    let channel_id = todo.channel_id.as_deref().filter(|id| !id.is_empty())?;
    let message_ts = todo.message_ts.as_deref().filter(|ts| !ts.is_empty())?;
    Some((channel_id, message_ts))
}

/// A dry run's answer: the same counts, with every item logged and nothing sent.
fn describe(plan: &Plan) -> Outcome {
    for creation in &plan.create {
        let todo = &creation.todo_id;
        tracing::info!(%todo, "dry run: would create a task");
    }
    for pair in &plan.pairs {
        let (todo, task) = (&pair.todo_id, &pair.task_id);
        tracing::info!(
            %todo,
            %task,
            slack = ?pair.slack,
            opentodo = ?pair.task,
            remember = ?pair.remember,
            gone = pair.gone,
            "dry run: would update",
        );
    }
    Outcome {
        created: plan.create.len(),
        to_slack: plan.pairs.iter().filter(|pair| pair.slack.is_some()).count(),
        to_opentodo: plan.pairs.iter().filter(|pair| pair.task.is_some()).count(),
        skipped: plan.skipped.len(),
        failed: 0,
        postponed: 0,
        reworded: 0,
    }
}
