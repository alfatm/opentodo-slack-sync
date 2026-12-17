//! Tests of the `restore` command against a Slack stand-in that lists each person's to-dos by their token and a store
//! of its own (`just test-db`).

use crate::restore::{Restored, restore};
use crate::test_support::{Log, Seen, fresh_store, requests, serve};
use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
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

/// One person of a world: their Slack user id, whether they are connected now (in `T1`), the team of their snapshot
/// of [`NIGHT`], the snapshot, what Slack lists for them now, and whether that listing fails.
struct Person {
    user: &'static str,
    connected: bool,
    snapshot_team: &'static str,
    snapshot: Vec<SnapshotTodo>,
    list: Vec<Value>,
    list_fails: bool,
}

fn person(user: &'static str, snapshot: Vec<SnapshotTodo>, list: Vec<Value>) -> Person {
    Person { user, connected: true, snapshot_team: "T1", snapshot, list, list_fails: false }
}

/// How Slack answers the `todos.update` of one to-do; one not named is taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Update {
    /// `ok: false`, `not_allowed`.
    Refused,
    /// HTTP 429 with `Retry-After: 1` the first time, taken after.
    LimitedOnce,
    /// HTTP 429 with `Retry-After: 300`, longer than the client waits.
    Limited,
}

/// What the stand-in serves and what it saw.
struct Slack {
    lists: BTreeMap<&'static str, Vec<Value>>,
    failing_lists: BTreeSet<&'static str>,
    updates: BTreeMap<&'static str, Update>,
    /// The to-dos whose update was limited once already.
    limited: Mutex<BTreeSet<String>>,
    log: Log,
    /// When each `todos.update` arrived, in order.
    arrivals: Mutex<Vec<Instant>>,
}

/// A store holding the people's connections and snapshots, and the Slack stand-in serving their lists.
struct World {
    store: Store,
    api: String,
    log: Log,
    slack: Arc<Slack>,
}

/// The person a request is made for, by the token `xoxp-secret-<user>` it carries.
fn asker(seen: &Seen) -> &str {
    seen.authorization.as_deref().and_then(|bearer| bearer.strip_prefix("Bearer xoxp-secret-")).unwrap_or_default()
}

fn answer(status: StatusCode, body: &Value) -> Response {
    (status, [("content-type", "application/json")], body.to_string()).into_response()
}

async fn slack_answer(
    State(slack): State<Arc<Slack>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let raw = String::from_utf8_lossy(&body).into_owned();
    let seen = Seen {
        method,
        path: uri.path().to_owned(),
        query: uri.query().map(str::to_owned),
        authorization: headers.get("authorization").and_then(|value| value.to_str().ok()).map(str::to_owned),
        body: serde_json::from_str(&raw).unwrap_or(Value::Null),
        raw,
        at: Instant::now(),
    };
    slack.log.lock().unwrap_or_else(PoisonError::into_inner).push(seen.clone());
    let user = asker(&seen);
    match seen.path.rsplit('/').next().unwrap_or_default() {
        "todos.list" if slack.failing_lists.contains(user) => {
            answer(StatusCode::INTERNAL_SERVER_ERROR, &json!({ "ok": false }))
        }
        "todos.list" => {
            let todos = slack.lists.get(user).cloned().unwrap_or_default();
            answer(StatusCode::OK, &json!({ "ok": true, "todos": todos }))
        }
        "todos.update" => {
            slack.arrivals.lock().unwrap_or_else(PoisonError::into_inner).push(Instant::now());
            let id = seen.body.get("todo_id").and_then(Value::as_str).unwrap_or_default();
            let limited_before = slack.limited.lock().unwrap_or_else(PoisonError::into_inner).contains(id);
            let limited = |wait: &'static str| {
                slack.limited.lock().unwrap_or_else(PoisonError::into_inner).insert(id.to_owned());
                let mut response = answer(StatusCode::TOO_MANY_REQUESTS, &json!({ "ok": false }));
                response.headers_mut().insert("retry-after", axum::http::HeaderValue::from_static(wait));
                response
            };
            match slack.updates.get(id) {
                Some(Update::Refused) => answer(StatusCode::OK, &json!({ "ok": false, "error": "not_allowed" })),
                Some(Update::LimitedOnce) if !limited_before => limited("1"),
                Some(Update::Limited) => limited("300"),
                _ => answer(StatusCode::OK, &json!({ "ok": true, "todo": listed(id, "pending", None) })),
            }
        }
        _ => answer(StatusCode::NOT_FOUND, &json!({ "ok": false, "error": "unknown_method" })),
    }
}

/// Slack answers the `todos.update` of the to-dos in `updates` as named there, and takes every other.
async fn world(people: Vec<Person>, updates: &[(&'static str, Update)]) -> erris::Result<World> {
    let (store, _pool) = fresh_store().await?;
    let mut lists = BTreeMap::new();
    let mut failing_lists = BTreeSet::new();
    for Person { user, connected, snapshot_team, snapshot, list, list_fails } in people {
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
        store.keep_snapshot(snapshot_team, user, NIGHT, &snapshot).await?;
        lists.insert(user, list);
        if list_fails {
            failing_lists.insert(user);
        }
    }
    let log: Log = Arc::default();
    let slack = Arc::new(Slack {
        lists,
        failing_lists,
        updates: updates.iter().copied().collect(),
        limited: Mutex::default(),
        log: Arc::clone(&log),
        arrivals: Mutex::default(),
    });
    let base = serve(Router::new().fallback(slack_answer).with_state(Arc::clone(&slack))).await?;
    Ok(World { store, api: format!("{base}/api"), log, slack })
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

/// A night without a snapshot is an error naming the nights there are, newest first; a person without one that night,
/// an error naming that person's nights only; Slack is not called. The night that has one, beside it, restores.
/// Mutations: the error an empty success, the nights left out of it, everybody's nights named for one person.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_night_without_a_snapshot_names_the_nights_there_are() -> erris::Result<()> {
    let world =
        world(vec![person("U1", vec![kept("Ta1", true, None)], vec![listed("Ta1", "pending", None)])], &[]).await?;
    world.store.keep_snapshot("T1", "U1", "2026-12-14", &[kept("Ta1", false, None)]).await?;
    world.store.keep_snapshot("T1", "U2", "2026-12-13", &[kept("Tb1", false, None)]).await?;

    let missing = be::err!(restore(&world.store, &world.api, "2026-12-15", None, true, Duration::ZERO).await)?;
    be::contains!(format!("{missing:?}"), "night 2026-12-15")?;
    be::contains!(format!("{missing:?}"), "with one: 2026-12-16, 2026-12-14, 2026-12-13")?;
    let theirs = be::err!(world.restore(Some("U2"), true).await)?;
    be::contains!(format!("{theirs:?}"), "Slack user U2")?;
    be::contains!(format!("{theirs:?}"), "with one: 2026-12-13")?;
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
        &[("Ta2", Update::Refused)],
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
    let arrivals = world.slack.arrivals.lock().unwrap_or_else(PoisonError::into_inner).clone();
    be::len!(arrivals, 3)?;
    for (before, after) in arrivals.iter().zip(arrivals.iter().skip(1)) {
        let apart = after.saturating_duration_since(*before);
        be::sure!(apart >= gap, "two updates arrived {apart:?} apart, less than {gap:?}")?;
    }
    Ok(())
}

/// A to-do of the snapshot missing from a listing that held a to-do this build cannot read is `unsure`, and nothing is
/// sent for it; beside it, missing from a listing read whole, it is `gone`. Mutations: the unread count not read (the
/// to-do counted gone), an unsure to-do counted gone or sent an update.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_to_do_missing_from_a_listing_with_unreadable_ones_is_unsure() -> erris::Result<()> {
    let world = world(
        vec![
            person(
                "U1",
                vec![kept("Ta1", true, None), kept("Ta2", true, None)],
                vec![listed("Ta1", "pending", None), listed("Ta2", "archived", None)],
            ),
            person("U2", vec![kept("Tb1", true, None)], vec![]),
        ],
        &[],
    )
    .await?;

    let restored = world.restore(None, true).await?;

    be::eq!(restored, Restored { people: 2, restored: 1, gone: 1, unsure: 1, ..Restored::default() })?;
    be::eq!(world.updates(), vec![json!({ "todo_id": "Ta1", "status": "completed" })])?;
    Ok(())
}

/// A short rate limit on an update is waited out and the same update sent again, and the to-do counts as restored.
/// Mutations: the limited update counted failed and passed by, the update sent through the call that does not wait.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_rate_limited_update_is_waited_out() -> erris::Result<()> {
    let world = world(
        vec![person(
            "U1",
            vec![kept("Ta1", true, None), kept("Ta2", true, None)],
            vec![listed("Ta1", "pending", None), listed("Ta2", "pending", None)],
        )],
        &[("Ta1", Update::LimitedOnce)],
    )
    .await?;

    let restored = world.restore(None, true).await?;

    be::eq!(restored, Restored { people: 1, restored: 2, ..Restored::default() })?;
    let tried: Vec<Value> = world.updates().iter().filter_map(|body| body.get("todo_id").cloned()).collect();
    be::eq!(tried, vec![json!("Ta1"), json!("Ta1"), json!("Ta2")])?;
    Ok(())
}

/// A rate limit that does not lift stops that person: their later to-dos are not sent, the person counts in
/// `people_failed` and not as a failed to-do, and the next person is restored. Mutations: a lasting limit counted as
/// one failed to-do with the person's next to-dos still sent, or ending the whole run.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_rate_limit_that_does_not_lift_stops_the_person() -> erris::Result<()> {
    let world = world(
        vec![
            person(
                "U1",
                vec![kept("Ta1", true, None), kept("Ta2", true, None)],
                vec![listed("Ta1", "pending", None), listed("Ta2", "pending", None)],
            ),
            person("U2", vec![kept("Tb1", true, None)], vec![listed("Tb1", "pending", None)]),
        ],
        &[("Ta1", Update::Limited)],
    )
    .await?;

    let restored = world.restore(None, true).await?;

    be::eq!(restored, Restored { people: 2, restored: 1, people_failed: 1, ..Restored::default() })?;
    let tried: Vec<Value> = world.updates().iter().filter_map(|body| body.get("todo_id").cloned()).collect();
    be::eq!(tried, vec![json!("Ta1"), json!("Tb1")])?;
    Ok(())
}

/// A person connected now in another workspace than their snapshot's is counted and passed by with no request made
/// for them, and the person after them is restored. Mutations: the teams not compared, a mismatch ending the run.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_person_connected_in_another_workspace_is_passed_by() -> erris::Result<()> {
    let mut moved = person("U1", vec![kept("Ta1", true, None)], vec![listed("Ta1", "pending", None)]);
    moved.snapshot_team = "T2";
    let world =
        world(vec![moved, person("U2", vec![kept("Tb1", true, None)], vec![listed("Tb1", "pending", None)])], &[])
            .await?;

    let restored = world.restore(None, true).await?;

    be::eq!(restored, Restored { people: 2, restored: 1, people_failed: 1, ..Restored::default() })?;
    be::eq!(world.askers(), vec!["U2".to_owned()])?;
    Ok(())
}

/// A person whose listing fails is counted and passed by with nothing sent, and the person after them is restored.
/// Mutations: a list failure ending the run, or its person's to-dos sent all the same.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_person_whose_listing_fails_is_passed_by() -> erris::Result<()> {
    let mut failing = person("U1", vec![kept("Ta1", true, None)], vec![listed("Ta1", "pending", None)]);
    failing.list_fails = true;
    let world =
        world(vec![failing, person("U2", vec![kept("Tb1", true, None)], vec![listed("Tb1", "pending", None)])], &[])
            .await?;

    let restored = world.restore(None, true).await?;

    be::eq!(restored, Restored { people: 2, restored: 1, people_failed: 1, ..Restored::default() })?;
    be::eq!(world.updates(), vec![json!({ "todo_id": "Tb1", "status": "completed" })])?;
    Ok(())
}
