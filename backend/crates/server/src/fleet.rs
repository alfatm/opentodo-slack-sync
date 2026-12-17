//! What every person's work shares: the full pass on demand, the OpenTodo watch on a timer, and the rules both keep.
//!
//! - Work for one connection never overlaps other work for the same connection: a command and a full pass of one
//!   person queue behind each other, and the watch passes a person who is busy by for that round rather than wait
//!   behind a long pass. Different people run side by side.
//! - A full pass lists the person's Slack to-dos, and Slack counts that listing against the whole app, not the
//!   person: one person's passes start at least the cooldown apart, and the whole service runs one full pass at a
//!   time; the others queue. A pass that takes longer than its limit is given up: 3 minutes for one a person asked
//!   for.
//! - A full pass can be only shown: it lists, plans and logs, and leaves the person as it found them but for the
//!   cooldown, which runs all the same since the listing counts against Slack's limit.
//! - Slack says nothing when a person removes a to-do, so a full pass is where that is learnt: a to-do the store
//!   remembers open with its task, and that the listing no longer has, completes the task. A pass whose listing held
//!   a to-do it could not read completes none: that to-do is missing without being gone.
//! - With webhooks on, a delivery of OpenTodo sends Slack what its one task asks for, read as it is now
//!   ([`Fleet::push_task`]), and the watch is the safety net: each round first keeps every person's webhook as
//!   `HOOKS_URL` asks, so one OpenTodo switched off or the person deleted comes back within a round.
//! - The watch never lists Slack: it reads OpenTodo, which is cheap, and sends Slack only what people changed on
//!   tasks it remembers a to-do for. A person with nothing remembered costs no request.
//! - The memory of a pair is written only for what Slack took: remembered after a refusal, the next full pass would
//!   read Slack's unchanged to-do as Slack changing it back and undo the person's task. An update Slack refused for
//!   good (any `ok: false` but a dead token and the codes that may pass) is not sent again while the task asks for
//!   the same; the task changing again, a full pass of the person or a restart lets it go once more. Any other
//!   failure leaves that to-do to the next round, a rate limit the rest of the person's changes too.
//! - A token that will never work again (revoked, expired, its account gone) disables its connection with the reason
//!   once three full passes or watch rounds of that person in a row ended so; any other outcome starts the count
//!   over. The counts live in memory: a restart starts them over too.
//! - The readiness time is stamped after each person of a watch round and after the round, one with nobody
//!   included, so a long round does not read as a stalled loop.

use crate::config::Zone;
use crate::metrics::{Failure, Metrics, Worked};
use crate::pass::{Labels, Names, Outcome, Reimport, Remembered, Run, Sides, TEMPLATE, template_of};
use erris::prelude::*;
use jiff::Timestamp;
use model::{Task, TodoUpdate};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, PoisonError};
use std::time::{Duration, Instant};
use store::{Connection, PairMemory, Store, StoredPair};
use sync::Memory;
use tokio::sync::{OwnedMutexGuard, Semaphore, SemaphorePermit, watch};
use tokio::time::MissedTickBehavior;

/// The reasons a connection is disabled with; the person reads them nowhere but ops do, in the database.
const SLACK_DEAD: &str = "Slack token no longer works";
const OPENTODO_DEAD: &str = "OpenTodo token no longer works";
/// Slack's `ok: false` codes that say nothing about the to-do: the same update may go through on a later round.
pub const TRANSIENT_CODES: [&str; 5] =
    ["ratelimited", "internal_error", "fatal_error", "service_unavailable", "request_timeout"];
/// Dead-token verdicts in a row before a connection is disabled: one bad answer of a server is no revoked token.
const STRIKES_TO_DISABLE: u32 = 3;
/// The longest one person's watch, or a full pass the person asked for ([`Run::asked`]), may take; a hung server must
/// not hold the person for good.
pub const PASS_TIMEOUT: Duration = Duration::from_secs(180);
/// How long after a pass that left work the next one starts by itself.
pub const CONTINUE_AFTER: Duration = Duration::from_secs(60);

/// What every connection's work shares.
pub struct Settings {
    pub slack_api_url: String,
    pub opentodo_url: String,
    pub zone: Zone,
    pub dry_run: bool,
    /// The shortest time between the starts of two full passes of one person.
    pub cooldown: Duration,
    /// How long after a pass that left work (messages put off, a re-import under way) the next one starts by itself,
    /// [`CONTINUE_AFTER`] in the service: Slack counts its limit by the minute.
    pub continue_after: Duration,
    /// `HOOKS_URL`: each watch round keeps every person's OpenTodo webhook pointed here; `None` removes them.
    pub hooks_url: Option<String>,
    /// What the passes, the watch and the deliveries count.
    pub metrics: Arc<Metrics>,
}

/// What a push to Slack came to: whether Slack took a change, and whether anything failed on the way.
#[derive(Default)]
struct Pushed {
    told: bool,
    failed: bool,
}

/// Which tasks a push reads from OpenTodo.
#[derive(Clone, Copy)]
enum Read<'a> {
    /// Every task of the person: the watch.
    All,
    /// The one task a webhook delivery named, as it is now.
    One(&'a str),
}

/// The monotonic time the cooldown is read on. Tests move it forward instead of waiting.
#[derive(Clone, Default)]
pub struct Clock {
    ahead_ms: Arc<AtomicU64>,
}

impl Clock {
    fn now(&self) -> Instant {
        let now = Instant::now();
        now.checked_add(Duration::from_millis(self.ahead_ms.load(Ordering::Relaxed))).unwrap_or(now)
    }

    /// Moves this clock, and every clone of it, `by` into the future.
    #[cfg(test)]
    pub fn advance(&self, by: Duration) {
        let millis = u64::try_from(by.as_millis()).unwrap_or(u64::MAX);
        self.ahead_ms.fetch_add(millis, Ordering::Relaxed);
    }
}

/// One connection's state between its pieces of work. Reached only through [`Fleet::person`], which holds it for the
/// caller: whoever holds it is the only one working for that connection.
#[derive(Default)]
pub struct Person {
    held: Option<Held>,
    /// Dead-token verdicts in a row.
    strikes: u32,
    /// When the last full pass started.
    last_pass: Option<Instant>,
    /// A full pass is already scheduled for the end of the cooldown.
    pub delayed: bool,
    /// The watch's updates Slack refused for good since the last full pass, by to-do id: not sent again while the
    /// task asks for the same.
    refused: BTreeMap<String, TodoUpdate>,
    /// The last full pass that ran to the end in this process, for the Home tab; a restart forgets it.
    pub last_done: Option<LastPass>,
    /// The re-import the person asked for, while it lasts: each full pass carries it on, and the one that finishes it
    /// clears it. A restart forgets it.
    pub reimport: Option<Reimport>,
}

/// A full pass that ran to the end: when it ended and what it did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LastPass {
    pub at: Timestamp,
    pub outcome: Outcome,
}

/// A connection's clients and the tokens they were built with. No `Debug`: it holds both tokens.
struct Held {
    slack_token: String,
    opentodo_token: String,
    sides: Sides,
}

/// How a full pass ended, for the person's answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PassEnd {
    Done(Outcome),
    /// Slack's rate limit stopped it.
    RateLimited,
    /// Slack or OpenTodo refused the person's token as dead.
    DeadToken,
    /// Anything else: a side unreachable, a timeout, the memory unreadable.
    Failed,
}

/// How a piece of work ended, as far as disabling goes.
enum Verdict {
    Other,
    /// Slack or OpenTodo refused the token as dead, with the reason a disable keeps.
    Dead {
        reason: &'static str,
        report: erris::Report,
    },
}

/// The shared state of every connection's work.
pub struct Fleet {
    settings: Settings,
    people: std::sync::Mutex<BTreeMap<i64, Arc<tokio::sync::Mutex<Person>>>>,
    /// One full pass at a time across the service.
    passes: Semaphore,
    names: Arc<Names>,
    labels: Arc<Labels>,
    /// Unix seconds of the last finished watch of a person or round, which `/readyz` reads.
    progress: Arc<AtomicI64>,
    clock: Clock,
}

impl Fleet {
    /// `progress` gets the Unix seconds of each finished watch of a person and of each round.
    pub fn new(settings: Settings, progress: Arc<AtomicI64>, clock: Clock) -> Self {
        Self {
            settings,
            people: std::sync::Mutex::default(),
            passes: Semaphore::new(1),
            names: Arc::default(),
            labels: Arc::default(),
            progress,
            clock,
        }
    }

    pub fn dry_run(&self) -> bool {
        self.settings.dry_run
    }

    /// How long after a pass that left work the next one starts by itself.
    pub fn continue_after(&self) -> Duration {
        self.settings.continue_after
    }

    pub fn names(&self) -> &Names {
        &self.names
    }

    pub fn metrics(&self) -> &Metrics {
        &self.settings.metrics
    }

    /// Waits until nothing else works for connection `id`, and holds it for the caller until the guard drops.
    pub async fn person(&self, id: i64) -> OwnedMutexGuard<Person> {
        self.entry(id).lock_owned().await
    }

    /// Holds connection `id` for the caller when nothing else works for it now; `None` when something does.
    pub fn person_now(&self, id: i64) -> Option<OwnedMutexGuard<Person>> {
        self.entry(id).try_lock_owned().ok()
    }

    fn entry(&self, id: i64) -> Arc<tokio::sync::Mutex<Person>> {
        let mut people = self.people.lock().unwrap_or_else(PoisonError::into_inner);
        Arc::clone(people.entry(id).or_default())
    }

    /// The service's one full-pass slot, when no other pass holds it now.
    pub fn pass_slot_now(&self) -> Option<SemaphorePermit<'_>> {
        self.passes.try_acquire().ok()
    }

    /// The service's one full-pass slot, once the pass holding it is done; `None` when the passes were shut down.
    pub async fn pass_slot(&self) -> Option<SemaphorePermit<'_>> {
        let acquired = self.passes.acquire().await;
        if acquired.is_err() {
            tracing::warn!("the full passes were shut down");
        }
        acquired.ok()
    }

    /// How long until the person may start a full pass again; `None` when they may now.
    pub fn cooldown_left(&self, person: &Person) -> Option<Duration> {
        let last = person.last_pass?;
        let since = self.clock.now().saturating_duration_since(last);
        self.settings.cooldown.checked_sub(since).filter(|left| !left.is_zero())
    }

    /// The connection's clients, kept from its last piece of work unless a token changed.
    pub fn sides<'p>(&self, person: &'p mut Person, connection: &Connection) -> erris::Result<&'p Sides> {
        let current = person.held.as_ref().is_some_and(|held| {
            held.slack_token == connection.slack_token
                && held.opentodo_token == connection.opentodo_token
                && held.sides.app_links == connection.app_links
        });
        if !current {
            person.held = Some(self.build(connection)?);
        }
        let held = person.held.as_ref().ok_or_report("the clients of a connection were not kept")?;
        Ok(&held.sides)
    }

    fn build(&self, connection: &Connection) -> erris::Result<Held> {
        let settings = &self.settings;
        let sides = Sides {
            slack: slack::Client::new(&settings.slack_api_url, &connection.slack_token)?,
            opentodo: opentodo::Client::new(&settings.opentodo_url, &connection.opentodo_token)?,
            slack_user_id: connection.slack_user_id.clone(),
            team_id: connection.slack_team_id.clone(),
            app_links: connection.app_links,
            zone: settings.zone.clone(),
            dry_run: settings.dry_run,
            names: Arc::clone(&self.names),
            labels: Arc::clone(&self.labels),
            metrics: Arc::clone(&settings.metrics),
        };
        Ok(Held {
            slack_token: connection.slack_token.clone(),
            opentodo_token: connection.opentodo_token.clone(),
            sides,
        })
    }

    /// One full pass for the person, who must be held by the caller, as must the service's pass slot
    /// ([`Fleet::pass_slot_now`], [`Fleet::pass_slot`]): lists both sides, reconciles, stores what it remembered and
    /// counts a dead token. The cooldown runs from the moment it starts, and the watch may again send every update
    /// Slack refused before. The caller checks [`Fleet::cooldown_left`] before. A pass that runs to the end becomes
    /// the person's [`Person::last_done`]. New tasks of messages are worded by the person's template
    /// ([`crate::pass::template_of`]); a pass that cannot read it is not run. A [`Person::reimport`] is carried on by
    /// the pass and cleared once it is done; a pass that fails or is given up keeps it as far as it got, and every
    /// pass that made no progress on it, whatever its end, counts towards giving it up ([`Reimport::stalled`]), but
    /// one in which it only waited behind new tasks ([`Reimport::waited`]).
    ///
    /// `run` sets the pass's pace, its time limit and the snapshot it keeps ([`Sides::pass`]). A shown pass
    /// ([`Run::show`]) lists, plans, logs and keeps its snapshot, and otherwise leaves the person as it found them:
    /// its cooldown runs, since it listed Slack all the same, but the updates Slack refused stay refused, a
    /// re-import is neither carried on nor counted, [`Person::last_done`] stays, nothing is remembered, a dead token
    /// is not counted towards disabling and the pass is not counted in the metrics. It ends as the sent pass would
    /// have, with the counts of what it would do.
    pub async fn full_pass(
        &self,
        store: &Store,
        connection: &Connection,
        person: &mut Person,
        _slot: SemaphorePermit<'_>,
        run: &Run<'_>,
    ) -> PassEnd {
        person.last_pass = Some(self.clock.now());
        if run.show {
            let (verdict, end) = self.pass_one(store, connection, person, None, run).await;
            // Not settled: only what the service sends counts towards disabling, but the refusal is still said.
            if let Verdict::Dead { reason, report } = verdict {
                let (slack_user, opentodo_user) = (&connection.slack_user_id, &connection.opentodo_user_id);
                tracing::warn!(%slack_user, %opentodo_user, reason, error = ?report, "a shown pass met a dead token");
            }
            return end;
        }
        person.refused.clear();
        let mut reimport = person.reimport.take();
        let handled_before = reimport.as_mut().map_or(0, Reimport::start_pass);
        let (verdict, end) = self.pass_one(store, connection, person, reimport.as_mut(), run).await;
        if let Some(reimport) = reimport.as_mut() {
            reimport.count_pass(handled_before);
        }
        self.settings.metrics.pass_ended(end);
        person.reimport = reimport.filter(|reimport| !reimport.done);
        self.settle(store, connection, person, verdict).await;
        if let PassEnd::Done(outcome) = end {
            person.last_done = Some(LastPass { at: Timestamp::now(), outcome });
        }
        end
    }

    async fn pass_one(
        &self,
        store: &Store,
        connection: &Connection,
        person: &mut Person,
        reimport: Option<&mut Reimport>,
        run: &Run<'_>,
    ) -> (Verdict, PassEnd) {
        let (slack_user, opentodo_user) = (&connection.slack_user_id, &connection.opentodo_user_id);
        let built = self.sides(person, connection);
        let sides = match built {
            Ok(sides) => sides,
            Err(report) => {
                tracing::warn!(%slack_user, %opentodo_user, error = ?report, "the clients could not start");
                return (Verdict::Other, PassEnd::Failed);
            }
        };
        // Without the memory every pair would be merged as if never seen, completing again what was reopened since the
        // last pass: a pass that cannot read it is not run.
        let loaded = store.pairs(connection.id).await;
        let pairs = match loaded {
            Ok(pairs) => pairs,
            Err(report) => {
                tracing::warn!(%slack_user, %opentodo_user, error = ?report, "the memory could not be read; no pass");
                return (Verdict::Other, PassEnd::Failed);
            }
        };
        let mut memory: BTreeMap<String, Memory> = BTreeMap::new();
        // The task of each remembered to-do: what tells a to-do gone from Slack's list from one never seen.
        let mut paired: BTreeMap<String, String> = BTreeMap::new();
        for pair in pairs {
            memory.insert(pair.todo_id.clone(), Memory { done: pair.memory.done, due: pair.memory.due });
            paired.insert(pair.todo_id, pair.task_id);
        }
        let read = template_of(store, &connection.slack_team_id, slack_user).await;
        let template = match read {
            Ok(template) => template,
            Err(report) => {
                tracing::warn!(%slack_user, %opentodo_user, error = ?report, "the template could not be read; no pass");
                return (Verdict::Other, PassEnd::Failed);
            }
        };
        let mut remembered: Vec<Remembered> = Vec::new();
        let passing = sides.pass(&memory, &paired, &template, &mut remembered, reimport, run);
        let timed = tokio::time::timeout(run.time_limit, passing).await;
        // Stored whatever became of the pass, a timeout included: each entry is a send that was made. One that
        // cannot be stored is learnt again on the next pass, where the sides already agree.
        for Remembered { todo_id, task_id, memory, replaces } in remembered {
            let pair = PairMemory { done: memory.done, due: memory.due };
            remember(store, connection, &todo_id, &task_id, pair, replaces.as_deref()).await;
        }
        let Some(passed) = timed.ok() else {
            let seconds = run.time_limit.as_secs();
            tracing::warn!(%slack_user, %opentodo_user, seconds, "pass given up, too slow");
            return (Verdict::Other, PassEnd::Failed);
        };
        let report = match passed {
            Ok(outcome) => {
                if run.show {
                    tracing::info!(%slack_user, %opentodo_user, ?outcome, "pass shown, nothing sent");
                } else if outcome == (Outcome { skipped: outcome.skipped, ..Outcome::default() }) {
                    tracing::debug!(%slack_user, %opentodo_user, ?outcome, "pass done, nothing to send");
                } else {
                    tracing::info!(%slack_user, %opentodo_user, ?outcome, "pass done");
                }
                return (Verdict::Other, PassEnd::Done(outcome));
            }
            Err(report) => report,
        };
        if slack::dead_token(&report) {
            return (Verdict::Dead { reason: SLACK_DEAD, report }, PassEnd::DeadToken);
        }
        if opentodo::dead_token(&report) {
            return (Verdict::Dead { reason: OPENTODO_DEAD, report }, PassEnd::DeadToken);
        }
        tracing::warn!(%slack_user, %opentodo_user, error = ?report, "pass failed, nothing was sent");
        if rate_limited(&report) {
            return (Verdict::Other, PassEnd::RateLimited);
        }
        (Verdict::Other, PassEnd::Failed)
    }

    /// One round of the OpenTodo watch: for each active connection with remembered pairs, what the person changed on
    /// those tasks goes to Slack. A person something else works for now (a full pass, a command) is passed by until
    /// the next round. When the connections cannot be listed, the round is a warning and stamps nothing.
    pub async fn watch_round(&self, store: &Store) {
        let listed = store.active_connections().await;
        let connections = match listed {
            Ok(connections) => connections,
            Err(report) => {
                tracing::warn!(error = ?report, "listing the connections failed; trying again next round");
                return;
            }
        };
        self.forget_all_but(&connections);
        let mut private_target_said = false;
        for connection in &connections {
            let held = self.person_now(connection.id);
            match held {
                Some(mut person) => {
                    let kept = self.keep_hook(store, connection, &mut person, &mut private_target_said).await;
                    if kept {
                        self.watch_one(store, connection, &mut person).await;
                    }
                }
                None => {
                    let (slack_user, opentodo_user) = (&connection.slack_user_id, &connection.opentodo_user_id);
                    tracing::debug!(%slack_user, %opentodo_user, "busy with other work; watched next round");
                }
            }
            self.stamp();
        }
        self.stamp();
        self.settings.metrics.watch_round_ended(connections.len(), Timestamp::now());
    }

    /// Drops the state of connections no longer active that nobody holds: a disabled or replaced connection.
    fn forget_all_but(&self, connections: &[Connection]) {
        let mut people = self.people.lock().unwrap_or_else(PoisonError::into_inner);
        people.retain(|id, person| {
            Arc::strong_count(person) > 1 || connections.iter().any(|connection| connection.id == *id)
        });
    }

    /// Keeps the person's OpenTodo webhook as `HOOKS_URL` asks, before their watch. `false` when OpenTodo refused the
    /// token as dead: that is counted, and the watch of this round is skipped, so one round counts once. Any other
    /// failure is a warning and the watch goes on; OpenTodo refusing `HOOKS_URL` as a private address is said once
    /// per round, `private_target_said` keeping count. A dry run does nothing here and goes on to the watch.
    async fn keep_hook(
        &self,
        store: &Store,
        connection: &Connection,
        person: &mut Person,
        private_target_said: &mut bool,
    ) -> bool {
        let hooks_url = self.settings.hooks_url.as_deref();
        // A dry run makes, repairs and removes no webhook; the start-up line says so.
        if self.settings.dry_run || (hooks_url.is_none() && connection.webhook.is_none()) {
            return true;
        }
        let (slack_user, opentodo_user) = (&connection.slack_user_id, &connection.opentodo_user_id);
        let built = self.sides(person, connection);
        let sides = match built {
            Ok(sides) => sides,
            Err(report) => {
                tracing::warn!(%slack_user, %opentodo_user, error = ?report, "the clients could not start");
                return true;
            }
        };
        let metrics = &self.settings.metrics;
        let kept = crate::hooks::ensure(store, &sides.opentodo, connection, hooks_url, metrics).await;
        let Err(report) = kept else { return true };
        if opentodo::dead_token(&report) {
            self.settle(store, connection, person, Verdict::Dead { reason: OPENTODO_DEAD, report }).await;
            return false;
        }
        if crate::hooks::private_target(&report) {
            if !*private_target_said {
                *private_target_said = true;
                tracing::warn!(
                    hooks_url,
                    error = ?report,
                    "OpenTodo refuses HOOKS_URL as a private address; the watch carries the changes meanwhile",
                );
            }
            return true;
        }
        tracing::warn!(%slack_user, %opentodo_user, error = ?report, "the webhook could not be kept; tried next round");
        true
    }

    async fn watch_one(&self, store: &Store, connection: &Connection, person: &mut Person) {
        let (slack_user, opentodo_user) = (&connection.slack_user_id, &connection.opentodo_user_id);
        let loaded = store.pairs(connection.id).await;
        let pairs = match loaded {
            Ok(pairs) => pairs,
            Err(report) => {
                tracing::warn!(%slack_user, %opentodo_user, error = ?report, "the pairs could not be read; no watch");
                return;
            }
        };
        if pairs.is_empty() {
            return;
        }
        self.push_settled(store, connection, person, &pairs, Read::All).await;
    }

    /// Sends Slack what the one task of `pair` asks for, read from OpenTodo as it is now, as the watch would for it,
    /// and settles the verdict as the watch does. The person must be held by the caller. A task OpenTodo no longer
    /// has is left alone, as the watch leaves a paired task missing from the list; an update Slack refused before
    /// for another to-do stays refused. Gives back what it came to: [`Worked::Pushed`] once Slack took a change,
    /// else [`Worked::Failed`] when anything failed on the way, else [`Worked::Nothing`].
    pub async fn push_task(
        &self,
        store: &Store,
        connection: &Connection,
        person: &mut Person,
        pair: &StoredPair,
    ) -> Worked {
        let pairs = std::slice::from_ref(pair);
        let pushed = self.push_settled(store, connection, person, pairs, Read::One(&pair.task_id)).await;
        if pushed.told {
            Worked::Pushed
        } else if pushed.failed {
            Worked::Failed
        } else {
            Worked::Nothing
        }
    }

    async fn push_settled(
        &self,
        store: &Store,
        connection: &Connection,
        person: &mut Person,
        pairs: &[StoredPair],
        read: Read<'_>,
    ) -> Pushed {
        let (slack_user, opentodo_user) = (&connection.slack_user_id, &connection.opentodo_user_id);
        let mut refused = std::mem::take(&mut person.refused);
        let mut pushed = Pushed::default();
        let pushing = self.push(store, connection, person, pairs, read, &mut refused, &mut pushed);
        let timed = tokio::time::timeout(PASS_TIMEOUT, pushing).await;
        person.refused = refused;
        let verdict = timed.unwrap_or_else(|_| {
            tracing::warn!(%slack_user, %opentodo_user, seconds = PASS_TIMEOUT.as_secs(), "watch given up, too slow");
            pushed.failed = true;
            Verdict::Other
        });
        self.settle(store, connection, person, verdict).await;
        pushed
    }

    /// Reads the tasks `read` names, then sends Slack what they ask for the pairs ([`Fleet::send`]); a failure to
    /// read them is marked in `pushed`.
    #[expect(clippy::too_many_arguments, reason = "the push's inputs and the two records it fills")]
    async fn push(
        &self,
        store: &Store,
        connection: &Connection,
        person: &mut Person,
        pairs: &[StoredPair],
        read: Read<'_>,
        refused: &mut BTreeMap<String, TodoUpdate>,
        pushed: &mut Pushed,
    ) -> Verdict {
        let (slack_user, opentodo_user) = (&connection.slack_user_id, &connection.opentodo_user_id);
        let built = self.sides(person, connection);
        let sides = match built {
            Ok(sides) => sides,
            Err(report) => {
                tracing::warn!(%slack_user, %opentodo_user, error = ?report, "the clients could not start");
                pushed.failed = true;
                return Verdict::Other;
            }
        };
        let fetched = match read {
            Read::All => sides.opentodo.list_tasks().await,
            Read::One(task_id) => sides.opentodo.task(task_id).await.map(|task| task.into_iter().collect()),
        };
        let tasks = match fetched {
            Ok(tasks) => tasks,
            Err(report) => {
                pushed.failed = true;
                if opentodo::dead_token(&report) {
                    return Verdict::Dead { reason: OPENTODO_DEAD, report };
                }
                tracing::warn!(%slack_user, %opentodo_user, error = ?report, "reading the tasks failed; nothing sent");
                return Verdict::Other;
            }
        };
        self.send(store, connection, sides, &tasks, pairs, refused, pushed).await
    }

    /// Sends Slack what `tasks` ask for `pairs`, and remembers each change Slack took. A pair whose task is not in
    /// `tasks` is left alone. An update Slack refused for good goes into `refused` and is not sent again while the
    /// task asks for the same; only the entries of these pairs' to-dos are let go when their task no longer asks for
    /// it. A failure that may pass leaves that to-do to the next round, and a rate limit the rest of these changes
    /// with it. What Slack took and whether a send failed go into `pushed`.
    #[expect(clippy::too_many_arguments, reason = "the push's inputs and the two records it fills")]
    async fn send(
        &self,
        store: &Store,
        connection: &Connection,
        sides: &Sides,
        tasks: &[Task],
        pairs: &[StoredPair],
        refused: &mut BTreeMap<String, TodoUpdate>,
        pushed: &mut Pushed,
    ) -> Verdict {
        let metrics = &self.settings.metrics;
        let (slack_user, opentodo_user) = (&connection.slack_user_id, &connection.opentodo_user_id);
        let paired: Vec<sync::Paired> = pairs
            .iter()
            .map(|pair| {
                sync::Paired {
                    todo_id: pair.todo_id.clone(),
                    task_id: pair.task_id.clone(),
                    memory: Memory { done: pair.memory.done, due: pair.memory.due },
                }
            })
            .collect();
        let (names, memory, sources) = (BTreeMap::new(), BTreeMap::new(), BTreeMap::new());
        // A push is handed its pairs and never lists Slack: no to-do is found gone here, and none is left unread.
        let no_pairs = BTreeMap::new();
        let ctx = sync::Context {
            tz: &self.settings.zone.tz,
            tz_name: &self.settings.zone.name,
            default_time: self.settings.zone.default_time,
            now_ms: Timestamp::now().as_millisecond(),
            names: &names,
            memory: &memory,
            team_id: &connection.slack_team_id,
            sources: &sources,
            app_links: connection.app_links,
            template: &TEMPLATE,
            paired: &no_pairs,
            unread_todos: false,
        };
        let changes = sync::push(tasks, &paired, &ctx);
        // A to-do whose task no longer asks for anything was changed again since Slack refused it: whatever it asks
        // for next is sent. The to-dos of other pairs were not looked at, and keep theirs.
        refused.retain(|todo, _| {
            let looked_at = pairs.iter().any(|pair| pair.todo_id == *todo);
            !looked_at || changes.iter().any(|change| change.todo_id == *todo)
        });
        for change in changes {
            let (todo, task) = (&change.todo_id, &change.task_id);
            let Some(update) = &change.slack else { continue };
            if refused.get(todo) == Some(update) {
                tracing::debug!(%slack_user, %opentodo_user, %todo, %task, "refused by Slack before; not sent again");
                continue;
            }
            if self.settings.dry_run {
                tracing::info!(%slack_user, %opentodo_user, %todo, %task, ?update, "dry run: would update a to-do");
                continue;
            }
            let sent = sides.slack.update(todo, update).await;
            let report = match sent {
                Ok(_) => {
                    tracing::info!(%slack_user, %opentodo_user, %todo, %task, ?update, "to-do updated");
                    metrics.todo_updated();
                    pushed.told = true;
                    refused.remove(todo);
                    None
                }
                Err(report) => Some(report),
            };
            if let Some(report) = report {
                metrics.failed(Failure::TodoUpdate);
                pushed.failed = true;
                if slack::dead_token(&report) {
                    return Verdict::Dead { reason: SLACK_DEAD, report };
                }
                let code = slack::refused(&report).filter(|code| !TRANSIENT_CODES.contains(&code.as_str()));
                let Some(code) = code else {
                    tracing::warn!(
                        %slack_user,
                        %opentodo_user,
                        %todo,
                        %task,
                        error = ?report,
                        "to-do update failed; it waits for the next round",
                    );
                    // A rate limit holds for every to-do, so the rest waits too. Any other failure may be this
                    // to-do's alone: stopping there would hold the person's other changes behind it for good.
                    if rate_limited(&report) {
                        return Verdict::Other;
                    }
                    continue;
                };
                // Remembered, the refused change would read on the next full pass as Slack changing the to-do back,
                // and undo the task; asked again every round, Slack would answer the same and spend the app's quota.
                tracing::warn!(
                    %slack_user,
                    %opentodo_user,
                    %todo,
                    %task,
                    %code,
                    "Slack refused a to-do update; not sent again until the task changes or a full pass",
                );
                refused.insert(todo.clone(), update.clone());
                continue;
            }
            if let Some(memory) = change.remember {
                remember(store, connection, todo, task, PairMemory { done: memory.done, due: memory.due }, None).await;
            }
        }
        Verdict::Other
    }

    /// Counts a dead-token verdict, disabling the connection at the third in a row; any other verdict starts over.
    async fn settle(&self, store: &Store, connection: &Connection, person: &mut Person, verdict: Verdict) {
        let (slack_user, opentodo_user) = (&connection.slack_user_id, &connection.opentodo_user_id);
        let (reason, report) = match verdict {
            Verdict::Other => {
                person.strikes = 0;
                return;
            }
            Verdict::Dead { reason, report } => (reason, report),
        };
        person.strikes = person.strikes.saturating_add(1);
        let strikes = person.strikes;
        if strikes < STRIKES_TO_DISABLE {
            tracing::warn!(
                %slack_user,
                %opentodo_user,
                reason,
                strikes,
                error = ?report,
                "the token was refused; the connection is disabled once three times in a row say so",
            );
            return;
        }
        let disabled = store.disable(connection.id, reason).await;
        match disabled {
            Ok(()) => {
                self.settings.metrics.connection_disabled(reason);
                person.held = None;
                person.strikes = 0;
                tracing::warn!(%slack_user, %opentodo_user, reason, error = ?report, "connection disabled");
            }
            Err(failure) => {
                tracing::warn!(
                    %slack_user,
                    %opentodo_user,
                    reason,
                    error = ?report,
                    disabling = ?failure,
                    "a dead connection could not be disabled; trying again next time",
                );
            }
        }
    }

    fn stamp(&self) {
        self.progress.store(Timestamp::now().as_second(), Ordering::Relaxed);
    }
}

/// Stores one pair's memory, forgetting the pair it `replaces`; a failure is a warning: the pair is learnt again on
/// the next full pass.
async fn remember(
    store: &Store,
    connection: &Connection,
    todo: &str,
    task: &str,
    memory: PairMemory,
    replaces: Option<&str>,
) {
    let stored = store.remember_pair(connection.id, todo, task, memory, replaces).await;
    if let Err(report) = stored {
        let (slack_user, opentodo_user) = (&connection.slack_user_id, &connection.opentodo_user_id);
        tracing::warn!(%slack_user, %opentodo_user, error = ?report, "a memory could not be stored");
    }
}

/// Whether Slack's rate limit is what stopped the work: an HTTP 429, or Slack's code `ratelimited`.
pub fn rate_limited(report: &erris::Report) -> bool {
    report.chain().any(|link| {
        let text = link.as_error().to_string();
        text.contains("HTTP 429") || text.contains("ratelimited")
    })
}

/// Rounds of the watch every `period` until `stop` turns; a round longer than the period is followed by a full
/// period, never by a burst of late ticks.
pub async fn watch(fleet: Arc<Fleet>, store: Store, period: Duration, mut stop: watch::Receiver<bool>) {
    let mut ticker = tokio::time::interval(period);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut running = true;
    while running {
        tokio::select! {
            _ = ticker.tick() => fleet.watch_round(&store).await,
            _ = stop.changed() => running = false,
        }
    }
}
