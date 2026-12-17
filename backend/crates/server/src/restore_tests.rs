//! Tests of the `restore` command against a Slack stand-in that lists each person's to-dos by their token and a store
//! of its own (`just test-db`).

use crate::restore::{Restored, restore};
use crate::test_support::{Log, Seen, fresh_store, requests, stand_in};
use axum::http::StatusCode;
use erris::be;
use erris::prelude::*;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};
use store::{NewConnection, SnapshotTodo, Store};

const NIGHT: &str = "2026-12-16";
const DUE: i64 = 1_800_000_000;
const LATER: i64 = 1_800_086_400;

/// A to-do as Slack lists it, made at `1`; `due` is sent as `date_due` when there is one.
fn listed(id: &str, status: &str, due: Option<i64>) -> Value {
    json!({ "id": id, "title": "t", "status": status, "date_created": 1, "date_due": due, "source_type": "manual" })
}

/// [`listed`], a Salesforce task.
fn salesforce(id: &str, status: &str, due: Option<i64>) -> Value {
    json!({ "id": id, "title": "t", "status": status, "date_created": 1, "date_due": due, "source_type": "salesforce_task" })
}

fn kept(id: &str, done: bool, due: Option<i64>) -> SnapshotTodo {
    SnapshotTodo { todo_id: id.to_owned(), done, due }
}

/// One person of a world: their Slack user id, whether they are connected now, their snapshot of [`NIGHT`] and what
/// Slack lists for them now.
struct Person {
    user: &'static str,
    connected: bool,
    snapshot: Vec<SnapshotTodo>,
    list: Vec<Value>,
}

fn person(user: &'static str, snapshot: Vec<SnapshotTodo>, list: Vec<Value>) -> Person {
    Person { user, connected: true, snapshot, list }
}

/// A store holding the people's connections and snapshots, and the Slack stand-in serving their lists.
struct World {
    store: Store,
    api: String,
    log: Log,
    /// When each `todos.update` arrived, in order.
    arrivals: Arc<Mutex<Vec<Instant>>>,
}

/// The person a request is made for, by the token `xoxp-secret-<user>` it carries.
fn asker(seen: &Seen) -> &str {
    seen.authorization.as_deref().and_then(|bearer| bearer.strip_prefix("Bearer xoxp-secret-")).unwrap_or_default()
}

/// Slack refuses the `todos.update` of the to-dos in `refused` with `ok: false`, and takes every other.
async fn world(people: Vec<Person>, refused: &[&'static str]) -> erris::Result<World> {
    let (store, _pool) = fresh_store().await?;
    let mut lists = BTreeMap::new();
    for Person { user, connected, snapshot, list } in people {
        if connected {
            store
                .upsert_connection(&NewConnection {
                    slack_user_id: user.to_owned(),
                    slack_team_id: "T1".to_owned(),
                    slack_token: format!("xoxp-secret-{user}"),
                    opentodo_user_id: format!("O-{user}"),
                    opentodo_token: format!("ot-secret-{user}"),
                })
                .await?;
        }
        store.keep_snapshot("T1", user, NIGHT, &snapshot).await?;
        lists.insert(user.to_owned(), list);
    }
    let refused: BTreeSet<&'static str> = refused.iter().copied().collect();
    let arrivals: Arc<Mutex<Vec<Instant>>> = Arc::default();
    let arrived = Arc::clone(&arrivals);
    let (base, log) = stand_in(move |seen: &Seen| {
        let method = seen.path.rsplit('/').next().unwrap_or_default();
        match method {
            "todos.list" => {
                let todos = lists.get(asker(seen)).cloned().unwrap_or_default();
                (StatusCode::OK, json!({ "ok": true, "todos": todos }))
            }
            "todos.update" => {
                arrived.lock().unwrap_or_else(PoisonError::into_inner).push(Instant::now());
                let id = seen.body.get("todo_id").and_then(Value::as_str).unwrap_or_default();
                if refused.contains(id) {
                    return (StatusCode::OK, json!({ "ok": false, "error": "not_allowed" }));
                }
                (StatusCode::OK, json!({ "ok": true, "todo": listed(id, "pending", None) }))
            }
            _ => (StatusCode::NOT_FOUND, json!({ "ok": false, "error": "unknown_method" })),
        }
    })
    .await?;
    Ok(World { store, api: format!("{base}/api"), log, arrivals })
}

impl World {
    async fn restore(&self, slack_user: Option<&str>, apply: bool) -> erris::Result<Restored> {
        restore(&self.store, &self.api, NIGHT, slack_user, apply, Duration::ZERO).await
    }

    /// The bodies of the `todos.update`s Slack received, in order.
    fn updates(&self) -> Vec<Value> {
        self.calls("todos.update").into_iter().map(|seen| seen.body).collect()
    }

    fn calls(&self, method: &str) -> Vec<Seen> {
        let path = format!("/api/{method}");
        requests(&self.log).into_iter().filter(|seen| seen.path == path).collect()
    }

    /// The people who had a request made for them, each once, in order of first request.
    fn askers(&self) -> Vec<String> {
        let mut askers: Vec<String> = Vec::new();
        for seen in requests(&self.log) {
            let user = asker(&seen).to_owned();
            if !askers.contains(&user) {
                askers.push(user);
            }
        }
        askers
    }
}

/// A snapshot and a list that differ in done and in due: without `apply` Slack is listed and receives no update, and
/// the counts say what would be restored; with `apply`, beside it, Slack receives exactly those updates and the
/// counts are the same. Mutations: `apply` not read (an update sent while only shown, or none sent when applied).
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_restore_only_shows_unless_applied() -> erris::Result<()> {
    let world = world(
        vec![person(
            "U1",
            vec![kept("Td1", true, None), kept("Td2", false, Some(DUE))],
            vec![listed("Td1", "pending", None), listed("Td2", "pending", Some(LATER))],
        )],
        &[],
    )
    .await?;
    let expected = Restored { people: 1, restored: 2, ..Restored::default() };

    be::eq!(world.restore(None, false).await?, expected)?;
    be::len!(world.calls("todos.list"), 1)?;
    be::empty!(world.updates())?;

    be::eq!(world.restore(None, true).await?, expected)?;
    be::eq!(
        world.updates(),
        vec![json!({ "todo_id": "Td1", "status": "completed" }), json!({ "todo_id": "Td2", "date_due": DUE })]
    )?;
    Ok(())
}

/// Each row of the comparison, applied: a to-do as the snapshot has it gets no call (a snoozed one against a not-done
/// snapshot included); a done state that differs sends `status` alone, either way; a due that differs sends
/// `date_due` alone, `0` for a due the snapshot did not have, the snapshot's due for one Slack has cleared since (its
/// `date_due` equal to its creation); a to-do gone from the list counts as gone; a Salesforce task that differs is
/// read only and gets no call; a to-do made since the snapshot is left alone and not counted. Mutations: both fields
/// always sent, `0` not sent for a cleared due, a snoozed to-do read as a difference, a Salesforce task updated, a
/// to-do made since touched or counted.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn each_difference_is_put_back_by_the_field_that_differs() -> erris::Result<()> {
    let world = world(
        vec![person(
            "U1",
            vec![
                kept("Tc1", false, None),
                kept("Tc2", false, Some(DUE)),
                kept("Td1", true, Some(DUE)),
                kept("Td2", false, None),
                kept("Tf1", true, None),
                kept("Tg1", true, None),
                kept("Ts1", false, Some(DUE)),
                kept("Tu1", false, Some(DUE)),
                kept("Tz1", false, None),
            ],
            vec![
                listed("Tc1", "pending", Some(DUE)),
                listed("Tc2", "pending", Some(1)),
                listed("Td1", "pending", Some(DUE)),
                listed("Td2", "completed", None),
                salesforce("Tf1", "pending", None),
                listed("Tn1", "completed", Some(LATER)),
                listed("Ts1", "pending", Some(DUE)),
                listed("Tu1", "pending", Some(LATER)),
                listed("Tz1", "snoozed", None),
            ],
        )],
        &[],
    )
    .await?;

    let restored = world.restore(None, true).await?;

    be::eq!(restored, Restored { people: 1, restored: 5, same: 2, gone: 1, read_only: 1, ..Restored::default() })?;
    be::eq!(
        world.updates(),
        vec![
            json!({ "todo_id": "Tc1", "date_due": 0 }),
            json!({ "todo_id": "Tc2", "date_due": DUE }),
            json!({ "todo_id": "Td1", "status": "completed" }),
            json!({ "todo_id": "Td2", "status": "pending" }),
            json!({ "todo_id": "Tu1", "date_due": DUE }),
        ]
    )?;
    Ok(())
}

/// With one person asked for, only their to-dos are listed and changed: the other person, whose snapshot differs as
/// much, has no request made for them; beside it, without the filter, both are. Mutations: the filter dropped.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn one_person_asked_for_is_the_only_one_restored() -> erris::Result<()> {
    let people = || {
        vec![
            person("U1", vec![kept("Ta1", true, None)], vec![listed("Ta1", "pending", None)]),
            person("U2", vec![kept("Tb1", true, None)], vec![listed("Tb1", "pending", None)]),
        ]
    };
    let one = world(people(), &[]).await?;
    let everybody = world(people(), &[]).await?;

    be::eq!(one.restore(Some("U1"), true).await?, Restored { people: 1, restored: 1, ..Restored::default() })?;
    be::eq!(everybody.restore(None, true).await?, Restored { people: 2, restored: 2, ..Restored::default() })?;

    be::eq!(one.askers(), vec!["U1".to_owned()])?;
    be::eq!(one.updates(), vec![json!({ "todo_id": "Ta1", "status": "completed" })])?;
    be::eq!(everybody.askers(), vec!["U1".to_owned(), "U2".to_owned()])?;
    Ok(())
}

/// A night without a snapshot, or a person without one that night, is an error naming the nights there are, newest
/// first, and Slack is not called; the night that has one, beside it, restores. Mutations: the error an empty
/// success, the nights left out of it.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_night_without_a_snapshot_names_the_nights_there_are() -> erris::Result<()> {
    let world =
        world(vec![person("U1", vec![kept("Ta1", true, None)], vec![listed("Ta1", "pending", None)])], &[]).await?;
    world.store.keep_snapshot("T1", "U1", "2026-12-14", &[kept("Ta1", false, None)]).await?;

    let missing = be::err!(restore(&world.store, &world.api, "2026-12-15", None, true, Duration::ZERO).await)?;
    be::contains!(format!("{missing:?}"), "night 2026-12-15")?;
    be::contains!(format!("{missing:?}"), "2026-12-16, 2026-12-14")?;
    let nobody = be::err!(world.restore(Some("U9"), true).await)?;
    be::contains!(format!("{nobody:?}"), "Slack user U9")?;
    be::contains!(format!("{nobody:?}"), "2026-12-16, 2026-12-14")?;
    be::empty!(requests(&world.log))?;

    be::eq!(world.restore(Some("U1"), true).await?, Restored { people: 1, restored: 1, ..Restored::default() })?;
    Ok(())
}

/// A person of the snapshot not connected now is counted and passed by, and the people after them are restored.
/// Mutations: one missing person ending the run, or counted as restored.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_person_not_connected_now_is_passed_by() -> erris::Result<()> {
    let mut gone = person("U2", vec![kept("Tb1", true, None)], vec![listed("Tb1", "pending", None)]);
    gone.connected = false;
    let world = world(
        vec![
            person("U1", vec![kept("Ta1", true, None)], vec![listed("Ta1", "pending", None)]),
            gone,
            person("U3", vec![kept("Tc1", true, None)], vec![listed("Tc1", "pending", None)]),
        ],
        &[],
    )
    .await?;

    let restored = world.restore(None, true).await?;

    be::eq!(restored, Restored { people: 3, restored: 2, people_failed: 1, ..Restored::default() })?;
    be::eq!(world.askers(), vec!["U1".to_owned(), "U3".to_owned()])?;
    Ok(())
}

/// An update Slack refuses is counted as failed, and the to-dos after it are still restored. Mutations: the first
/// refusal ending the run, a refusal counted as restored.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn an_update_slack_refuses_does_not_stop_the_others() -> erris::Result<()> {
    let world = world(
        vec![person(
            "U1",
            vec![kept("Ta1", true, None), kept("Ta2", true, None), kept("Ta3", true, None)],
            vec![listed("Ta1", "pending", None), listed("Ta2", "pending", None), listed("Ta3", "pending", None)],
        )],
        &["Ta2"],
    )
    .await?;

    let restored = world.restore(None, true).await?;

    be::eq!(restored, Restored { people: 1, restored: 2, failed: 1, ..Restored::default() })?;
    let tried: Vec<Value> = world.updates().iter().filter_map(|body| body.get("todo_id").cloned()).collect();
    be::eq!(tried, vec![json!("Ta1"), json!("Ta2"), json!("Ta3")])?;
    Ok(())
}

/// With `apply`, two updates of one person and the updates of two people arrive at least the gap apart. Mutations:
/// no wait between two updates, no wait between two people.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn applied_updates_are_paced() -> erris::Result<()> {
    let gap = Duration::from_millis(300);
    let world = world(
        vec![
            person(
                "U1",
                vec![kept("Ta1", true, None), kept("Ta2", true, None)],
                vec![listed("Ta1", "pending", None), listed("Ta2", "pending", None)],
            ),
            person("U2", vec![kept("Tb1", true, None)], vec![listed("Tb1", "pending", None)]),
        ],
        &[],
    )
    .await?;

    let restored = restore(&world.store, &world.api, NIGHT, None, true, gap).await?;

    be::eq!(restored, Restored { people: 2, restored: 3, ..Restored::default() })?;
    let arrivals = world.arrivals.lock().unwrap_or_else(PoisonError::into_inner).clone();
    be::len!(arrivals, 3)?;
    for (before, after) in arrivals.iter().zip(arrivals.iter().skip(1)) {
        let apart = after.saturating_duration_since(*before);
        be::sure!(apart >= gap, "two updates arrived {apart:?} apart, less than {gap:?}")?;
    }
    Ok(())
}
