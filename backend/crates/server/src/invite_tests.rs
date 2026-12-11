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

fn account(id: &str, status: &str) -> Value {
    json!({ "id": id, "email": format!("{id}@example.com"), "name": id, "status": status })
}

/// OpenTodo: with the admin token, `users` in that order (oldest first).
fn accounts_script(users: Vec<Value>) -> impl Fn(&Seen) -> (StatusCode, Value) + Send + Sync + 'static {
    move |seen: &Seen| {
        let admin = seen.authorization.as_deref() == Some(format!("Bearer {ADMIN_TOKEN}").as_str());
        if seen.path != "/api/v1/users" || !admin {
            return (StatusCode::UNAUTHORIZED, json!({ "error": { "code": "unauthorized", "message": "no" } }));
        }
        (StatusCode::OK, json!({ "users": users }))
    }
}

/// OpenTodo: five accounts, oldest first: connected, already invited, new, deactivated, and a second new one.
fn opentodo_script() -> impl Fn(&Seen) -> (StatusCode, Value) + Send + Sync + 'static {
    accounts_script(vec![
        account("connected", "active"),
        account("invited", "active"),
        account("new", "active"),
        account("gone", "deactivated"),
        account("unknown", "active"),
    ])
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

/// Slack, where everyone is known: `<id>@` is `U_<id>`. The lookup of `hidden@` is refused with `user_not_visible`,
/// a message to `U_first` with `channel_not_found`; every other message is accepted.
fn slack_knows_everyone(seen: &Seen) -> (StatusCode, Value) {
    if seen.path.ends_with("/users.lookupByEmail") {
        let email = seen.param("email").unwrap_or_default();
        let id = email.split_once('@').map(|(id, _)| id.to_owned()).unwrap_or_default();
        if id == "hidden" {
            return (StatusCode::OK, json!({ "ok": false, "error": "user_not_visible" }));
        }
        return (StatusCode::OK, json!({ "ok": true, "user": { "id": format!("U_{id}") } }));
    }
    if seen.path.ends_with("/chat.postMessage") {
        if seen.body.get("channel").and_then(Value::as_str) == Some("U_first") {
            return (StatusCode::OK, json!({ "ok": false, "error": "channel_not_found" }));
        }
        return (StatusCode::OK, json!({ "ok": true, "channel": "D1", "ts": "1.2" }));
    }
    (StatusCode::NOT_FOUND, json!({ "ok": false, "error": "unknown_method" }))
}

/// An empty store, an inviter against stand-ins answering `opentodo` and `slack`, and Slack's log.
async fn inviter_with(
    opentodo: impl Fn(&Seen) -> (StatusCode, Value) + Send + Sync + 'static,
    slack: impl Fn(&Seen) -> (StatusCode, Value) + Send + Sync + 'static,
    dry_run: bool,
) -> erris::Result<(Store, PgPool, Inviter, Log)> {
    let (store, pool) = fresh_store().await?;
    let (slack_base, slack) = stand_in(slack).await?;
    let (opentodo_base, _) = stand_in(opentodo).await?;
    let app =
        slack::App::new(&format!("{slack_base}/api"), "https://slack.example/authorize", "CID", "s", Some(BOT_TOKEN))?;
    let inviter = Inviter::new(Arc::new(app), &opentodo_base, ADMIN_TOKEN, "https://todo.example.com", dry_run)?;
    Ok((store, pool, inviter, slack))
}

/// A store holding one connected and one invited account, an inviter against the stand-ins, and Slack's log.
async fn setup(lookup_fails: bool, dry_run: bool) -> erris::Result<(Store, PgPool, Inviter, Log)> {
    let (store, pool, inviter, slack) = inviter_with(opentodo_script(), slack_script(lookup_fails), dry_run).await?;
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

/// A lookup Slack fails with HTTP 500 records nothing and sends nothing, so the account is tried again. Mutation: the
/// outage recorded as "unknown to Slack" or as a refusal.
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

/// Slack refusing a message (`channel_not_found`) or a lookup (`user_not_visible`) handles that account, recorded
/// with what is known of it, and the round goes on to the next; the next round asks about none of them. Mutations: a
/// refusal recorded as nothing (the account blocks a place every round), the round stopped at a refusal, the Slack id
/// of a refused message dropped.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_refused_invitation_is_recorded_and_the_round_goes_on() -> erris::Result<()> {
    let accounts = vec![account("first", "active"), account("hidden", "active"), account("second", "active")];
    let (store, pool, inviter, slack) = inviter_with(accounts_script(accounts), slack_knows_everyone, false).await?;
    inviter.round(&store).await;
    let channels: Vec<Option<String>> = calls(&slack, "/chat.postMessage")
        .iter()
        .map(|seen| seen.body.get("channel").and_then(Value::as_str).map(str::to_owned))
        .collect();
    be::eq!(channels, vec![Some("U_first".to_owned()), Some("U_second".to_owned())])?;
    be::eq!(
        invites(&pool).await?,
        vec![
            ("first".to_owned(), Some("U_first".to_owned())),
            ("hidden".to_owned(), None),
            ("second".to_owned(), Some("U_second".to_owned())),
        ]
    )?;
    inviter.round(&store).await;
    be::eq!(calls(&slack, "/users.lookupByEmail").len(), 3)?;
    be::eq!(calls(&slack, "/chat.postMessage").len(), 2)?;
    Ok(())
}

/// Of 25 new accounts a round invites the oldest 20 and the next round the other 5, then nobody. Mutations: no round
/// limit, the limit counted before the handled accounts are left out, the same 20 asked again.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_round_invites_at_most_twenty() -> erris::Result<()> {
    let ids: Vec<String> = (0..25).map(|n| format!("a{n:02}")).collect();
    let accounts = ids.iter().map(|id| account(id, "active")).collect();
    let (store, _pool, inviter, slack) = inviter_with(accounts_script(accounts), slack_knows_everyone, false).await?;
    let sent_to = || -> Vec<String> {
        calls(&slack, "/chat.postMessage")
            .iter()
            .filter_map(|seen| seen.body.get("channel").and_then(Value::as_str).map(str::to_owned))
            .collect()
    };
    let wanted = |range: std::ops::Range<usize>| -> Vec<String> {
        ids.iter().skip(range.start).take(range.len()).map(|id| format!("U_{id}")).collect()
    };
    inviter.round(&store).await;
    be::eq!(sent_to(), wanted(0..20))?;
    inviter.round(&store).await;
    be::eq!(sent_to(), wanted(0..25))?;
    inviter.round(&store).await;
    be::eq!(sent_to().len(), 25)?;
    be::eq!(store.invited_opentodo_users().await?.len(), 25)?;
    Ok(())
}
