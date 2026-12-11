//! Tests of the sync round against stand-ins for Slack and OpenTodo and a store of its own (`just test-db`).

use crate::config::Zone;
use crate::fleet::{Fleet, Settings};
use crate::test_support::{Log, Seen, fresh_store, requests, stand_in};
use axum::http::StatusCode;
use erris::be;
use erris::prelude::*;
use jiff::civil;
use jiff::tz::TimeZone;
use serde_json::{Value, json};
use sqlx::PgPool;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicU8, Ordering};
use store::{NewConnection, Store};

const REVOKED: &str = "xoxp-revoked-secret";
const LIVE: &str = "xoxp-live-secret";
const CHANGING: &str = "xoxp-changing-secret";
/// The token of a person with one pending to-do, `T1`, whose task `k1` is completed in OpenTodo's Inbox.
const PAIRED: &str = "xoxp-paired-secret";

/// What Slack answers the `CHANGING` token, set by the test between rounds.
const ANSWER_REVOKED: u8 = 0;
const ANSWER_LISTING: u8 = 1;
const ANSWER_OUTAGE: u8 = 2;

fn bearer(seen: &Seen, token: &str) -> bool {
    seen.authorization.as_deref() == Some(format!("Bearer {token}").as_str())
}

/// Slack: `todos.list` refuses the revoked token as Slack does and lists nothing for any other; the `CHANGING` token
/// gets what `changing` says: refused as revoked, listed, or HTTP 500.
fn slack_script(changing: Arc<AtomicU8>) -> impl Fn(&Seen) -> (StatusCode, Value) + Send + Sync + 'static {
    move |seen: &Seen| {
        let todo =
            json!({ "id": "T1", "title": "Call Bob", "status": "pending", "date_created": 1, "source_type": "manual" });
        if bearer(seen, PAIRED) && seen.path.ends_with("/todos.update") {
            return (StatusCode::OK, json!({ "ok": true, "todo": todo }));
        }
        if bearer(seen, PAIRED) && seen.path.ends_with("/todos.list") {
            return (StatusCode::OK, json!({ "ok": true, "todos": [todo] }));
        }
        if !seen.path.ends_with("/todos.list") {
            return (StatusCode::NOT_FOUND, json!({ "ok": false, "error": "unknown_method" }));
        }
        let revoked = (StatusCode::OK, json!({ "ok": false, "error": "token_revoked" }));
        let listing = (StatusCode::OK, json!({ "ok": true, "todos": [], "response_metadata": { "next_cursor": "" } }));
        if bearer(seen, REVOKED) {
            return revoked;
        }
        if bearer(seen, CHANGING) {
            return match changing.load(Ordering::SeqCst) {
                ANSWER_REVOKED => revoked,
                ANSWER_LISTING => listing,
                _ => (StatusCode::INTERNAL_SERVER_ERROR, json!({ "ok": false })),
            };
        }
        listing
    }
}

/// OpenTodo: a token of an account named `O_DEAD…` is refused with 401; the others have no tasks.
fn opentodo_script(seen: &Seen) -> (StatusCode, Value) {
    if seen.authorization.as_deref().is_some_and(|value| value.contains("O_DEAD")) {
        return (StatusCode::UNAUTHORIZED, json!({ "error": { "code": "unauthorized", "message": "bad token" } }));
    }
    let paired = json!({
        "id": "k1", "title": "Call Bob", "created_at": 1, "completed_at": 5,
        "origin": { "kind": "import", "provider": "slack", "id": "T1" }
    });
    if seen.authorization.as_deref().is_some_and(|value| value.contains("O_PAIRED")) {
        return match seen.path.as_str() {
            "/api/v1/tasks" => (StatusCode::OK, json!({ "tasks": [paired] })),
            "/api/v1/tasks/k1" => (StatusCode::OK, paired),
            _ => (StatusCode::NOT_FOUND, json!({ "error": { "code": "not_found", "message": "no route" } })),
        };
    }
    match seen.path.as_str() {
        "/api/v1/tasks" => (StatusCode::OK, json!({ "tasks": [] })),
        _ => (StatusCode::NOT_FOUND, json!({ "error": { "code": "not_found", "message": "no route" } })),
    }
}

fn connection(slack_user: &str, opentodo_user: &str, slack_token: &str) -> NewConnection {
    NewConnection {
        slack_user_id: slack_user.to_owned(),
        slack_team_id: "T1".to_owned(),
        slack_token: slack_token.to_owned(),
        opentodo_user_id: opentodo_user.to_owned(),
        opentodo_token: format!("ot-secret-{opentodo_user}"),
    }
}

/// A fresh store, a fleet against the stand-ins, the stand-ins' logs, what Slack answers the `CHANGING` token, and
/// the fleet's readiness stamp.
struct Rig {
    store: Store,
    pool: PgPool,
    fleet: Fleet,
    slack: Log,
    opentodo: Log,
    changing: Arc<AtomicU8>,
    progress: Arc<AtomicI64>,
}

async fn rig() -> erris::Result<Rig> {
    let (store, pool) = fresh_store().await?;
    let changing = Arc::new(AtomicU8::new(ANSWER_REVOKED));
    let (slack_base, slack) = stand_in(slack_script(Arc::clone(&changing))).await?;
    let (opentodo_base, opentodo) = stand_in(opentodo_script).await?;
    let progress = Arc::new(AtomicI64::new(0));
    let fleet = Fleet::new(
        Settings {
            slack_api_url: format!("{slack_base}/api"),
            opentodo_url: opentodo_base,
            zone: Zone { tz: TimeZone::UTC, name: "UTC".to_owned(), default_time: civil::time(9, 0, 0, 0) },
            dry_run: false,
        },
        Arc::clone(&progress),
    );
    Ok(Rig { store, pool, fleet, slack, opentodo, changing, progress })
}

impl Rig {
    async fn rounds(&mut self, count: usize) {
        for _ in 0..count {
            self.fleet.round(&self.store).await;
        }
    }

    async fn active(&self) -> erris::Result<Vec<i64>> {
        Ok(self.store.active_connections().await?.into_iter().map(|c| c.id).collect())
    }

    async fn reason(&self, id: i64) -> erris::Result<Option<String>> {
        let (reason,): (Option<String>,) = sqlx::query_as("SELECT disabled_reason FROM connection WHERE id = $1")
            .bind(id)
            .fetch_one(&self.pool)
            .await?;
        Ok(reason)
    }

    fn listings(&self, token: &str) -> usize {
        requests(&self.slack).iter().filter(|seen| bearer(seen, token)).count()
    }
}

/// A revoked Slack token keeps its connection through two rounds and disables it with the reason in the third, after
/// which it is not tried again; each round stamps the readiness time. Mutations: a single refusal disabling, the
/// count never reaching the limit, the wrong reason, a disabled connection passed again, no readiness stamp.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_dead_slack_token_disables_its_connection_in_the_third_round() -> erris::Result<()> {
    let mut rig = rig().await?;
    let only = rig.store.upsert_connection(&connection("U1", "O1", REVOKED)).await?;
    rig.rounds(2).await;
    be::sure!(rig.progress.load(Ordering::Relaxed) > 0, "a round stamped no readiness time")?;
    be::eq!(rig.active().await?, vec![only.id])?;
    be::eq!(rig.reason(only.id).await?, None)?;
    rig.rounds(1).await;
    be::empty!(rig.active().await?)?;
    be::eq!(rig.reason(only.id).await?.as_deref(), Some("Slack token no longer works"))?;
    be::eq!(rig.listings(REVOKED), 3)?;
    rig.rounds(1).await;
    be::eq!(rig.listings(REVOKED), 3)?;
    Ok(())
}

/// A listing, and a failure that may pass, between refusals start the count over: two refusals, a success, two
/// refusals, an HTTP 500, two refusals leave the connection active; the next refusal, the third in a row, disables
/// it. Mutations: the count kept across a success or a passing failure, the count reset by a refusal.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn any_other_outcome_starts_the_count_over() -> erris::Result<()> {
    let mut rig = rig().await?;
    let only = rig.store.upsert_connection(&connection("U1", "O1", CHANGING)).await?;
    for answer in [ANSWER_REVOKED, ANSWER_REVOKED, ANSWER_LISTING, ANSWER_REVOKED, ANSWER_REVOKED, ANSWER_OUTAGE] {
        rig.changing.store(answer, Ordering::SeqCst);
        rig.rounds(1).await;
    }
    rig.changing.store(ANSWER_REVOKED, Ordering::SeqCst);
    rig.rounds(2).await;
    be::eq!(rig.active().await?, vec![only.id])?;
    rig.rounds(1).await;
    be::empty!(rig.active().await?)?;
    be::eq!(rig.listings(CHANGING), 9)?;
    Ok(())
}

/// Every connection refused by OpenTodo with 401, round after round, is an outage: after five rounds both are still
/// active and still tried. Mutations: the outage rule dropped, the count advanced in an outage round, the rule asking
/// fewer than every connection.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn everyone_refused_at_once_is_an_outage() -> erris::Result<()> {
    let mut rig = rig().await?;
    let first = rig.store.upsert_connection(&connection("U1", "O_DEAD1", LIVE)).await?;
    let second = rig.store.upsert_connection(&connection("U2", "O_DEAD2", REVOKED)).await?;
    rig.rounds(5).await;
    be::eq!(rig.active().await?, vec![first.id, second.id])?;
    let tasks_asked = requests(&rig.opentodo).iter().filter(|seen| seen.path == "/api/v1/tasks").count();
    be::eq!(tasks_asked, 10)?;
    Ok(())
}

/// Of two connections, only the one OpenTodo refuses is disabled, in its third round, with OpenTodo's reason; the
/// other syncs in every round, before and after. Mutations: one dead connection read as an outage, the live one
/// counted or disabled, the OpenTodo verdict not counted, the wrong reason.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn only_the_dead_connection_is_disabled() -> erris::Result<()> {
    let mut rig = rig().await?;
    let dead = rig.store.upsert_connection(&connection("U1", "O_DEAD1", REVOKED)).await?;
    let live = rig.store.upsert_connection(&connection("U2", "O2", LIVE)).await?;
    rig.rounds(2).await;
    be::eq!(rig.active().await?, vec![dead.id, live.id])?;
    rig.rounds(1).await;
    be::eq!(rig.active().await?, vec![live.id])?;
    be::eq!(rig.reason(dead.id).await?.as_deref(), Some("OpenTodo token no longer works"))?;
    rig.rounds(1).await;
    be::eq!(rig.listings(LIVE), 4)?;
    let dead_asked = requests(&rig.opentodo)
        .iter()
        .filter(|seen| seen.authorization.as_deref().is_some_and(|value| value.contains("O_DEAD1")))
        .count();
    be::eq!(dead_asked, 3)?;
    Ok(())
}

/// The memory of a pass is stored and read by the next one. The stand-ins never change: the to-do stays pending
/// and its task, in the Inbox, stays completed. The first pass has no memory, takes Slack as the truth and reopens
/// the task; the second remembers that Slack said pending, so the completed task reads as completed in OpenTodo and
/// goes to Slack. Mutations: the memory not stored or not loaded (every pass would reopen the task again, undoing
/// what the person did in OpenTodo, and Slack would never hear of it), the memory of another connection read.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_pass_remembers_what_slack_said_for_the_next_one() -> erris::Result<()> {
    let mut rig = rig().await?;
    let other = rig.store.upsert_connection(&connection("U2", "O2", LIVE)).await?;
    let paired = rig.store.upsert_connection(&connection("U1", "O_PAIRED", PAIRED)).await?;
    let patches = |rig: &Rig| requests(&rig.opentodo).iter().filter(|seen| seen.path == "/api/v1/tasks/k1").count();
    let updates = |rig: &Rig| requests(&rig.slack).iter().filter(|seen| seen.path.ends_with("/todos.update")).count();

    rig.rounds(1).await;
    be::eq!((patches(&rig), updates(&rig)), (1, 0))?;
    let remembered = rig.store.pair_memories(paired.id).await?;
    be::eq!(remembered.get("T1").map(|pair| (pair.done, pair.due)), Some((false, None)))?;
    be::sure!(rig.store.pair_memories(other.id).await?.is_empty())?;

    rig.rounds(1).await;
    be::eq!((patches(&rig), updates(&rig)), (1, 1))?;
    let remembered = rig.store.pair_memories(paired.id).await?;
    be::eq!(remembered.get("T1").map(|pair| pair.done), Some(true))?;
    Ok(())
}
