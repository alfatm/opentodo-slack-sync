//! Tests of the sync round against stand-ins for Slack and OpenTodo and a store of its own (`just test-db`).

use crate::config::Zone;
use crate::fleet::{Fleet, Settings};
use crate::test_support::{Seen, fresh_store, requests, stand_in};
use axum::http::StatusCode;
use erris::be;
use erris::prelude::*;
use jiff::civil;
use jiff::tz::TimeZone;
use serde_json::{Value, json};
use store::NewConnection;

const REVOKED: &str = "xoxp-revoked-secret";
const LIVE: &str = "xoxp-live-secret";
const FLAKY: &str = "xoxp-flaky-secret";

fn bearer(seen: &Seen, token: &str) -> bool {
    seen.authorization.as_deref() == Some(format!("Bearer {token}").as_str())
}

/// Slack: `todos.list` refuses the revoked token as Slack does, fails with HTTP 500 for the flaky one and lists nothing
/// for the live one.
fn slack_script(seen: &Seen) -> (StatusCode, Value) {
    if !seen.path.ends_with("/todos.list") {
        return (StatusCode::NOT_FOUND, json!({ "ok": false, "error": "unknown_method" }));
    }
    if bearer(seen, REVOKED) {
        return (StatusCode::OK, json!({ "ok": false, "error": "token_revoked" }));
    }
    if bearer(seen, FLAKY) {
        return (StatusCode::INTERNAL_SERVER_ERROR, json!({ "ok": false }));
    }
    (StatusCode::OK, json!({ "ok": true, "todos": [], "response_metadata": { "next_cursor": "" } }))
}

/// OpenTodo: the project and the field exist, and there are no tasks.
fn opentodo_script(seen: &Seen) -> (StatusCode, Value) {
    match seen.path.as_str() {
        "/api/v1/projects" => {
            (
                StatusCode::OK,
                json!({ "projects": [{ "id": "P1", "name": "Slack", "deleted_at": null, "created_at": 1 }] }),
            )
        }
        "/api/v1/fields" => {
            (
                StatusCode::OK,
                json!({ "fields": [{
                "id": "F1", "name": "Slack sync", "type": "text", "workspace_id": "*",
                "project_id": null, "deleted_at": null, "created_at": 1,
            }] }),
            )
        }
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

/// Of three connections, the first one's Slack token is revoked: the round disables it with the reason and still
/// syncs the second; the third, whose Slack fails with HTTP 500, stays active; the next round passes the second
/// and the third only. Mutations: a pass error stopping the round, the dead token only warned about, every failure
/// read as a dead token, the wrong reason, a disabled connection passed again.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_dead_slack_token_disables_its_connection_only() -> erris::Result<()> {
    let (store, pool) = fresh_store().await?;
    let (slack_base, slack) = stand_in(slack_script).await?;
    let (opentodo_base, opentodo) = stand_in(opentodo_script).await?;
    let first = store.upsert_connection(&connection("U1", "O1", REVOKED)).await?;
    let second = store.upsert_connection(&connection("U2", "O2", LIVE)).await?;
    let third = store.upsert_connection(&connection("U3", "O3", FLAKY)).await?;
    let mut fleet = Fleet::new(Settings {
        slack_api_url: format!("{slack_base}/api"),
        opentodo_url: opentodo_base,
        project: "Slack".to_owned(),
        field: "Slack sync".to_owned(),
        zone: Zone { tz: TimeZone::UTC, name: "UTC".to_owned(), default_time: civil::time(9, 0, 0, 0) },
        dry_run: false,
    });

    be::sure!(fleet.round(&store).await, "the first round did not complete")?;
    let listings = |token: &str| requests(&slack).iter().filter(|seen| bearer(seen, token)).count();
    be::eq!(listings(REVOKED), 1)?;
    be::eq!(listings(LIVE), 1)?;
    let tasks_listed = requests(&opentodo).iter().filter(|seen| seen.path == "/api/v1/tasks").count();
    be::eq!(tasks_listed, 1)?;
    let active: Vec<i64> = store.active_connections().await?.into_iter().map(|c| c.id).collect();
    be::eq!(active, vec![second.id, third.id])?;
    let (reason,): (Option<String>,) =
        sqlx::query_as("SELECT disabled_reason FROM connection WHERE id = $1").bind(first.id).fetch_one(&pool).await?;
    be::eq!(reason.as_deref(), Some("Slack token no longer works"))?;

    be::sure!(fleet.round(&store).await, "the second round did not complete")?;
    be::eq!(listings(REVOKED), 1)?;
    be::eq!(listings(LIVE), 2)?;
    be::eq!(listings(FLAKY), 2)?;
    Ok(())
}
