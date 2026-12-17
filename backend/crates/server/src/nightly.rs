//! The nightly sync: Slack says nothing when a person completes or removes a to-do, so once a night every connected
//! person gets a full pass, which is where the service learns of it.
//!
//! - A round starts at `NIGHTLY_TIME` in `TIMEZONE`. A wall time the clock skips that night starts it at the end of
//!   the gap; one the clock reads twice starts it once, at the first. A restart during a round does not resume it: the
//!   next round is the next night's.
//! - The people go one after another, in the order the connections are listed, each at most
//!   [`PASS_TIME_LIMIT`]. Every request of the round for a page of to-dos, of one person or the next, is
//!   [`PAGE_GAP`] after the one before: the round itself asks at most 40 a minute of the 50 Slack allows on
//!   `todos.list` to the whole app; a Sync a person asks for meanwhile comes on top.
//! - Each pass first keeps the person's snapshot of the night (the date in `TIMEZONE` of the moment the round was
//!   planned for), and the round first drops the snapshots older than [`SNAPSHOT_NIGHTS`] nights.
//! - A pass goes the way of one nobody asked for: no reply, and a message only where a background pass sends one (a
//!   re-import given up). One that fails is not tried again that night; the next person is passed all the same. A
//!   person a follow-up pass already waits for is passed by: that pass is theirs for the night.
//! - With `NIGHTLY_SYNC=show` every pass is only shown; `DRY_RUN=true` makes every pass a dry run whatever
//!   `NIGHTLY_SYNC` says.
//! - On stop the pass in flight finishes within the stop's deadline, and no further person starts.

use crate::commands::Commands;
use crate::config::{Nightly, Zone};
use crate::fleet::PassEnd;
use crate::pass::{Keep, Run};
use erris::prelude::*;
use jiff::tz::{AmbiguousOffset, TimeZone};
use jiff::{Span, Timestamp, civil};
use std::time::Duration;
use store::Store;
use tokio::sync::watch;

/// The shortest time between two requests for a page of to-dos in a round: at most 40 a minute of Slack's 50.
pub const PAGE_GAP: Duration = Duration::from_millis(1500);
/// The longest one person's pass in a round may take: a paced listing of a long list outlasts the limit of a pass a
/// person asks for.
pub const PASS_TIME_LIMIT: Duration = Duration::from_secs(15 * 60);
/// The nights a snapshot is kept: older ones are dropped at the start of a round.
pub const SNAPSHOT_NIGHTS: i64 = 14;

/// What a round came to, for its log line.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Tally {
    /// The connections listed.
    pub people: usize,
    /// Passes that ran to the end.
    pub done: usize,
    /// Passes that ended any other way, and connections that could not be read again.
    pub failed: usize,
}

/// The first moment after `now` at which the wall clock of `tz` reads `time`: strictly after, so at `time` exactly
/// it is the next day's. A wall time the clock skips is the end of the gap; one it reads twice is the first of the
/// two, and the next is then the next day's.
///
/// # Errors
/// The date arithmetic left jiff's range.
pub fn next_at(now: Timestamp, time: civil::Time, tz: &TimeZone) -> erris::Result<Timestamp> {
    let mut day = now.to_zoned(tz.clone()).date();
    // Today's moment is either after `now` or not, and then tomorrow's is: two days always suffice.
    for _ in 0..2 {
        let at = first_moment(day.to_datetime(time), tz)?;
        if at > now {
            return Ok(at);
        }
        day = day.tomorrow().wrap_report("the day after")?;
    }
    Err(erris::report!("no moment after {now} reads {time} in {}", tz.iana_name().unwrap_or("the zone")))
}

/// The first moment the wall clock of `tz` reads `dt`, or, where the clock skips it, the moment it jumps past it.
fn first_moment(dt: civil::DateTime, tz: &TimeZone) -> erris::Result<Timestamp> {
    let ambiguous = tz.to_ambiguous_timestamp(dt);
    match ambiguous.offset() {
        AmbiguousOffset::Gap { after, .. } => {
            // Read with the offset that holds after the jump, `dt` is a moment before it.
            let before_jump = after.to_timestamp(dt).wrap_report(format_args!("{dt} with offset {after}"))?;
            let jump = tz.following(before_jump).next().ok_or_report("the jump over a skipped wall time")?;
            Ok(jump.timestamp())
        }
        AmbiguousOffset::Unambiguous { .. } | AmbiguousOffset::Fold { .. } => {
            ambiguous.earlier().wrap_report(format_args!("the moment of {dt}"))
        }
    }
}

/// Runs a round ([`Commands::start_round`]) at each [`next_at`] of `nightly`'s time in `zone` until `stop` turns,
/// which also cuts the wait; a round in flight is then the stop's ([`Commands::drain`]).
pub async fn run(commands: Commands, nightly: Nightly, zone: Zone, mut stop: watch::Receiver<bool>) {
    // The moment of the last round: the next one is after it, even if the wall clock reads a little behind.
    let mut last = Timestamp::now();
    let mut running = true;
    while running {
        let now = Timestamp::now().max(last);
        let next = next_at(now, nightly.time, &zone.tz);
        let at = match next {
            Ok(at) => at,
            Err(report) => {
                tracing::warn!(error = ?report, "the next nightly sync could not be placed; none runs until a restart");
                return;
            }
        };
        last = at;
        let wait = Duration::try_from(at.duration_since(Timestamp::now())).unwrap_or_default();
        tokio::select! {
            () = tokio::time::sleep(wait) => {
                let ended = commands.start_round(nightly.show, zone.tz.clone(), at);
                tokio::select! {
                    _ = ended => {},
                    _ = stop.changed() => running = false,
                }
            }
            _ = stop.changed() => running = false,
        }
    }
}

/// One round for the night that is the date in `tz` of `at`, the moment it was planned for (not the wall clock when it
/// starts, which a clock stepped back can put on the day before); see the module. `None` when the connections could
/// not be listed: a warning, and no round that night.
pub async fn round(commands: &Commands, show: bool, tz: &TimeZone, at: Timestamp) -> Option<Tally> {
    let started = tokio::time::Instant::now();
    let today = at.to_zoned(tz.clone()).date();
    let night = today.to_string();
    let store = commands.store();
    let dropped = drop_old(store, today).await;
    match dropped {
        Ok(rows) => tracing::debug!(rows, "old snapshots dropped"),
        Err(report) => tracing::warn!(error = ?report, "the old snapshots could not be dropped; the round goes on"),
    }
    let listed = store.active_connections().await;
    let connections = match listed {
        Ok(connections) => connections,
        Err(report) => {
            tracing::warn!(%night, error = ?report, "listing the connections failed; no nightly sync tonight");
            return None;
        }
    };
    let run = Run { show, page_gap: PAGE_GAP, time_limit: PASS_TIME_LIMIT, keep: Some(Keep { store, night: &night }) };
    let mut tally = Tally { people: connections.len(), ..Tally::default() };
    for (at, connection) in connections.iter().enumerate() {
        // The gap after one person's last page is the gap before the next one's first.
        let gap = if at == 0 { Duration::ZERO } else { PAGE_GAP };
        let going = commands.wait_unless_stopping(gap).await;
        if !going {
            tracing::info!(%night, left = connections.len().saturating_sub(at), "stopping: the nightly sync ends here");
            break;
        }
        let end = commands.nightly_pass(connection.id, &run).await;
        match end {
            Some(PassEnd::Done(_)) => tally.done += 1,
            Some(PassEnd::RateLimited | PassEnd::DeadToken | PassEnd::Failed) => tally.failed += 1,
            None => {}
        }
    }
    let Tally { people, done, failed } = tally;
    let seconds = started.elapsed().as_secs();
    tracing::info!(%night, show, people, done, failed, seconds, "nightly sync done");
    commands.metrics().nightly_round_ended(Timestamp::now());
    Some(tally)
}

/// Drops the snapshots of the nights before `today` less [`SNAPSHOT_NIGHTS`]; the rows deleted.
async fn drop_old(store: &Store, today: civil::Date) -> erris::Result<u64> {
    let nights = Span::new().try_days(SNAPSHOT_NIGHTS).wrap_report("the nights a snapshot is kept")?;
    let oldest = today.checked_sub(nights).wrap_report("the oldest night kept")?;
    store.drop_snapshots_before(&oldest.to_string()).await
}
