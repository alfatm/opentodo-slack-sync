//! Tests of the invitation round against stand-ins for Slack and OpenTodo and a store of its own (`just test-db`).

use crate::invite::{BUTTON, Inviter, MESSAGE};
use crate::test_support::{Log, Seen, fresh_store, requests, stand_in};
use axum::http::StatusCode;
use erris::be;
use erris::prelude::*;
use serde_json::{Value, json};
use sqlx::PgPool;
use std::sync::Arc;
use store::{NewConnection, Store};

const ADMIN_TOKEN: &str = "ot-admin-secret";
const BOT_TOKEN: &str = "xoxb-bot-secret";

/// OpenTodo: with the admin token, five accounts, oldest first: connected, already invited, new, deactivated, and a
/// second new one.
fn opentodo_script(seen: &Seen) -> (StatusCode, Value) {
    let admin = seen.authorization.as_deref() == Some(format!("Bearer {ADMIN_TOKEN}").as_str());
    if seen.path != "/api/v1/users" || !admin {
        return (StatusCode::UNAUTHORIZED, json!({ "error": { "code": "unauthorized", "message": "no" } }));
    }
    let account = |id: &str, status: &str| json!({ "id": id, "email": format!("{id}@example.com"), "name": id, "status": status });
    let users = [
        account("connected", "active"),
        account("invited", "active"),
        account("new", "active"),
        account("gone", "deactivated"),
        account("unknown", "active"),
    ];
    (StatusCode::OK, json!({ "users": users }))
}

/// Slack, as the stand-in for every invitation test: `new@` is `U_NEW`, `unknown@` is nobody, and a message is
/// accepted; with `lookup_fails` every lookup is HTTP 500.
fn slack_script(lookup_fails: bool) -> impl Fn(&Seen) -> (StatusCode, Value) + Send + Sync + 'static {
    move |seen: &Seen| {
        if seen.path.ends_with("/users.lookupByEmail") {
            if lookup_fails {
                return (StatusCode::INTERNAL_SERVER_ERROR, json!({ "ok": false }));
            }
            return match seen.param("email").as_deref() {
                Some("new@example.com") => (StatusCode::OK, json!({ "ok": true, "user": { "id": "U_NEW" } })),
                _ => (StatusCode::OK, json!({ "ok": false, "error": "users_not_found" })),
            };
        }
        if seen.path.ends_with("/chat.postMessage") {
            return (StatusCode::OK, json!({ "ok": true, "channel": "D1", "ts": "1.2" }));
        }
        (StatusCode::NOT_FOUND, json!({ "ok": false, "error": "unknown_method" }))
    }
}

/// A store holding one connected and one invited account, an inviter against the stand-ins, and Slack's log.
async fn setup(lookup_fails: bool, dry_run: bool) -> erris::Result<(Store, PgPool, Inviter, Log)> {
    let (store, pool) = fresh_store().await?;
    store
        .upsert_connection(&NewConnection {
            slack_user_id: "U_CONNECTED".to_owned(),
            slack_team_id: "T1".to_owned(),
            slack_token: "xoxp-secret".to_owned(),
            opentodo_user_id: "connected".to_owned(),
            opentodo_token: "ot-secret".to_owned(),
        })
        .await?;
    store.record_invite("invited", Some("U_INVITED")).await?;
    let (slack_base, slack) = stand_in(slack_script(lookup_fails)).await?;
    let (opentodo_base, _) = stand_in(opentodo_script).await?;
    let app =
        slack::App::new(&format!("{slack_base}/api"), "https://slack.example/authorize", "CID", "s", Some(BOT_TOKEN))?;
    let inviter = Inviter::new(Arc::new(app), &opentodo_base, ADMIN_TOKEN, "https://todo.example.com", dry_run)?;
    Ok((store, pool, inviter, slack))
}

async fn invites(pool: &PgPool) -> erris::Result<Vec<(String, Option<String>)>> {
    Ok(sqlx::query_as("SELECT opentodo_user_id, slack_user_id FROM invite ORDER BY opentodo_user_id")
        .fetch_all(pool)
        .await?)
}

fn calls(log: &Log, method: &str) -> Vec<Seen> {
    requests(log).into_iter().filter(|seen| seen.path.ends_with(method)).collect()
}

/// Only the active accounts neither connected nor invited are looked up; the one Slack knows gets the message with
/// the connect link and is recorded with its Slack id, the one it does not know is recorded without; a second round
/// asks nobody. Mutations: the connected or invited filter dropped, deactivated accounts invited, nothing recorded,
/// the wrong link or text.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_round_invites_only_the_new_accounts() -> erris::Result<()> {
    let (store, pool, inviter, slack) = setup(false, false).await?;
    inviter.round(&store).await;
    let lookups: Vec<Option<String>> = calls(&slack, "/users.lookupByEmail").iter().map(|s| s.param("email")).collect();
    be::eq!(lookups, vec![Some("new@example.com".to_owned()), Some("unknown@example.com".to_owned())])?;
    let messages = calls(&slack, "/chat.postMessage");
    be::eq!(messages.len(), 1)?;
    let message = be::some!(messages.first())?;
    be::eq!(message.authorization.as_deref(), Some(format!("Bearer {BOT_TOKEN}").as_str()))?;
    be::eq!(message.body.get("channel").and_then(Value::as_str), Some("U_NEW"))?;
    be::eq!(message.body.get("text").and_then(Value::as_str), Some(MESSAGE))?;
    let sent = message.body.to_string();
    be::contains!(sent, "https://todo.example.com/api/slack-sync/connect")?;
    be::contains!(sent, BUTTON)?;
    be::eq!(
        invites(&pool).await?,
        vec![
            ("invited".to_owned(), Some("U_INVITED".to_owned())),
            ("new".to_owned(), Some("U_NEW".to_owned())),
            ("unknown".to_owned(), None),
        ]
    )?;

    inviter.round(&store).await;
    be::eq!(calls(&slack, "/users.lookupByEmail").len(), 2)?;
    be::eq!(calls(&slack, "/chat.postMessage").len(), 1)?;
    Ok(())
}

/// A lookup Slack fails records nothing and sends nothing, so the account is tried again. Mutation: the failure
/// recorded as "unknown to Slack".
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_failed_lookup_records_nothing() -> erris::Result<()> {
    let (store, pool, inviter, slack) = setup(true, false).await?;
    inviter.round(&store).await;
    be::eq!(calls(&slack, "/users.lookupByEmail").len(), 2)?;
    be::empty!(calls(&slack, "/chat.postMessage"))?;
    be::eq!(invites(&pool).await?, vec![("invited".to_owned(), Some("U_INVITED".to_owned()))])?;
    inviter.round(&store).await;
    be::eq!(calls(&slack, "/users.lookupByEmail").len(), 4)?;
    Ok(())
}

/// A dry run sends no message and records nothing. Mutations: the dry run ignored for the message or for the record.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_dry_run_sends_and_records_nothing() -> erris::Result<()> {
    let (store, pool, inviter, slack) = setup(false, true).await?;
    inviter.round(&store).await;
    be::empty!(calls(&slack, "/chat.postMessage"))?;
    be::eq!(invites(&pool).await?, vec![("invited".to_owned(), Some("U_INVITED".to_owned()))])?;
    Ok(())
}
