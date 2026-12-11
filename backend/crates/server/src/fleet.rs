//! The sync loop: every round, one pass for each active connection, one after another.
//!
//! - One person's failure never stops the others: a failed pass is a warning, and the next connection runs.
//! - A token that will never work again (revoked, expired, its account gone) disables its connection with the reason,
//!   so it is not retried every round; the person connects again to resume.
//! - Each connection keeps its own clients and name cache across rounds, rebuilt when either token changes.

use crate::config::Zone;
use crate::pass::{Outcome, Sides};
use erris::prelude::*;
use jiff::Timestamp;
use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;
use store::{Connection, Store};
use tokio::sync::watch;
use tokio::time::MissedTickBehavior;

/// The reasons a connection is disabled with; the person reads them nowhere but ops do, in the database.
const SLACK_DEAD: &str = "Slack token no longer works";
const OPENTODO_DEAD: &str = "OpenTodo token no longer works";

/// What every connection's pass shares.
pub struct Settings {
    pub slack_api_url: String,
    pub opentodo_url: String,
    pub project: String,
    pub field: String,
    pub zone: Zone,
    pub dry_run: bool,
}

/// The passes of every active connection.
pub struct Fleet {
    settings: Settings,
    held: BTreeMap<i64, Held>,
}

/// A connection's clients and the tokens they were built with. No `Debug`: it holds both tokens.
struct Held {
    slack_token: String,
    opentodo_token: String,
    sides: Sides,
}

impl Fleet {
    pub fn new(settings: Settings) -> Self {
        Self { settings, held: BTreeMap::new() }
    }

    /// One round: a pass for each active connection, oldest first. Answers whether the round ran, which a round
    /// with no connection does too; `false` only when the connections could not be listed.
    pub async fn round(&mut self, store: &Store) -> bool {
        let listed = store.active_connections().await;
        let connections = match listed {
            Ok(connections) => connections,
            Err(report) => {
                tracing::warn!(error = ?report, "listing the connections failed; trying again next round");
                return false;
            }
        };
        self.held.retain(|id, _| connections.iter().any(|connection| connection.id == *id));
        for connection in &connections {
            self.pass_one(store, connection).await;
        }
        true
    }

    async fn pass_one(&mut self, store: &Store, connection: &Connection) {
        let (slack_user, opentodo_user) = (&connection.slack_user_id, &connection.opentodo_user_id);
        let built = self.sides_for(connection);
        let sides = match built {
            Ok(sides) => sides,
            Err(report) => {
                tracing::warn!(%slack_user, %opentodo_user, error = ?report, "the clients could not start");
                return;
            }
        };
        let passed = sides.pass().await;
        let report = match passed {
            Ok(outcome) => {
                if outcome == (Outcome { skipped: outcome.skipped, ..Outcome::default() }) {
                    tracing::debug!(%slack_user, %opentodo_user, ?outcome, "pass done, nothing to send");
                } else {
                    tracing::info!(%slack_user, %opentodo_user, ?outcome, "pass done");
                }
                return;
            }
            Err(report) => report,
        };
        let reason = if slack::dead_token(&report) {
            SLACK_DEAD
        } else if opentodo::dead_token(&report) {
            OPENTODO_DEAD
        } else {
            tracing::warn!(%slack_user, %opentodo_user, error = ?report, "pass failed, nothing was sent");
            return;
        };
        let disabled = store.disable(connection.id, reason).await;
        match disabled {
            Ok(()) => {
                self.held.remove(&connection.id);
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
        project_name: settings.project.clone(),
        field_name: settings.field.clone(),
        zone: settings.zone.clone(),
        dry_run: settings.dry_run,
        names: tokio::sync::Mutex::default(),
    };
    Ok(Held { slack_token: connection.slack_token.clone(), opentodo_token: connection.opentodo_token.clone(), sides })
}

/// Rounds every `period` until `stop` turns; a round longer than the period is followed by a full period, never by
/// a burst of late ticks. `last_round` gets the Unix seconds of each completed round.
pub async fn run(
    mut fleet: Fleet,
    store: Store,
    period: Duration,
    last_round: Arc<AtomicI64>,
    mut stop: watch::Receiver<bool>,
) {
    let mut ticker = tokio::time::interval(period);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut running = true;
    while running {
        tokio::select! {
            _ = ticker.tick() => {
                let completed = fleet.round(&store).await;
                if completed {
                    last_round.store(Timestamp::now().as_second(), Ordering::Relaxed);
                }
            },
            _ = stop.changed() => running = false,
        }
    }
}
