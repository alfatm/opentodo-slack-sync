//! The sync loop: every round, one pass for each active connection, one after another.
//!
//! - One person's failure never stops the others: a failed pass is a warning, and the next connection runs. A pass
//!   that takes longer than 3 minutes is given up the same way.
//! - A token that will never work again (revoked, expired, its account gone) disables its connection with the reason
//!   once three rounds in a row ended its pass so, and it is no longer retried; the person connects again to resume.
//!   Any other outcome of a pass starts the count over. The counts live in memory: a restart starts them over too.
//! - A round in which every connection tried, at least two, had its token refused is an outage of Slack or
//!   OpenTodo, not everyone revoking at once: nobody's count moves, and one warning says so.
//! - The readiness time is stamped after each pass, so a long round of many people does not read as a stalled loop.
//! - Each connection keeps its own clients and name cache across rounds, rebuilt when either token changes.

use crate::config::Zone;
use crate::pass::{Outcome, Remembered, Sides};
use erris::prelude::*;
use jiff::Timestamp;
use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;
use store::{Connection, PairMemory, Store};
use sync::Memory;
use tokio::sync::watch;
use tokio::time::MissedTickBehavior;

/// The reasons a connection is disabled with; the person reads them nowhere but ops do, in the database.
const SLACK_DEAD: &str = "Slack token no longer works";
const OPENTODO_DEAD: &str = "OpenTodo token no longer works";
/// Rounds in a row a connection's token must be refused before the connection is disabled: one bad answer of a
/// server is no revoked token.
const STRIKES_TO_DISABLE: u32 = 3;
/// The longest one pass may take; a hung server must not stall everyone after it.
const PASS_TIMEOUT: Duration = Duration::from_secs(180);

/// What every connection's pass shares.
pub struct Settings {
    pub slack_api_url: String,
    pub opentodo_url: String,
    pub zone: Zone,
    pub dry_run: bool,
}

/// The passes of every active connection.
pub struct Fleet {
    settings: Settings,
    held: BTreeMap<i64, Held>,
    /// Rounds in a row each connection's token was refused; a connection with none is absent.
    strikes: BTreeMap<i64, u32>,
    /// Unix seconds of the last finished pass or round, which `/readyz` reads.
    progress: Arc<AtomicI64>,
}

/// A connection's clients and the tokens they were built with. No `Debug`: it holds both tokens.
struct Held {
    slack_token: String,
    opentodo_token: String,
    sides: Sides,
}

/// How a pass ended, as far as disabling goes.
enum Verdict {
    /// Done, failed for a reason that may pass, timed out, or its clients could not start.
    Other,
    /// Slack or OpenTodo refused the token as dead, with the reason a disable keeps.
    Dead { reason: &'static str, report: erris::Report },
}

impl Fleet {
    /// `progress` gets the Unix seconds of each finished pass and round.
    pub fn new(settings: Settings, progress: Arc<AtomicI64>) -> Self {
        Self { settings, held: BTreeMap::new(), strikes: BTreeMap::new(), progress }
    }

    /// One round: a pass for each active connection, oldest first, then the dead-token verdicts are counted. When the
    /// connections cannot be listed, the round is a warning and stamps nothing.
    pub async fn round(&mut self, store: &Store) {
        let listed = store.active_connections().await;
        let connections = match listed {
            Ok(connections) => connections,
            Err(report) => {
                tracing::warn!(error = ?report, "listing the connections failed; trying again next round");
                return;
            }
        };
        self.held.retain(|id, _| connections.iter().any(|connection| connection.id == *id));
        self.strikes.retain(|id, _| connections.iter().any(|connection| connection.id == *id));
        let mut dead = Vec::new();
        for connection in &connections {
            let verdict = self.pass_one(store, connection).await;
            self.stamp();
            match verdict {
                Verdict::Other => {
                    self.strikes.remove(&connection.id);
                }
                Verdict::Dead { reason, report } => dead.push((connection, reason, report)),
            }
        }
        if dead.len() >= 2 && dead.len() == connections.len() {
            let first = dead.first().map(|(_, _, report)| report);
            tracing::warn!(
                connections = dead.len(),
                first_error = ?first,
                "every connection's token was refused this round: an outage, nobody is closer to being disabled",
            );
        } else {
            for (connection, reason, report) in dead {
                self.strike(store, connection, reason, &report).await;
            }
        }
        self.stamp();
    }

    fn stamp(&self) {
        self.progress.store(Timestamp::now().as_second(), Ordering::Relaxed);
    }

    async fn pass_one(&mut self, store: &Store, connection: &Connection) -> Verdict {
        let (slack_user, opentodo_user) = (&connection.slack_user_id, &connection.opentodo_user_id);
        let built = self.sides_for(connection);
        let sides = match built {
            Ok(sides) => sides,
            Err(report) => {
                tracing::warn!(%slack_user, %opentodo_user, error = ?report, "the clients could not start");
                return Verdict::Other;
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
                return Verdict::Other;
            }
        };
        let mut remembered: Vec<Remembered> = Vec::new();
        let timed = tokio::time::timeout(PASS_TIMEOUT, sides.pass(&memory, &mut remembered)).await;
        // Stored whatever became of the pass, a timeout included: each entry is a send that was made. One that
        // cannot be stored is learnt again on the next pass, where the sides already agree.
        for Remembered { todo_id, task_id, memory } in remembered {
            let pair = PairMemory { done: memory.done, due: memory.due };
            let stored = store.remember_pair(connection.id, &todo_id, &task_id, pair).await;
            if let Err(report) = stored {
                tracing::warn!(%slack_user, %opentodo_user, error = ?report, "a memory could not be stored");
            }
        }
        let Some(passed) = timed.ok() else {
            tracing::warn!(%slack_user, %opentodo_user, seconds = PASS_TIMEOUT.as_secs(), "pass given up, too slow");
            return Verdict::Other;
        };
        let report = match passed {
            Ok(outcome) => {
                if outcome == (Outcome { skipped: outcome.skipped, ..Outcome::default() }) {
                    tracing::debug!(%slack_user, %opentodo_user, ?outcome, "pass done, nothing to send");
                } else {
                    tracing::info!(%slack_user, %opentodo_user, ?outcome, "pass done");
                }
                return Verdict::Other;
            }
            Err(report) => report,
        };
        if slack::dead_token(&report) {
            return Verdict::Dead { reason: SLACK_DEAD, report };
        }
        if opentodo::dead_token(&report) {
            return Verdict::Dead { reason: OPENTODO_DEAD, report };
        }
        tracing::warn!(%slack_user, %opentodo_user, error = ?report, "pass failed, nothing was sent");
        Verdict::Other
    }

    /// Counts one more round of a refused token, and disables the connection at the third in a row.
    async fn strike(&mut self, store: &Store, connection: &Connection, reason: &str, report: &erris::Report) {
        let (slack_user, opentodo_user) = (&connection.slack_user_id, &connection.opentodo_user_id);
        let count = self.strikes.entry(connection.id).or_default();
        *count = count.saturating_add(1);
        let strikes = *count;
        if strikes < STRIKES_TO_DISABLE {
            tracing::warn!(
                %slack_user,
                %opentodo_user,
                reason,
                strikes,
                error = ?report,
                "the token was refused; the connection is disabled once three rounds in a row say so",
            );
            return;
        }
        let disabled = store.disable(connection.id, reason).await;
        match disabled {
            Ok(()) => {
                self.held.remove(&connection.id);
                self.strikes.remove(&connection.id);
                tracing::warn!(%slack_user, %opentodo_user, reason, error = ?report, "connection disabled");
            }
            Err(failure) => {
                tracing::warn!(
                    %slack_user,
                    %opentodo_user,
                    reason,
                    error = ?report,
                    disabling = ?failure,
                    "a dead connection could not be disabled; trying again next round",
                );
            }
        }
    }

    /// The connection's clients, kept from the last round unless a token changed.
    fn sides_for(&mut self, connection: &Connection) -> erris::Result<&Sides> {
        let held = match self.held.entry(connection.id) {
            Entry::Occupied(mut entry) => {
                let current = entry.get().slack_token == connection.slack_token
                    && entry.get().opentodo_token == connection.opentodo_token;
                if !current {
                    entry.insert(build(&self.settings, connection)?);
                }
                entry.into_mut()
            }
            Entry::Vacant(entry) => entry.insert(build(&self.settings, connection)?),
        };
        Ok(&held.sides)
    }
}

fn build(settings: &Settings, connection: &Connection) -> erris::Result<Held> {
    let sides = Sides {
        slack: slack::Client::new(&settings.slack_api_url, &connection.slack_token)?,
        opentodo: opentodo::Client::new(&settings.opentodo_url, &connection.opentodo_token)?,
        team_id: connection.slack_team_id.clone(),
        zone: settings.zone.clone(),
        dry_run: settings.dry_run,
        names: tokio::sync::Mutex::default(),
    };
    Ok(Held { slack_token: connection.slack_token.clone(), opentodo_token: connection.opentodo_token.clone(), sides })
}

/// Rounds every `period` until `stop` turns; a round longer than the period is followed by a full period, never by
/// a burst of late ticks.
pub async fn run(mut fleet: Fleet, store: Store, period: Duration, mut stop: watch::Receiver<bool>) {
    let mut ticker = tokio::time::interval(period);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut running = true;
    while running {
        tokio::select! {
            _ = ticker.tick() => fleet.round(&store).await,
            _ = stop.changed() => running = false,
        }
    }
}
