//! Tests of the nightly sync: when a round starts (pure), and rounds against stateful stand-ins for Slack and
//! OpenTodo and a store of its own (`just test-db`).

use crate::config::{Nightly, Zone};
use crate::nightly::{PAGE_GAP, Tally, next_at, round};
use crate::pass::Reimport;
use crate::test_rig::{Rig, dry_rig, paced_rig, rig, todo, until};
use crate::test_support::{count, requests, sample};
use axum::http::Method;
use erris::be;
use erris::prelude::*;
use jiff::tz::TimeZone;
use jiff::{Span, Timestamp, civil};
use slack::Incoming;
use std::time::{Duration, Instant};
use store::SnapshotTodo;
use tokio::sync::watch;

fn at(text: &str) -> erris::Result<Timestamp> {
    Ok(text.parse::<Timestamp>()?)
}

fn berlin() -> erris::Result<TimeZone> {
    Ok(TimeZone::get("Europe/Berlin")?)
}

/// Before the time, the answer is today's; at the time exactly, and after it, tomorrow's; the time is read on the
/// zone's wall clock, not UTC's. Mutations: `>=` for `>`, UTC used for the zone.
#[test]
fn the_next_round_is_the_first_moment_after_now() -> erris::Result<()> {
    let three = civil::time(3, 0, 0, 0);
    let utc = TimeZone::UTC;
    be::eq!(next_at(at("2026-06-10T01:00:00Z")?, three, &utc)?, at("2026-06-10T03:00:00Z")?)?;
    be::eq!(next_at(at("2026-06-10T03:00:00Z")?, three, &utc)?, at("2026-06-11T03:00:00Z")?)?;
    be::eq!(next_at(at("2026-06-10T05:00:00Z")?, three, &utc)?, at("2026-06-11T03:00:00Z")?)?;
    // 02:00 in Berlin's summer; 03:00 there is 01:00 UTC.
    be::eq!(next_at(at("2026-06-10T00:00:00Z")?, three, &berlin()?)?, at("2026-06-10T01:00:00Z")?)?;
    Ok(())
}

/// Berlin skips 02:00–03:00 on 2026-03-29: a round set at 02:30 starts at the end of the gap, 03:00 CEST, and the
/// next night at 02:30 CEST again. Mutations: the gap an error, the gap read as 03:30 (jiff's compatible choice).
#[test]
fn a_skipped_wall_time_starts_at_the_end_of_the_gap() -> erris::Result<()> {
    let half_two = civil::time(2, 30, 0, 0);
    let tz = berlin()?;
    let gap = next_at(at("2026-03-28T23:00:00Z")?, half_two, &tz)?;
    be::eq!(gap, at("2026-03-29T01:00:00Z")?)?;
    be::eq!(next_at(gap, half_two, &tz)?, at("2026-03-30T00:30:00Z")?)?;
    Ok(())
}

/// Berlin reads 02:00–03:00 twice on 2026-10-25: a round set at 02:30 starts once, at the first (00:30 UTC); asked
/// again from just after it, or from between the two, the answer is the next night's. Mutations: the second
/// occurrence taken, the round run again at the second.
#[test]
fn a_wall_time_read_twice_starts_once_at_the_first() -> erris::Result<()> {
    let half_two = civil::time(2, 30, 0, 0);
    let tz = berlin()?;
    be::eq!(next_at(at("2026-10-24T22:00:00Z")?, half_two, &tz)?, at("2026-10-25T00:30:00Z")?)?;
    let next_night = at("2026-10-26T01:30:00Z")?;
    be::eq!(next_at(at("2026-10-25T00:30:01Z")?, half_two, &tz)?, next_night)?;
    be::eq!(next_at(at("2026-10-25T01:00:00Z")?, half_two, &tz)?, next_night)?;
    Ok(())
}

/// Today's night in UTC, the zone the rounds of these tests run in.
fn today() -> civil::Date {
    Timestamp::now().to_zoned(TimeZone::UTC).date()
}

fn night(days_ago: i64) -> erris::Result<String> {
    Ok(today().checked_sub(Span::new().try_days(days_ago)?)?.to_string())
}

const GAUGE: &str = "todosync_nightly_last_round_timestamp_seconds";

impl Rig {
    /// The Slack users whose to-dos were listed, one entry a page, with when the page was asked for.
    fn pages(&self) -> Vec<(String, Instant)> {
        self.slack_calls("todos.list")
            .into_iter()
            .map(|seen| {
                let user = seen.authorization.as_deref().and_then(|bearer| bearer.strip_prefix("Bearer xoxp-secret-"));
                (user.unwrap_or_default().to_owned(), seen.at)
            })
            .collect()
    }

    fn listed_users(&self) -> Vec<String> {
        self.pages().into_iter().map(|(user, _)| user).collect()
    }

    /// The requests that would change something in OpenTodo or in Slack's to-dos.
    fn writes(&self) -> usize {
        let opentodo = requests(&self.opentodo).into_iter().filter(|seen| seen.method != Method::GET).count();
        opentodo + self.slack_calls("todos.update").len()
    }

    /// The people with a snapshot of tonight.
    async fn kept_tonight(&self) -> erris::Result<Vec<String>> {
        let snapshots = self.store.snapshots(&today().to_string(), None).await?;
        Ok(snapshots.into_iter().map(|snapshot| snapshot.slack_user_id).collect())
    }

    /// The to-dos remembered for connection `id`.
    async fn remembered(&self, id: i64) -> erris::Result<Vec<String>> {
        Ok(self.store.pairs(id).await?.into_iter().map(|pair| pair.todo_id).collect())
    }

    async fn round(&self, show: bool) -> erris::Result<Tally> {
        be::some!(round(&self.commands, show, &TimeZone::UTC, Timestamp::now()).await).track()
    }
}

fn users(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| (*name).to_owned()).collect()
}

/// A sent round passes every active person in the order listed and keeps each one's snapshot of the night, sends
/// what a pass sends and remembers it; a connection disabled after the round listed it is passed by, counted in
/// `people` but neither done nor failed; the gauge goes from 0 to the round's end. Mutations: `keep` not handed on,
/// a disabled connection passed (the connection not read again), the gauge not set.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_round_passes_every_active_person_in_order() -> erris::Result<()> {
    let rig = rig(Duration::ZERO).await?;
    let first = rig.connect("U1", "O1").await?;
    let second = rig.connect("U2", "O2").await?;
    rig.connect("U3", "O3").await?;
    rig.world().todos.push(todo("T1", "pending", "Call Bob", None));
    be::eq!(sample(&rig.metrics, GAUGE)?, Some("0".to_owned()))?;

    let held = rig.fleet.person(second.id).await;
    let commands = rig.commands.clone();
    let running = tokio::spawn(async move { round(&commands, false, &TimeZone::UTC, Timestamp::now()).await });
    be::sure!(until(|| rig.listed_users().len() == 1).await, "U1 was not passed")?;
    rig.store.disable(second.id, "gone").await?;
    drop(held);
    let tally = be::some!(running.await?)?;

    be::eq!(tally, Tally { people: 3, done: 2, failed: 0 })?;
    be::eq!(rig.listed_users(), users(&["U1", "U3"]))?;
    be::eq!(rig.kept_tonight().await?, users(&["U1", "U3"]))?;
    let snapshot = rig.store.snapshots(&today().to_string(), Some("U1")).await?;
    let todos: Vec<SnapshotTodo> = snapshot.into_iter().flat_map(|snapshot| snapshot.todos).collect();
    be::eq!(todos, vec![SnapshotTodo { todo_id: "T1".to_owned(), done: false, due: None }])?;
    be::sure!(rig.writes() > 0, "nothing was sent")?;
    be::eq!(rig.remembered(first.id).await?, users(&["T1"]))?;
    let gauge = be::some!(sample(&rig.metrics, GAUGE)?)?;
    be::sure!(gauge.parse::<i64>()? >= Timestamp::now().as_second() - 60, "{gauge}")?;
    Ok(())
}

/// A shown round lists and keeps every person's snapshot, sends and creates nothing, remembers nothing, and is
/// followed by nothing: a re-import still marked schedules no pass. The round counts its passes done. Mutations:
/// `show` not handed on, a shown pass followed by a delayed one.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_shown_round_sends_nothing_yet_keeps_the_snapshots() -> erris::Result<()> {
    let rig = rig(Duration::ZERO).await?;
    let first = rig.connect("U1", "O1").await?;
    rig.connect("U2", "O2").await?;
    rig.world().todos.push(todo("T1", "pending", "Call Bob", None));
    rig.fleet.person(first.id).await.reimport = Some(Reimport::default());

    be::eq!(rig.round(true).await?, Tally { people: 2, done: 2, failed: 0 })?;
    be::eq!(rig.listed_users(), users(&["U1", "U2"]))?;
    be::eq!(rig.kept_tonight().await?, users(&["U1", "U2"]))?;
    be::eq!(rig.writes(), 0)?;
    be::eq!(count(&rig.pool, "SELECT count(*) FROM pair").await?, 0)?;
    be::sure!(!rig.fleet.person(first.id).await.delayed, "a shown pass scheduled another")?;
    Ok(())
}

/// With `DRY_RUN=true` a round asked to send is a dry run all the same: nothing is sent or remembered, the snapshots
/// are kept. Mutation: the round's `show` overriding the service's dry run.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn the_dry_run_wins_over_a_sent_round() -> erris::Result<()> {
    let rig = dry_rig().await?;
    rig.connect("U1", "O1").await?;
    rig.world().todos.push(todo("T1", "pending", "Call Bob", None));
    be::eq!(rig.round(false).await?, Tally { people: 1, done: 1, failed: 0 })?;
    be::eq!(rig.writes(), 0)?;
    be::eq!(count(&rig.pool, "SELECT count(*) FROM pair").await?, 0)?;
    be::eq!(rig.kept_tonight().await?, users(&["U1"]))?;
    Ok(())
}

/// Every request for a page of to-dos in a round is at least [`PAGE_GAP`] after the one before: two pages of one
/// person, and the last page of one person and the first of the next. Real time: about five seconds. Mutations: no
/// wait between people, no gap handed to the listing.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_round_paces_every_page() -> erris::Result<()> {
    let rig = rig(Duration::ZERO).await?;
    rig.connect("U1", "O1").await?;
    rig.connect("U2", "O2").await?;
    {
        let mut world = rig.world();
        world.todos.extend([todo("T1", "pending", "Call Bob", None), todo("T2", "pending", "Call Ann", None)]);
        world.page_size = 1;
    }
    be::eq!(rig.round(true).await?, Tally { people: 2, done: 2, failed: 0 })?;
    let pages = rig.pages();
    be::eq!(pages.iter().map(|(user, _)| user.clone()).collect::<Vec<_>>(), users(&["U1", "U1", "U2", "U2"]))?;
    for (before, after) in pages.iter().zip(pages.iter().skip(1)) {
        let apart = after.1.saturating_duration_since(before.1);
        be::sure!(apart >= PAGE_GAP, "{} then {} only {apart:?} apart", before.0, after.0)?;
    }
    Ok(())
}

/// A person whose pass fails (Slack answers their listing with HTTP 500) does not stop the round: the next person is
/// passed, and the failure is counted once and not tried again that night. Mutation: the round ends at the first
/// failure.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_failed_pass_does_not_stop_the_round() -> erris::Result<()> {
    let rig = rig(Duration::ZERO).await?;
    rig.connect("U1", "O1").await?;
    rig.connect("U2", "O2").await?;
    {
        let mut world = rig.world();
        world.todos.push(todo("T1", "pending", "Call Bob", None));
        world.broken_listings.insert("U1".to_owned());
    }
    be::eq!(rig.round(false).await?, Tally { people: 2, done: 1, failed: 1 })?;
    be::eq!(rig.listed_users(), users(&["U1", "U2"]))?;
    be::eq!(rig.kept_tonight().await?, users(&["U2"]))?;
    Ok(())
}

/// A round first drops the snapshots older than 14 nights: one of 15 nights ago is gone, one of 14 stays; a round
/// with nobody connected still sets the gauge. Mutations: off by one either way.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_round_drops_the_snapshots_older_than_fourteen_nights() -> erris::Result<()> {
    let rig = rig(Duration::ZERO).await?;
    let todos = [SnapshotTodo { todo_id: "T1".to_owned(), done: false, due: None }];
    for days_ago in [15, 14] {
        rig.store.keep_snapshot("T1", "U9", &night(days_ago)?, &todos).await?;
    }
    be::eq!(rig.round(false).await?, Tally::default())?;
    be::eq!(rig.store.snapshot_nights(None).await?, vec![night(14)?])?;
    be::sure!(sample(&rig.metrics, GAUGE)? != Some("0".to_owned()), "the gauge was not set")?;
    Ok(())
}

/// The night a round keeps its snapshots under is the date of the moment it was planned for, not of the wall clock
/// when it starts: a round planned for yesterday keeps them under yesterday. Mutation: the night taken from the
/// wall clock (a clock stepped back puts tonight's snapshot on the night before, which already has one).
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_round_keeps_its_snapshots_under_the_night_it_was_planned_for() -> erris::Result<()> {
    let rig = rig(Duration::ZERO).await?;
    rig.connect("U1", "O1").await?;
    rig.world().todos.push(todo("T1", "pending", "Call Bob", None));
    let planned = Timestamp::now().checked_sub(Span::new().hours(24))?;
    be::some!(round(&rig.commands, true, &TimeZone::UTC, planned).await)?;
    let yesterday = planned.to_zoned(TimeZone::UTC).date().to_string();
    let kept = rig.store.snapshots(&yesterday, None).await?;
    be::eq!(kept.into_iter().map(|snapshot| snapshot.slack_user_id).collect::<Vec<_>>(), users(&["U1"]))?;
    be::empty!(rig.kept_tonight().await?)?;
    Ok(())
}

/// A person a follow-up pass already waits for is passed by: that pass is theirs for the night, and the cooldown a
/// pass of the round would start could make it drop itself. Mutation: the follow-up not looked at (the person listed
/// by the round).
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_person_a_follow_up_waits_for_is_passed_by() -> erris::Result<()> {
    let rig = rig(Duration::ZERO).await?;
    let paired = rig.connect("U1", "O1").await?;
    rig.fleet.person(paired.id).await.delayed = true;
    be::eq!(rig.round(true).await?, Tally { people: 1, done: 0, failed: 0 })?;
    be::empty!(rig.pages())?;
    Ok(())
}

/// A person still in their cooldown is passed once it is over: the round's listing comes about the cooldown (1 s)
/// after the one a person asked for, where it would follow at once. Mutation: the cooldown not waited for.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_round_waits_for_the_cooldown() -> erris::Result<()> {
    let cooldown = Duration::from_secs(1);
    let rig = rig(cooldown).await?;
    rig.connect("U1", "O1").await?;
    let shortcut = Incoming::GlobalShortcut {
        callback_id: "sync_all".to_owned(),
        user_id: "U1".to_owned(),
        team_id: "T1".to_owned(),
    };
    // The cooldown starts with the asked pass, after this moment: the nightly listing comes a cooldown after it at
    // the earliest, however long either pass took.
    let before = Instant::now();
    rig.commands.handle(shortcut).await;
    be::eq!(rig.round(true).await?, Tally { people: 1, done: 1, failed: 0 })?;
    let pages = rig.pages();
    be::len!(pages, 2)?;
    let nightly = be::some!(pages.last())?.1;
    let apart = nightly.saturating_duration_since(before);
    be::sure!(apart >= cooldown, "only {apart:?} after the asked pass began")?;
    Ok(())
}

/// A stop during a person's pass lets that pass finish within the stop's deadline, its task made and remembered,
/// and starts no further person: the round is work the stop waits for. Mutations: the round goes on after the stop,
/// the round not waited for by the stop.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_stop_lets_the_pass_in_flight_finish_and_starts_nobody_else() -> erris::Result<()> {
    let rig = paced_rig(Duration::ZERO, Duration::from_millis(300)).await?;
    let first = rig.connect("U1", "O1").await?;
    rig.connect("U2", "O2").await?;
    rig.world().todos.push(todo("T1", "pending", "Call Bob", None));
    let ended = rig.commands.start_round(false, TimeZone::UTC, Timestamp::now());
    be::sure!(until(|| rig.listed_users().len() == 1).await, "U1 was not passed")?;
    rig.commands.drain(Duration::from_secs(10)).await;
    be::eq!(rig.remembered(first.id).await?, users(&["T1"]), "the pass in flight did not finish")?;
    be::eq!(sample(&rig.metrics, "todosync_passes_total{end=\"done\"}")?, Some("1".to_owned()))?;
    be::sure!(tokio::time::timeout(Duration::from_secs(1), ended).await.is_ok(), "the round did not end")?;
    be::eq!(rig.listed_users(), users(&["U1"]))?;
    Ok(())
}

/// The loop waiting for tonight's round ends at the stop, with nothing listed. Mutation: the wait not cut by the
/// stop.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_stop_cuts_the_wait_for_the_next_round() -> erris::Result<()> {
    let rig = rig(Duration::ZERO).await?;
    rig.connect("U1", "O1").await?;
    let soon = Timestamp::now().checked_add(Span::new().try_hours(1)?)?.to_zoned(TimeZone::UTC).time();
    let nightly = Nightly { time: soon, show: true };
    let zone = Zone { tz: TimeZone::UTC, name: "UTC".to_owned(), default_time: civil::time(9, 0, 0, 0) };
    let (stop, stopped) = watch::channel(false);
    let running = tokio::spawn(crate::nightly::run(rig.commands.clone(), nightly, zone, stopped));
    stop.send_replace(true);
    be::sure!(tokio::time::timeout(Duration::from_secs(5), running).await.is_ok(), "the loop did not end")?;
    be::empty!(rig.listed_users())?;
    Ok(())
}
