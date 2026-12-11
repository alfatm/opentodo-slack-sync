//! What every person's work shares: the full pass on demand, the OpenTodo watch on a timer, and the rules both keep.
//!
//! - Work for one connection never overlaps other work for the same connection: a command, a full pass and a watch
//!   round of one person queue behind each other. Different people run side by side.
//! - A full pass lists the person's Slack to-dos, and Slack counts that listing against the whole app, not the
//!   person: one person's passes start at least the cooldown apart, and the whole service runs one full pass at a
//!   time; the others queue. A pass that takes longer than 3 minutes is given up.
//! - The watch never lists Slack: it reads OpenTodo, which is cheap, and sends Slack only what people changed on
//!   tasks it remembers a to-do for. A person with nothing remembered costs no request.
//! - A token that will never work again (revoked, expired, its account gone) disables its connection with the reason
//!   once three full passes or watch rounds of that person in a row ended so; any other outcome starts the count
//!   over. The counts live in memory: a restart starts them over too.
//! - The readiness time is stamped after each person of a watch round and after the round, one with nobody
//!   included, so a long round does not read as a stalled loop.

use crate::config::Zone;
use crate::pass::{Names, Outcome, Remembered, Sides};
use erris::prelude::*;
use jiff::Timestamp;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, PoisonError};
use std::time::{Duration, Instant};
use store::{Connection, PairMemory, Store, StoredPair};
use sync::Memory;
use tokio::sync::{OwnedMutexGuard, Semaphore, watch};
use tokio::time::MissedTickBehavior;

/// The reasons a connection is disabled with; the person reads them nowhere but ops do, in the database.
const SLACK_DEAD: &str = "Slack token no longer works";
const OPENTODO_DEAD: &str = "OpenTodo token no longer works";
/// Dead-token verdicts in a row before a connection is disabled: one bad answer of a server is no revoked token.
const STRIKES_TO_DISABLE: u32 = 3;
/// The longest one full pass or one person's watch may take; a hung server must not hold the person for good.
const PASS_TIMEOUT: Duration = Duration::from_secs(180);

/// What every connection's work shares.
pub struct Settings {
    pub slack_api_url: String,
    pub opentodo_url: String,
    pub zone: Zone,
    pub dry_run: bool,
    /// The shortest time between the starts of two full passes of one person.
    pub cooldown: Duration,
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
            progress,
            clock,
        }
    }

    pub fn dry_run(&self) -> bool {
        self.settings.dry_run
    }

    pub fn names(&self) -> &Names {
        &self.names
    }

    /// Waits until nothing else works for connection `id`, and holds it for the caller until the guard drops.
    pub async fn person(&self, id: i64) -> OwnedMutexGuard<Person> {
        let entry = {
            let mut people = self.people.lock().unwrap_or_else(PoisonError::into_inner);
            Arc::clone(people.entry(id).or_default())
        };
        entry.lock_owned().await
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
            held.slack_token == connection.slack_token && held.opentodo_token == connection.opentodo_token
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
            team_id: connection.slack_team_id.clone(),
            zone: settings.zone.clone(),
            dry_run: settings.dry_run,
            names: Arc::clone(&self.names),
        };
        Ok(Held {
            slack_token: connection.slack_token.clone(),
            opentodo_token: connection.opentodo_token.clone(),
            sides,
        })
    }

    /// One full pass for the person, who must be held by the caller: lists both sides, reconciles, stores what it
    /// remembered and counts a dead token. It waits for any other person's pass to finish first, and the cooldown
    /// runs from the moment it starts. The caller checks [`Fleet::cooldown_left`] before.
    pub async fn full_pass(&self, store: &Store, connection: &Connection, person: &mut Person) -> PassEnd {
        let acquired = self.passes.acquire().await;
        let Some(_permit) = acquired.ok() else {
            tracing::warn!("the full passes were shut down");
            return PassEnd::Failed;
        };
        person.last_pass = Some(self.clock.now());
        let (verdict, end) = self.pass_one(store, connection, person).await;
        self.settle(store, connection, person, verdict).await;
        end
    }

    async fn pass_one(&self, store: &Store, connection: &Connection, person: &mut Person) -> (Verdict, PassEnd) {
        let (slack_user, opentodo_user) = (&connection.slack_user_id, &connection.opentodo_user_id);
        let built = self.sides(person, connection);
        let sides = match built {
            Ok(sides) => sides,
            Err(report) => {
                tracing::warn!(%slack_user, %opentodo_user, error = ?report, "the clients could not start");
                return (Verdict::Other, PassEnd::Failed);
            }
        };
        // Without the memory every pair would take Slack as the truth and undo what was done in OpenTodo since the
        // last pass: a pass that cannot read it is not run.
        let loaded = store.pair_memories(connection.id).await;
        let memory: BTreeMap<String, Memory> = match loaded {
            Ok(pairs) => {
                pairs.into_iter().map(|(todo, pair)| (todo, Memory { done: pair.done, due: pair.due })).collect()
            }
            Err(report) => {
                tracing::warn!(%slack_user, %opentodo_user, error = ?report, "the memory could not be read; no pass");
                return (Verdict::Other, PassEnd::Failed);
            }
        };
        let mut remembered: Vec<Remembered> = Vec::new();
        let timed = tokio::time::timeout(PASS_TIMEOUT, sides.pass(&memory, &mut remembered)).await;
        // Stored whatever became of the pass, a timeout included: each entry is a send that was made. One that
        // cannot be stored is learnt again on the next pass, where the sides already agree.
        for Remembered { todo_id, task_id, memory } in remembered {
            let pair = PairMemory { done: memory.done, due: memory.due };
            remember(store, connection, &todo_id, &task_id, pair).await;
        }
        let Some(passed) = timed.ok() else {
            tracing::warn!(%slack_user, %opentodo_user, seconds = PASS_TIMEOUT.as_secs(), "pass given up, too slow");
            return (Verdict::Other, PassEnd::Failed);
        };
        let report = match passed {
            Ok(outcome) => {
                if outcome == (Outcome { skipped: outcome.skipped, ..Outcome::default() }) {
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
    /// those tasks goes to Slack. When the connections cannot be listed, the round is a warning and stamps nothing.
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
        for connection in &connections {
            let mut person = self.person(connection.id).await;
            self.watch_one(store, connection, &mut person).await;
            self.stamp();
        }
        self.stamp();
    }

    /// Drops the state of connections no longer active that nobody holds: a disabled or replaced connection.
    fn forget_all_but(&self, connections: &[Connection]) {
        let mut people = self.people.lock().unwrap_or_else(PoisonError::into_inner);
        people.retain(|id, person| {
            Arc::strong_count(person) > 1 || connections.iter().any(|connection| connection.id == *id)
        });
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
        let timed = tokio::time::timeout(PASS_TIMEOUT, self.push(store, connection, person, &pairs)).await;
        let verdict = timed.unwrap_or_else(|_| {
            tracing::warn!(%slack_user, %opentodo_user, seconds = PASS_TIMEOUT.as_secs(), "watch given up, too slow");
            Verdict::Other
        });
        self.settle(store, connection, person, verdict).await;
    }

    /// Sends Slack what the person changed on remembered tasks, and remembers each change Slack took or refused for
    /// good. A failure that may pass leaves this person's remaining changes to the next round.
    async fn push(&self, store: &Store, connection: &Connection, person: &mut Person, pairs: &[StoredPair]) -> Verdict {
        let (slack_user, opentodo_user) = (&connection.slack_user_id, &connection.opentodo_user_id);
        let built = self.sides(person, connection);
        let sides = match built {
            Ok(sides) => sides,
            Err(report) => {
                tracing::warn!(%slack_user, %opentodo_user, error = ?report, "the clients could not start");
                return Verdict::Other;
            }
        };
        let listed = sides.opentodo.list_tasks().await;
        let tasks = match listed {
            Ok(tasks) => tasks,
            Err(report) => {
                if opentodo::dead_token(&report) {
                    return Verdict::Dead { reason: OPENTODO_DEAD, report };
                }
                tracing::warn!(%slack_user, %opentodo_user, error = ?report, "listing the tasks failed; no watch");
                return Verdict::Other;
            }
        };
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
        let (names, memory) = (BTreeMap::new(), BTreeMap::new());
        let ctx = sync::Context {
            tz: &self.settings.zone.tz,
            tz_name: &self.settings.zone.name,
            default_time: self.settings.zone.default_time,
            now_ms: Timestamp::now().as_millisecond(),
            names: &names,
            memory: &memory,
            team_id: &connection.slack_team_id,
        };
        for change in sync::push(&tasks, &paired, &ctx) {
            let (todo, task) = (&change.todo_id, &change.task_id);
            let Some(update) = &change.slack else { continue };
            if self.settings.dry_run {
                tracing::info!(%slack_user, %opentodo_user, %todo, %task, ?update, "dry run: would update a to-do");
                continue;
            }
            let sent = sides.slack.update(todo, update).await;
            let report = match sent {
                Ok(_) => {
                    tracing::info!(%slack_user, %opentodo_user, %todo, %task, ?update, "to-do updated");
                    None
                }
                Err(report) => Some(report),
            };
            if let Some(report) = report {
                if slack::dead_token(&report) {
                    return Verdict::Dead { reason: SLACK_DEAD, report };
                }
                let Some(code) = update_refused(&report) else {
                    tracing::warn!(
                        %slack_user,
                        %opentodo_user,
                        %todo,
                        %task,
                        error = ?report,
                        "to-do update failed; this person's changes wait for the next round",
                    );
                    return Verdict::Other;
                };
                // Asked again every round, Slack would answer the same and only spend the app's quota; the next
                // full pass settles the pair.
                tracing::warn!(%slack_user, %opentodo_user, %todo, %task, %code, "Slack refused a to-do update");
            }
            if let Some(memory) = change.remember {
                remember(store, connection, todo, task, PairMemory { done: memory.done, due: memory.due }).await;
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

/// Stores one pair's memory; a failure is a warning: the pair is learnt again on the next full pass.
async fn remember(store: &Store, connection: &Connection, todo: &str, task: &str, memory: PairMemory) {
    let stored = store.remember_pair(connection.id, todo, task, memory).await;
    if let Err(report) = stored {
        let (slack_user, opentodo_user) = (&connection.slack_user_id, &connection.opentodo_user_id);
        tracing::warn!(%slack_user, %opentodo_user, error = ?report, "a memory could not be stored");
    }
}

/// Slack's code when `report` is Slack answering `todos.update` with `ok: false`: Slack read the change and said no,
/// so it would say no again. `None` for a failure that may pass: no answer, an HTTP error status, a rate limit.
fn update_refused(report: &erris::Report) -> Option<String> {
    report.chain().find_map(|link| {
        let text = link.as_error().to_string();
        text.strip_prefix("todos.update answered ").map(str::to_owned)
    })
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
