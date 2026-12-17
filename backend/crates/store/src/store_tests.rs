//! Tests of [`crate::Store`]. The `Debug` ones are pure; the rest need PostgreSQL (`just test-db`), each in a
//! schema of its own so they run in parallel.

use crate::{
    Connection,
    Hook,
    NewConnection,
    PairMemory,
    PendingSlack,
    Snapshot,
    SnapshotTodo,
    Store,
    StoredPair,
    Template,
};
use aws_lc_rs::rand;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use erris::be;
use erris::prelude::*;
use sqlx::{AssertSqlSafe, PgPool};

const SLACK_TOKEN: &str = "xoxp-1-secret-slack-token";
const OPENTODO_TOKEN: &str = "ot-secret-opentodo-token";
const WEBHOOK_SECRET: &str = "wh-secret-webhook-secret";
/// Three nights in a row.
const EARLIER_NIGHT: &str = "2026-11-29";
const NIGHT: &str = "2026-11-30";
const NEXT_NIGHT: &str = "2026-12-01";

/// The server the database tests use, set by `just test-db` and by CI.
#[expect(clippy::disallowed_methods, reason = "the database tests take their server from the environment")]
fn test_database_url() -> erris::Result<String> {
    std::env::var("TEST_DATABASE_URL").wrap_report("TEST_DATABASE_URL names no database: run `just test-db`")
}

fn random_bytes(len: usize) -> erris::Result<Vec<u8>> {
    let mut bytes = vec![0_u8; len];
    rand::fill(&mut bytes)?;
    Ok(bytes)
}

/// A store on a schema of its own, migrated, with a fresh key.
async fn fresh_store() -> erris::Result<Store> {
    let url = test_database_url()?;
    let suffix: String = random_bytes(8)?.iter().map(|byte| format!("{byte:02x}")).collect();
    let schema = format!("store_test_{suffix}");
    let admin = PgPool::connect(&url).await?;
    sqlx::query(AssertSqlSafe(format!("CREATE SCHEMA {schema}"))).execute(&admin).await?;
    admin.close().await;
    let separator = if url.contains('?') { '&' } else { '?' };
    let store =
        Store::connect(&format!("{url}{separator}options[search_path]={schema}"), &STANDARD.encode(random_bytes(32)?))
            .await?;
    store.migrate().await?;
    Ok(store)
}

fn pending(user: &str) -> PendingSlack {
    PendingSlack { slack_user_id: user.to_owned(), slack_team_id: "T1".to_owned(), slack_token: SLACK_TOKEN.to_owned() }
}

fn new_connection(slack_user: &str, opentodo_user: &str, tokens: &str) -> NewConnection {
    NewConnection {
        slack_user_id: slack_user.to_owned(),
        slack_team_id: "T1".to_owned(),
        slack_token: format!("{SLACK_TOKEN}-{tokens}"),
        opentodo_user_id: opentodo_user.to_owned(),
        opentodo_token: format!("{OPENTODO_TOKEN}-{tokens}"),
    }
}

/// Keeps `new` as [`Store::upsert_connection`] does: the new connection.
async fn upsert(store: &Store, new: &NewConnection) -> erris::Result<Connection> {
    Ok(store.upsert_connection(new).await?.connection)
}

/// `(id, slack_user_id, opentodo_user_id)` of every active connection, in the order the store lists them.
async fn active_ids(store: &Store) -> erris::Result<Vec<(i64, String, String)>> {
    let active = store.active_connections().await?;
    Ok(active.into_iter().map(|c| (c.id, c.slack_user_id, c.opentodo_user_id)).collect())
}

async fn count(store: &Store, sql: &'static str) -> erris::Result<i64> {
    let (count,): (i64,) = sqlx::query_as(sql).fetch_one(&store.pool).await?;
    Ok(count)
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|window| window == needle)
}

fn hook(id: &str, secret: &str) -> Hook {
    Hook { id: id.to_owned(), secret: format!("{WEBHOOK_SECRET}-{secret}") }
}

fn template(title: &str, description: &str) -> Template {
    Template { title: title.to_owned(), description: description.to_owned() }
}

fn stored(todo: &str, task: &str, memory: PairMemory) -> StoredPair {
    StoredPair { todo_id: todo.to_owned(), task_id: task.to_owned(), memory }
}

fn snapshot_todo(id: &str, done: bool, due: Option<i64>) -> SnapshotTodo {
    SnapshotTodo { todo_id: id.to_owned(), done, due }
}

fn snapshot(team: &str, user: &str, todos: Vec<SnapshotTodo>) -> Snapshot {
    Snapshot { slack_team_id: team.to_owned(), slack_user_id: user.to_owned(), todos }
}

/// `Debug` of everything that holds a token or a webhook secret shows the ids and none of the credentials; a
/// connection's shows its webhook's id. Mutation: a derived `Debug` on `Connection`, `NewConnection`,
/// `PendingSlack` or `Hook`.
#[test]
fn debug_shows_no_token() -> erris::Result<()> {
    let connection = Connection {
        id: 7,
        slack_user_id: "U1".to_owned(),
        slack_team_id: "T1".to_owned(),
        slack_token: SLACK_TOKEN.to_owned(),
        opentodo_user_id: "O1".to_owned(),
        opentodo_token: OPENTODO_TOKEN.to_owned(),
        app_links: false,
        agent_changes_set: false,
        webhook: Some(hook("W1", "a")),
    };
    be::contains!(format!("{connection:?}"), "W1")?;
    let new = new_connection("U1", "O1", "a");
    let shown = [
        format!("{connection:?}"),
        format!("{connection:#?}"),
        format!("{new:?}"),
        format!("{new:#?}"),
        format!("{:?}", pending("U1")),
        format!("{:#?}", pending("U1")),
        format!("U1 {:?}", hook("W1", "a")),
        format!("U1 {:#?}", hook("W1", "a")),
    ];
    for text in shown {
        be::contains!(text, "U1")?;
        be::sure!(!text.contains(SLACK_TOKEN), "Debug shows the Slack token: {text}")?;
        be::sure!(!text.contains(OPENTODO_TOKEN), "Debug shows the OpenTodo token: {text}")?;
        be::sure!(!text.contains(WEBHOOK_SECRET), "Debug shows the webhook secret: {text}")?;
    }
    Ok(())
}

/// A pending sign-in comes back once, opened, under a 64-character lowercase hex id; a second take, an unknown id
/// and a malformed one are `None`. Mutations: the row not deleted on take, a shorter or upper-case id, the token
/// not opened.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_pending_sign_in_is_taken_once() -> erris::Result<()> {
    let store = fresh_store().await?;
    let id = store.save_pending(&pending("U1")).await?;
    be::eq!(id.len(), 64)?;
    be::sure!(id.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')), "{id} is not lowercase hex")?;
    be::ne!(store.save_pending(&pending("U1")).await?, id)?;
    let taken = be::some!(store.take_pending(&id).await?)?;
    be::eq!(taken.slack_user_id, "U1")?;
    be::eq!(taken.slack_team_id, "T1")?;
    be::eq!(taken.slack_token, SLACK_TOKEN)?;
    be::none!(store.take_pending(&id).await?)?;
    be::none!(store.take_pending(&"0".repeat(64)).await?)?;
    be::none!(store.take_pending("x'; DROP TABLE pending_slack; --").await?)?;
    be::none!(store.take_pending("").await?)?;
    Ok(())
}

/// A sign-in older than 15 minutes is `None` and is gone; one of 14 minutes is still taken; saving another drops
/// the expired ones. Mutations: no expiry check, another span than 15 minutes, no housekeeping in `save_pending`.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn an_expired_pending_sign_in_is_none() -> erris::Result<()> {
    let store = fresh_store().await?;
    let expired = store.save_pending(&pending("U1")).await?;
    let left_behind = store.save_pending(&pending("U2")).await?;
    let recent = store.save_pending(&pending("U3")).await?;
    let age = "UPDATE pending_slack SET created_at = now() - make_interval(mins => $2) WHERE id = $1";
    for (id, minutes) in [(&expired, 16), (&left_behind, 16), (&recent, 14)] {
        sqlx::query(age).bind(id).bind(minutes).execute(&store.pool).await?;
    }
    be::none!(store.take_pending(&expired).await?)?;
    be::eq!(
        count(&store, "SELECT count(*) FROM pending_slack WHERE created_at < now() - interval '15 minutes'").await?,
        1
    )?;
    let taken = be::some!(store.take_pending(&recent).await?)?;
    be::eq!(taken.slack_user_id, "U3")?;
    store.save_pending(&pending("U4")).await?;
    be::eq!(count(&store, "SELECT count(*) FROM pending_slack").await?, 1)?;
    be::none!(store.take_pending(&left_behind).await?)?;
    Ok(())
}

/// A new connection replaces both the row of its Slack user and the row of its OpenTodo account: two different
/// old rows become one new row, whose tokens read back opened. Mutations: only one of the two ids deleted (the
/// insert then breaks a unique constraint), the deletion outside the transaction, the tokens not opened.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_new_connection_replaces_rows_holding_either_id() -> erris::Result<()> {
    let store = fresh_store().await?;
    upsert(&store, &new_connection("U1", "O1", "a")).await?;
    upsert(&store, &new_connection("U2", "O2", "b")).await?;
    upsert(&store, &new_connection("U3", "O3", "c")).await?;
    let kept = upsert(&store, &new_connection("U1", "O2", "d")).await?;
    be::eq!(kept.slack_token, format!("{SLACK_TOKEN}-d"))?;
    let active = store.active_connections().await?;
    be::eq!(active.len(), 2)?;
    let mut connections = active.into_iter();
    let unrelated = be::some!(connections.next())?;
    be::eq!((unrelated.slack_user_id.as_str(), unrelated.opentodo_user_id.as_str()), ("U3", "O3"))?;
    let replaced = be::some!(connections.next())?;
    be::eq!(replaced.id, kept.id)?;
    be::eq!((replaced.slack_user_id.as_str(), replaced.opentodo_user_id.as_str()), ("U1", "O2"))?;
    be::eq!(replaced.slack_team_id, "T1")?;
    be::eq!(replaced.slack_token, format!("{SLACK_TOKEN}-d"))?;
    be::eq!(replaced.opentodo_token, format!("{OPENTODO_TOKEN}-d"))?;
    be::eq!(count(&store, "SELECT count(*) FROM connection").await?, 2)?;
    Ok(())
}

/// A disabled connection leaves the active list (the others keep their oldest-first order) but still counts as
/// connected; its reason is cut to 500 characters and the first reason stays; an unknown id is no error.
/// Mutations: `disabled_at` not filtered, disabled rows left out of `connected_opentodo_users`, no truncation, a
/// second disable overwriting the reason, newest-first order.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_disabled_connection_is_not_active_but_still_connected() -> erris::Result<()> {
    let store = fresh_store().await?;
    let first = upsert(&store, &new_connection("U1", "O1", "a")).await?;
    let second = upsert(&store, &new_connection("U2", "O2", "b")).await?;
    let third = upsert(&store, &new_connection("U3", "O3", "c")).await?;
    store.disable(second.id, &"é".repeat(600)).await?;
    store.disable(second.id, "a later reason").await?;
    store.disable(i64::MAX, "nobody").await?;
    let want = vec![(first.id, "U1".to_owned(), "O1".to_owned()), (third.id, "U3".to_owned(), "O3".to_owned())];
    be::eq!(active_ids(&store).await?, want)?;
    let connected = store.connected_opentodo_users().await?;
    be::eq!(connected.into_iter().collect::<Vec<_>>(), vec!["O1", "O2", "O3"])?;
    let (reason,): (String,) = sqlx::query_as("SELECT disabled_reason FROM connection WHERE id = $1")
        .bind(second.id)
        .fetch_one(&store.pool)
        .await?;
    be::eq!(reason, "é".repeat(500))?;
    Ok(())
}

/// Connecting again after a disable gives one active row. Mutation: the old disabled row kept, or the new row
/// inserted disabled.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_reconnect_after_disable_is_active_again() -> erris::Result<()> {
    let store = fresh_store().await?;
    let old = upsert(&store, &new_connection("U1", "O1", "a")).await?;
    store.disable(old.id, "token_revoked").await?;
    be::empty!(store.active_connections().await?)?;
    let new = upsert(&store, &new_connection("U1", "O1", "b")).await?;
    be::eq!(active_ids(&store).await?, vec![(new.id, "U1".to_owned(), "O1".to_owned())])?;
    be::eq!(count(&store, "SELECT count(*) FROM connection").await?, 1)?;
    Ok(())
}

/// A new connection gives back the webhook ids of every row it removed: the person's own disabled row, and the row of
/// another Slack user holding the same OpenTodo account; an unrelated row's and a removed row without a webhook give
/// none. Mutations: the ids read from the active rows only, the same-account row's id left out, the ids of rows not
/// removed given back.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_new_connection_gives_back_the_webhooks_of_the_rows_it_removed() -> erris::Result<()> {
    let store = fresh_store().await?;
    let own = upsert(&store, &new_connection("U1", "O1", "a")).await?;
    let same_account = upsert(&store, &new_connection("U2", "O2", "b")).await?;
    let unrelated = upsert(&store, &new_connection("U3", "O3", "c")).await?;
    store.set_webhook(own.id, Some(&hook("W1", "a"))).await?;
    store.set_webhook(same_account.id, Some(&hook("W2", "b"))).await?;
    store.set_webhook(unrelated.id, Some(&hook("W3", "c"))).await?;
    store.disable(own.id, "token_revoked").await?;
    let upserted = store.upsert_connection(&new_connection("U1", "O2", "d")).await?;
    let mut replaced = upserted.replaced_webhooks;
    replaced.sort();
    be::eq!(replaced, vec!["W1".to_owned(), "W2".to_owned()])?;
    be::none!(upserted.connection.webhook)?;

    let again = store.upsert_connection(&new_connection("U1", "O2", "e")).await?;
    be::empty!(again.replaced_webhooks)?;
    Ok(())
}

/// Recording a user first without and then with a Slack user keeps one row holding the latter. Mutations: a plain
/// insert (a second row or a conflict error), `slack_user_id` not updated on conflict.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn record_invite_keeps_one_row_per_user() -> erris::Result<()> {
    let store = fresh_store().await?;
    store.record_invite("O1", None).await?;
    be::eq!(store.invited_opentodo_users().await?.into_iter().collect::<Vec<_>>(), vec!["O1"])?;
    store.record_invite("O1", Some("U1")).await?;
    store.record_invite("O2", None).await?;
    be::eq!(store.invited_opentodo_users().await?.into_iter().collect::<Vec<_>>(), vec!["O1", "O2"])?;
    let rows: Vec<(String, Option<String>)> =
        sqlx::query_as("SELECT opentodo_user_id, slack_user_id FROM invite ORDER BY opentodo_user_id")
            .fetch_all(&store.pool)
            .await?;
    be::eq!(rows, vec![("O1".to_owned(), Some("U1".to_owned())), ("O2".to_owned(), None)])?;
    Ok(())
}

/// The tokens and the webhook secret in the tables are not the plaintext, of a connection or of a pending sign-in.
/// Mutation: the plaintext bound in place of the sealed value.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn the_tables_hold_no_plaintext_token() -> erris::Result<()> {
    let store = fresh_store().await?;
    let connection = upsert(&store, &new_connection("U1", "O1", "a")).await?;
    store.set_webhook(connection.id, Some(&hook("W1", "a"))).await?;
    store.save_pending(&pending("U2")).await?;
    let (slack, opentodo, secret): (Vec<u8>, Vec<u8>, Vec<u8>) =
        sqlx::query_as("SELECT slack_token, opentodo_token, webhook_secret FROM connection")
            .fetch_one(&store.pool)
            .await?;
    let (waiting,): (Vec<u8>,) = sqlx::query_as("SELECT slack_token FROM pending_slack").fetch_one(&store.pool).await?;
    for raw in [&slack, &opentodo, &secret, &waiting] {
        be::sure!(!contains_bytes(raw, SLACK_TOKEN.as_bytes()), "a table holds the Slack token in the clear")?;
        be::sure!(!contains_bytes(raw, OPENTODO_TOKEN.as_bytes()), "a table holds the OpenTodo token in the clear")?;
        be::sure!(!contains_bytes(raw, WEBHOOK_SECRET.as_bytes()), "a table holds the webhook secret in the clear")?;
    }
    Ok(())
}

/// A sealed token copied into another row does not open there, nor does one altered in place: each such row is left
/// out of the active connections, the others are still listed, and the broken rows stay in the table. Mutations: the
/// associated data not bound to the row's owner, one broken row failing the whole listing, a broken row deleted.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_connection_whose_token_does_not_open_is_left_out() -> erris::Result<()> {
    let store = fresh_store().await?;
    let kept = upsert(&store, &new_connection("U1", "O1", "a")).await?;
    upsert(&store, &new_connection("U2", "O2", "b")).await?;
    upsert(&store, &new_connection("U3", "O3", "c")).await?;
    sqlx::query(
        "UPDATE connection SET slack_token = (SELECT slack_token FROM connection WHERE slack_user_id = 'U1') \
         WHERE slack_user_id = 'U2'",
    )
    .execute(&store.pool)
    .await?;
    sqlx::query("UPDATE connection SET opentodo_token = '\\x00'::bytea || opentodo_token WHERE slack_user_id = 'U3'")
        .execute(&store.pool)
        .await?;
    be::eq!(active_ids(&store).await?, vec![(kept.id, "U1".to_owned(), "O1".to_owned())])?;
    be::eq!(count(&store, "SELECT count(*) FROM connection").await?, 3)?;
    Ok(())
}

/// A pending sign-in whose token does not open is an error naming the table, neither its id, which alone completes
/// the sign-in, nor a token; peeking fails alike. Mutations: the id formatted into the error, the token shown.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_pending_token_that_does_not_open_does_not_name_the_id() -> erris::Result<()> {
    let store = fresh_store().await?;
    let id = store.save_pending(&pending("U1")).await?;
    sqlx::query("UPDATE pending_slack SET slack_token = '\\x00'::bytea || slack_token").execute(&store.pool).await?;
    let peeked = be::err!(store.peek_pending(&id).await)?;
    let taken = be::err!(store.take_pending(&id).await)?;
    for failed in [&peeked, &taken] {
        for text in [failed.to_string(), format!("{failed:?}"), format!("{failed:#?}")] {
            be::contains!(text, "pending_slack")?;
            be::sure!(!text.contains(id.as_str()), "the error names the pending id: {text}")?;
            be::sure!(!text.contains(SLACK_TOKEN), "the error shows a token: {text}")?;
        }
    }
    Ok(())
}

/// Peeking reads a pending sign-in without spending it: twice, then a take still succeeds; an unknown, malformed or
/// expired id peeks as `None`. Mutations: peek deleting the row, the expiry not checked, the token not opened.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_pending_sign_in_can_be_peeked_without_taking_it() -> erris::Result<()> {
    let store = fresh_store().await?;
    let id = store.save_pending(&pending("U1")).await?;
    for _ in 0..2 {
        let peeked = be::some!(store.peek_pending(&id).await?)?;
        be::eq!(peeked.slack_user_id, "U1")?;
        be::eq!(peeked.slack_team_id, "T1")?;
        be::eq!(peeked.slack_token, SLACK_TOKEN)?;
    }
    let taken = be::some!(store.take_pending(&id).await?)?;
    be::eq!(taken.slack_user_id, "U1")?;
    be::none!(store.peek_pending(&id).await?)?;
    be::none!(store.peek_pending(&"0".repeat(64)).await?)?;
    be::none!(store.peek_pending("x'; DROP TABLE pending_slack; --").await?)?;

    let expired = store.save_pending(&pending("U2")).await?;
    sqlx::query("UPDATE pending_slack SET created_at = now() - interval '16 minutes' WHERE id = $1")
        .bind(&expired)
        .execute(&store.pool)
        .await?;
    be::none!(store.peek_pending(&expired).await?)?;
    Ok(())
}

/// A pair reads back as remembered; remembering the same to-do again replaces done, due and the task and keeps one
/// row; no due reads back as `None`; each connection sees its own pairs only. Mutations: a plain insert (a conflict
/// error or a second row), a column left out of the update on conflict, the read not filtered by connection, the due
/// time stored or read as zero.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_remembered_pair_reads_back_and_is_replaced() -> erris::Result<()> {
    let store = fresh_store().await?;
    let mine = upsert(&store, &new_connection("U1", "O1", "a")).await?;
    let theirs = upsert(&store, &new_connection("U2", "O2", "b")).await?;
    store.remember_pair(mine.id, "Td1", "task-1", PairMemory { done: false, due: Some(1_700_000_040) }, None).await?;
    store.remember_pair(mine.id, "Td2", "task-2", PairMemory { done: true, due: None }, None).await?;
    store.remember_pair(theirs.id, "Td1", "task-9", PairMemory { done: true, due: None }, None).await?;
    be::eq!(
        store.pairs(mine.id).await?,
        vec![
            stored("Td1", "task-1", PairMemory { done: false, due: Some(1_700_000_040) }),
            stored("Td2", "task-2", PairMemory { done: true, due: None }),
        ]
    )?;

    store.remember_pair(mine.id, "Td1", "task-3", PairMemory { done: true, due: Some(1_800_000_000) }, None).await?;
    store.remember_pair(mine.id, "Td2", "task-2", PairMemory { done: false, due: Some(60) }, None).await?;
    be::eq!(
        store.pairs(mine.id).await?,
        vec![
            stored("Td1", "task-3", PairMemory { done: true, due: Some(1_800_000_000) }),
            stored("Td2", "task-2", PairMemory { done: false, due: Some(60) }),
        ]
    )?;
    be::eq!(count(&store, "SELECT count(*) FROM pair").await?, 3)?;
    be::eq!(store.pairs(theirs.id).await?, vec![stored("Td1", "task-9", PairMemory { done: true, due: None })])?;
    Ok(())
}

/// Remembering a pair that replaces another forgets that pair and only that one. With T1→k1 and T4→k1 remembered,
/// T2→k1 replacing T1 leaves T2 and T4 for k1; the pair T3→k2 of another task, a pair of k1 under another connection,
/// and a pair of the same to-do id under another connection stay. Without `replaces` every other pair stays, the task
/// holding two. Replacing a pair the connection does not have forgets nothing. Mutations: the delete left out, the
/// delete run without `replaces` (the task's other pairs forgotten), the delete not limited to the connection, to the
/// task or to the replaced to-do, the delete removing the pair just written.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn remembering_a_pair_forgets_only_the_pair_it_replaces() -> erris::Result<()> {
    let store = fresh_store().await?;
    let mine = upsert(&store, &new_connection("U1", "O1", "a")).await?;
    let theirs = upsert(&store, &new_connection("U2", "O2", "b")).await?;
    let open = PairMemory { done: false, due: None };
    let done = PairMemory { done: true, due: None };
    store.remember_pair(mine.id, "T1", "k1", done, None).await?;
    store.remember_pair(mine.id, "T3", "k2", open, None).await?;
    store.remember_pair(mine.id, "T4", "k1", open, None).await?;
    store.remember_pair(theirs.id, "T1", "k1", done, None).await?;
    store.remember_pair(theirs.id, "T9", "k1", open, None).await?;
    let theirs_before = store.pairs(theirs.id).await?;

    store.remember_pair(mine.id, "T5", "k1", open, None).await?;
    let all =
        vec![stored("T1", "k1", done), stored("T3", "k2", open), stored("T4", "k1", open), stored("T5", "k1", open)];
    be::eq!(store.pairs(mine.id).await?, all)?;

    store.remember_pair(mine.id, "T2", "k1", open, Some("T1")).await?;
    let replaced =
        vec![stored("T2", "k1", open), stored("T3", "k2", open), stored("T4", "k1", open), stored("T5", "k1", open)];
    be::eq!(store.pairs(mine.id).await?, replaced)?;
    store.remember_pair(mine.id, "T6", "k1", open, Some("T3")).await?;
    store.remember_pair(mine.id, "T6", "k1", open, Some("T404")).await?;
    let more = vec![
        stored("T2", "k1", open),
        stored("T3", "k2", open),
        stored("T4", "k1", open),
        stored("T5", "k1", open),
        stored("T6", "k1", open),
    ];
    be::eq!(store.pairs(mine.id).await?, more)?;
    be::eq!(store.pairs(theirs.id).await?, theirs_before)?;
    Ok(())
}

/// A connection replaced by a reconnect of the same Slack user takes its pairs with it: the new one has none and the
/// table holds no row of the old one. Mutations: no cascade on the foreign key, the old row kept by the upsert.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_replaced_connection_takes_its_pairs_with_it() -> erris::Result<()> {
    let store = fresh_store().await?;
    let old = upsert(&store, &new_connection("U1", "O1", "a")).await?;
    store.remember_pair(old.id, "Td1", "task-1", PairMemory { done: true, due: Some(60) }, None).await?;
    let new = upsert(&store, &new_connection("U1", "O1", "b")).await?;
    be::ne!(new.id, old.id)?;
    be::empty!(store.pairs(new.id).await?)?;
    be::empty!(store.pairs(old.id).await?)?;
    be::eq!(count(&store, "SELECT count(*) FROM pair").await?, 0)?;
    Ok(())
}

/// Remembering a to-do of a connection that does not exist is an error naming that connection as missing, writes
/// nothing and forgets nothing: the pair it names to replace, which another connection holds for the same task,
/// stays. Mutations: no foreign key,
/// a connection created on the way, the error not saying what is wrong, the other pairs of the task forgotten across
/// connections or ahead of the failed write.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn remembering_a_pair_of_an_unknown_connection_is_an_error() -> erris::Result<()> {
    let store = fresh_store().await?;
    let known = upsert(&store, &new_connection("U1", "O1", "a")).await?;
    store.remember_pair(known.id, "Td9", "task-1", PairMemory { done: true, due: None }, None).await?;
    let unknown = known.id + 4242;
    let failed = be::err!(
        store.remember_pair(unknown, "Td1", "task-1", PairMemory { done: false, due: None }, Some("Td9")).await
    )?;
    be::contains!(format!("{failed:?}"), &format!("connection {unknown} does not exist"))?;
    be::eq!(store.pairs(known.id).await?, vec![stored("Td9", "task-1", PairMemory { done: true, due: None })])?;
    be::eq!(count(&store, "SELECT count(*) FROM pair").await?, 1)?;
    be::eq!(count(&store, "SELECT count(*) FROM connection").await?, 1)?;
    Ok(())
}

/// The pairs of a connection read back with their task and memory, ordered by to-do id whatever the order they were
/// remembered in; another connection's pairs stay out; an unknown connection has none. Mutations: the read not
/// filtered by connection, the order dropped, the task id or the due read from the wrong column.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn the_pairs_of_a_connection_read_back_in_to_do_order() -> erris::Result<()> {
    let store = fresh_store().await?;
    let mine = upsert(&store, &new_connection("U1", "O1", "a")).await?;
    let theirs = upsert(&store, &new_connection("U2", "O2", "b")).await?;
    store.remember_pair(mine.id, "Td2", "task-2", PairMemory { done: true, due: None }, None).await?;
    store.remember_pair(mine.id, "Td1", "task-1", PairMemory { done: false, due: Some(1_700_000_040) }, None).await?;
    store.remember_pair(theirs.id, "Td0", "task-9", PairMemory { done: true, due: None }, None).await?;
    let want = vec![
        StoredPair {
            todo_id: "Td1".to_owned(),
            task_id: "task-1".to_owned(),
            memory: PairMemory { done: false, due: Some(1_700_000_040) },
        },
        StoredPair {
            todo_id: "Td2".to_owned(),
            task_id: "task-2".to_owned(),
            memory: PairMemory { done: true, due: None },
        },
    ];
    be::eq!(store.pairs(mine.id).await?, want)?;
    be::empty!(store.pairs(4242).await?)?;
    Ok(())
}

/// A Slack user's active connection is found with both tokens opened; a disabled one and an unknown user are `None`;
/// a row whose token does not open is an error naming the row, never a token. Mutations: `disabled_at` not filtered,
/// the lookup by the wrong column, a broken row read as no connection, the token formatted into the error.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_connection_is_found_by_its_slack_user_while_it_is_active() -> erris::Result<()> {
    let store = fresh_store().await?;
    let active = upsert(&store, &new_connection("U1", "O1", "a")).await?;
    let disabled = upsert(&store, &new_connection("U2", "O2", "b")).await?;
    store.disable(disabled.id, "token_revoked").await?;
    let broken = upsert(&store, &new_connection("U3", "O3", "c")).await?;
    sqlx::query("UPDATE connection SET slack_token = '\\x00'::bytea || slack_token WHERE id = $1")
        .bind(broken.id)
        .execute(&store.pool)
        .await?;

    let found = be::some!(store.connection_by_slack_user("U1").await?)?;
    be::eq!((found.id, found.opentodo_user_id.as_str()), (active.id, "O1"))?;
    be::eq!(found.slack_token, format!("{SLACK_TOKEN}-a"))?;
    be::eq!(found.opentodo_token, format!("{OPENTODO_TOKEN}-a"))?;
    be::none!(store.connection_by_slack_user("U2").await?)?;
    be::none!(store.connection_by_slack_user("O1").await?)?;
    be::none!(store.connection_by_slack_user("U404").await?)?;

    let failed = be::err!(store.connection_by_slack_user("U3").await)?;
    let said = format!("{failed:?}");
    be::contains!(said, &format!("connection {}", broken.id))?;
    be::sure!(!said.contains(SLACK_TOKEN) && !said.contains(OPENTODO_TOKEN), "the error shows a token: {said}")?;
    Ok(())
}

/// Whether app links open starts false for a new connection, reads back through every read once set, for that
/// connection only, and can be cleared again; a reconnect of the same person starts false again; an unknown id is no
/// error. Mutations: the column defaulting to true; the flag left out of a read (always false) or of the insert's
/// answer; the update not filtered by id; the reconnect carrying the old row's flag over.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn app_links_start_false_read_back_and_reset_on_reconnect() -> erris::Result<()> {
    let store = fresh_store().await?;
    let mine = upsert(&store, &new_connection("U1", "O1", "a")).await?;
    let theirs = upsert(&store, &new_connection("U2", "O2", "b")).await?;
    be::sure!(!mine.app_links, "a new connection starts with app links")?;
    let flags = |connections: Vec<Connection>| -> Vec<(String, bool)> {
        connections.into_iter().map(|c| (c.slack_user_id, c.app_links)).collect()
    };
    be::eq!(flags(store.active_connections().await?), vec![("U1".to_owned(), false), ("U2".to_owned(), false)])?;

    store.set_app_links(mine.id, true).await?;
    store.set_app_links(4242, true).await?;
    be::eq!(flags(store.active_connections().await?), vec![("U1".to_owned(), true), ("U2".to_owned(), false)])?;
    let found = be::some!(store.connection_by_slack_user("U1").await?)?;
    be::sure!(found.app_links, "the flag does not read back by Slack user")?;
    let other = be::some!(store.connection_by_slack_user("U2").await?)?;
    be::sure!(!other.app_links, "another connection took the flag")?;

    store.set_app_links(theirs.id, true).await?;
    store.set_app_links(theirs.id, false).await?;
    let other = be::some!(store.connection_by_slack_user("U2").await?)?;
    be::sure!(!other.app_links, "the flag did not clear")?;

    let again = upsert(&store, &new_connection("U1", "O1", "c")).await?;
    be::sure!(!again.app_links, "a reconnect kept app links")?;
    let found = be::some!(store.connection_by_slack_user("U1").await?)?;
    be::eq!((found.id, found.app_links), (again.id, false))?;
    Ok(())
}

/// Whether AI assistants were let change the tasks starts false for a new connection, reads back through every reader
/// of a connection once set, for that connection only; a reconnect of the same person starts false again; an unknown
/// id is no error. Mutations: the column defaulting to true; the flag left out of a read (always false) or of the
/// insert's answer; the update not filtered by id (the other connection is then set); the reconnect carrying the old
/// row's flag over.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn agent_changes_start_unset_read_back_and_reset_on_reconnect() -> erris::Result<()> {
    let store = fresh_store().await?;
    let mine = upsert(&store, &new_connection("U1", "O1", "a")).await?;
    let theirs = upsert(&store, &new_connection("U2", "O2", "b")).await?;
    be::sure!(!mine.agent_changes_set, "a new connection starts set")?;
    let flags = |connections: Vec<Connection>| -> Vec<(String, bool)> {
        connections.into_iter().map(|c| (c.slack_user_id, c.agent_changes_set)).collect()
    };
    be::eq!(flags(store.active_connections().await?), vec![("U1".to_owned(), false), ("U2".to_owned(), false)])?;

    store.set_webhook(mine.id, Some(&hook("W1", "a"))).await?;
    store.set_agent_changes_set(mine.id).await?;
    store.set_agent_changes_set(4242).await?;
    be::eq!(flags(store.active_connections().await?), vec![("U1".to_owned(), true), ("U2".to_owned(), false)])?;
    let found = be::some!(store.connection_by_slack_user("U1").await?)?;
    be::sure!(found.agent_changes_set, "the flag does not read back by Slack user")?;
    let owner = be::some!(store.connection_by_webhook("W1").await?)?;
    be::sure!(owner.agent_changes_set, "the flag does not read back by webhook")?;
    let other = be::some!(store.connection_by_slack_user("U2").await?)?;
    be::eq!((other.id, other.agent_changes_set), (theirs.id, false))?;

    let again = upsert(&store, &new_connection("U1", "O1", "c")).await?;
    be::sure!(!again.agent_changes_set, "a reconnect kept the flag")?;
    let found = be::some!(store.connection_by_slack_user("U1").await?)?;
    be::eq!((found.id, found.agent_changes_set), (again.id, false))?;
    let other = be::some!(store.connection_by_slack_user("U2").await?)?;
    be::sure!(!other.agent_changes_set, "another connection took the flag")?;
    Ok(())
}

/// A connection's webhook starts `None`, reads back through every reader of a connection once set, for that connection
/// only, and clears; its secret is bound to its id; a reconnect starts without it; a webhook finds its active owner
/// only; two connections cannot hold one webhook id. Mutations: a column left out of a read (always `None`) or of the
/// update, the update not filtered by id, `connection_by_webhook` not filtering `disabled_at` or looking up by the
/// wrong column, no unique index (a second holder accepted), the conflict overwriting the first holder, the secret
/// not bound to the webhook id, the reconnect carrying the old row's webhook over.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_webhook_reads_back_finds_its_active_owner_and_resets_on_reconnect() -> erris::Result<()> {
    let store = fresh_store().await?;
    let mine = upsert(&store, &new_connection("U1", "O1", "a")).await?;
    let theirs = upsert(&store, &new_connection("U2", "O2", "b")).await?;
    let disabled = upsert(&store, &new_connection("U3", "O3", "c")).await?;
    be::none!(mine.webhook)?;
    let webhooks = |connections: Vec<Connection>| -> Vec<(String, Option<Hook>)> {
        connections.into_iter().map(|c| (c.slack_user_id, c.webhook)).collect()
    };
    be::eq!(
        webhooks(store.active_connections().await?),
        vec![("U1".to_owned(), None), ("U2".to_owned(), None), ("U3".to_owned(), None)]
    )?;

    store.set_webhook(mine.id, Some(&hook("W1", "a"))).await?;
    store.set_webhook(theirs.id, Some(&hook("W2", "b"))).await?;
    store.set_webhook(disabled.id, Some(&hook("W3", "c"))).await?;
    store.set_webhook(4242, Some(&hook("W9", "z"))).await?;
    store.disable(disabled.id, "token_revoked").await?;
    be::eq!(
        webhooks(store.active_connections().await?),
        vec![("U1".to_owned(), Some(hook("W1", "a"))), ("U2".to_owned(), Some(hook("W2", "b")))]
    )?;
    let found = be::some!(store.connection_by_slack_user("U1").await?)?;
    be::eq!(found.webhook, Some(hook("W1", "a")))?;
    let owner = be::some!(store.connection_by_webhook("W1").await?)?;
    be::eq!((owner.id, owner.webhook), (mine.id, Some(hook("W1", "a"))))?;
    be::eq!(owner.opentodo_token, format!("{OPENTODO_TOKEN}-a"))?;
    let other = be::some!(store.connection_by_webhook("W2").await?)?;
    be::eq!(other.id, theirs.id)?;
    be::none!(store.connection_by_webhook("W3").await?)?;
    be::none!(store.connection_by_webhook("W9").await?)?;
    be::none!(store.connection_by_webhook("U1").await?)?;

    let taken = be::err!(store.set_webhook(theirs.id, Some(&hook("W1", "x"))).await)?;
    be::contains!(format!("{taken:?}"), "another connection holds it")?;
    let other = be::some!(store.connection_by_slack_user("U2").await?)?;
    be::eq!(other.webhook, Some(hook("W2", "b")))?;
    let owner = be::some!(store.connection_by_webhook("W1").await?)?;
    be::eq!((owner.id, owner.webhook), (mine.id, Some(hook("W1", "a"))))?;

    sqlx::query("UPDATE connection SET webhook_id = 'W5' WHERE id = $1").bind(theirs.id).execute(&store.pool).await?;
    let moved = be::err!(store.connection_by_webhook("W5").await)?;
    let said = format!("{moved:?}");
    be::contains!(said, &format!("connection {}", theirs.id))?;
    be::sure!(!said.contains(WEBHOOK_SECRET), "the error shows the webhook secret: {said}")?;

    store.set_webhook(theirs.id, None).await?;
    let other = be::some!(store.connection_by_slack_user("U2").await?)?;
    be::none!(other.webhook)?;
    be::none!(store.connection_by_webhook("W5").await?)?;
    be::eq!(count(&store, "SELECT count(*) FROM connection WHERE webhook_secret IS NOT NULL").await?, 2)?;

    let again = upsert(&store, &new_connection("U1", "O1", "d")).await?;
    be::none!(again.webhook)?;
    let found = be::some!(store.connection_by_slack_user("U1").await?)?;
    be::eq!((found.id, found.webhook), (again.id, None))?;
    be::none!(store.connection_by_webhook("W1").await?)?;
    Ok(())
}

/// A person's template is none at first, reads back once set, is replaced in place and removed; it survives a
/// reconnect; it is keyed by team and user together, so neither another person nor the same user id in another team
/// sees it. Mutations: a plain insert (a conflict error on replace), a column left out of the update on conflict, the
/// read or the delete not filtered by both keys, the template tied to the connection row (gone with a reconnect).
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_template_belongs_to_its_person_and_survives_a_reconnect() -> erris::Result<()> {
    let store = fresh_store().await?;
    upsert(&store, &new_connection("U1", "O1", "a")).await?;
    be::none!(store.template("T1", "U1").await?)?;

    store.set_template("T1", "U1", Some(&template("Mine {title}", "From {link}"))).await?;
    store.set_template("T1", "U2", Some(&template("Theirs", "Theirs too"))).await?;
    be::eq!(store.template("T1", "U1").await?, Some(template("Mine {title}", "From {link}")))?;
    be::none!(store.template("T2", "U1").await?)?;

    store.set_template("T1", "U1", Some(&template("Renamed", "Reworded"))).await?;
    be::eq!(store.template("T1", "U1").await?, Some(template("Renamed", "Reworded")))?;
    be::eq!(count(&store, "SELECT count(*) FROM task_template").await?, 2)?;

    upsert(&store, &new_connection("U1", "O1", "b")).await?;
    be::eq!(store.template("T1", "U1").await?, Some(template("Renamed", "Reworded")))?;

    store.set_template("T2", "U1", None).await?;
    be::eq!(store.template("T1", "U1").await?, Some(template("Renamed", "Reworded")))?;
    store.set_template("T1", "U1", None).await?;
    store.set_template("T1", "U1", None).await?;
    be::none!(store.template("T1", "U1").await?)?;
    be::eq!(store.template("T1", "U2").await?, Some(template("Theirs", "Theirs too")))?;
    Ok(())
}

/// A task's pair is found within its connection only; an unknown task or connection is `None`; a task paired with
/// two to-dos is an error naming it. Mutations: the lookup not filtered by connection or by task, the to-do id read in
/// place of the task id, the ambiguity resolved by picking one.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_pair_is_found_by_its_task_within_its_connection() -> erris::Result<()> {
    let store = fresh_store().await?;
    let mine = upsert(&store, &new_connection("U1", "O1", "a")).await?;
    let theirs = upsert(&store, &new_connection("U2", "O2", "b")).await?;
    store.remember_pair(mine.id, "Td1", "task-1", PairMemory { done: false, due: Some(60) }, None).await?;
    store.remember_pair(mine.id, "Td2", "task-2", PairMemory { done: true, due: None }, None).await?;
    store.remember_pair(theirs.id, "Td9", "task-1", PairMemory { done: true, due: Some(120) }, None).await?;

    let pair = |todo: &str, task: &str, memory: PairMemory| {
        StoredPair { todo_id: todo.to_owned(), task_id: task.to_owned(), memory }
    };
    be::eq!(
        store.pair_by_task(mine.id, "task-1").await?,
        Some(pair("Td1", "task-1", PairMemory { done: false, due: Some(60) }))
    )?;
    be::eq!(
        store.pair_by_task(mine.id, "task-2").await?,
        Some(pair("Td2", "task-2", PairMemory { done: true, due: None }))
    )?;
    be::eq!(
        store.pair_by_task(theirs.id, "task-1").await?,
        Some(pair("Td9", "task-1", PairMemory { done: true, due: Some(120) }))
    )?;
    be::none!(store.pair_by_task(theirs.id, "task-2").await?)?;
    be::none!(store.pair_by_task(mine.id, "Td1").await?)?;
    be::none!(store.pair_by_task(4242, "task-1").await?)?;

    store.remember_pair(mine.id, "Td3", "task-1", PairMemory { done: false, due: None }, None).await?;
    let twice = be::err!(store.pair_by_task(mine.id, "task-1").await)?;
    be::contains!(format!("{twice:?}"), &format!("task task-1 of connection {}", mine.id))?;
    Ok(())
}

/// A snapshot kept reads back: every person of the night, ordered by team and user whatever the order they were kept
/// in, each one's to-dos ordered by id with `done` and `due` (a value, not cut to the minute, and none) intact; with a
/// Slack user, only that person's, in any team; another night's to-dos stay out, and a night or a user without a
/// snapshot is empty. Mutations: the night or the user not filtered, `due` lost or cut, `done` read from the wrong
/// column, the order not given, one person's to-dos handed to the next.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_snapshot_reads_back_per_person_and_night() -> erris::Result<()> {
    let store = fresh_store().await?;
    let kept = store
        .keep_snapshot("T1", "U2", NIGHT, &[snapshot_todo("Td2", true, None), snapshot_todo("Td1", false, Some(47))])
        .await?;
    be::sure!(kept, "the first snapshot of a night was not kept")?;
    store.keep_snapshot("T2", "U1", NIGHT, &[snapshot_todo("Td7", false, None)]).await?;
    store.keep_snapshot("T1", "U1", NIGHT, &[snapshot_todo("Td9", true, Some(1_700_000_047))]).await?;
    store.keep_snapshot("T1", "U1", NEXT_NIGHT, &[snapshot_todo("Td5", false, Some(60))]).await?;

    let first = snapshot("T1", "U1", vec![snapshot_todo("Td9", true, Some(1_700_000_047))]);
    let second = snapshot("T1", "U2", vec![snapshot_todo("Td1", false, Some(47)), snapshot_todo("Td2", true, None)]);
    let third = snapshot("T2", "U1", vec![snapshot_todo("Td7", false, None)]);
    be::eq!(store.snapshots(NIGHT, None).await?, vec![first.clone(), second.clone(), third.clone()])?;
    be::eq!(store.snapshots(NIGHT, Some("U1")).await?, vec![first, third])?;
    be::eq!(store.snapshots(NIGHT, Some("U2")).await?, vec![second])?;
    be::eq!(
        store.snapshots(NEXT_NIGHT, None).await?,
        vec![snapshot("T1", "U1", vec![snapshot_todo("Td5", false, Some(60))])]
    )?;
    be::empty!(store.snapshots(NEXT_NIGHT, Some("U2")).await?)?;
    be::empty!(store.snapshots(NIGHT, Some("T1")).await?)?;
    be::empty!(store.snapshots(EARLIER_NIGHT, None).await?)?;
    Ok(())
}

/// The first snapshot of a night stays: a second one for the same person and night answers `false` and changes
/// nothing, neither a to-do it has in common nor one it adds, while the same call for another night, for another
/// person and for the same user id in another team answers `true` and is kept. An empty one stores nothing, answers
/// `true` and does not take the night. Mutations: the second one replacing or merging into the first; the night, the
/// user or the team left out of "already there"; an empty snapshot refused or holding the night.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn the_first_snapshot_of_a_night_stays() -> erris::Result<()> {
    let store = fresh_store().await?;
    let first = [snapshot_todo("Td1", false, Some(60))];
    let later = [snapshot_todo("Td1", true, None), snapshot_todo("Td2", false, None)];
    be::sure!(store.keep_snapshot("T1", "U1", NIGHT, &first).await?, "the first snapshot was not kept")?;
    be::sure!(!store.keep_snapshot("T1", "U1", NIGHT, &later).await?, "a second snapshot of the night was kept")?;
    be::eq!(store.snapshots(NIGHT, None).await?, vec![snapshot("T1", "U1", first.to_vec())])?;

    be::sure!(store.keep_snapshot("T1", "U1", NEXT_NIGHT, &later).await?, "another night was refused")?;
    be::sure!(store.keep_snapshot("T1", "U2", NIGHT, &later).await?, "another person was refused")?;
    be::sure!(store.keep_snapshot("T2", "U1", NIGHT, &later).await?, "another team was refused")?;
    be::eq!(store.snapshots(NEXT_NIGHT, None).await?, vec![snapshot("T1", "U1", later.to_vec())])?;
    be::eq!(
        store.snapshots(NIGHT, None).await?,
        vec![
            snapshot("T1", "U1", first.to_vec()),
            snapshot("T1", "U2", later.to_vec()),
            snapshot("T2", "U1", later.to_vec()),
        ]
    )?;

    be::sure!(store.keep_snapshot("T1", "U3", NIGHT, &[]).await?, "an empty snapshot was refused")?;
    be::empty!(store.snapshots(NIGHT, Some("U3")).await?)?;
    be::sure!(store.keep_snapshot("T1", "U3", NIGHT, &first).await?, "an empty snapshot took the night")?;
    be::eq!(store.snapshots(NIGHT, Some("U3")).await?, vec![snapshot("T1", "U3", first.to_vec())])?;
    Ok(())
}

/// A to-do id that comes twice in one call is kept as its first occurrence, and the rest of the snapshot with it.
/// Mutations: a plain insert of every row (the whole snapshot fails on the key), the last occurrence winning.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_to_do_repeated_in_a_snapshot_is_kept_as_first_seen() -> erris::Result<()> {
    let store = fresh_store().await?;
    let todos =
        [snapshot_todo("Td1", false, Some(60)), snapshot_todo("Td2", true, None), snapshot_todo("Td1", true, None)];
    be::sure!(store.keep_snapshot("T1", "U1", NIGHT, &todos).await?, "the snapshot was not kept")?;
    be::eq!(
        store.snapshots(NIGHT, None).await?,
        vec![snapshot("T1", "U1", vec![snapshot_todo("Td1", false, Some(60)), snapshot_todo("Td2", true, None)])]
    )?;
    Ok(())
}

/// Dropping the snapshots before a night deletes the earlier nights, every person's, and answers the rows deleted; the
/// night itself and later ones stay, and dropping again deletes nothing. The nights are listed once each, newest
/// first, whatever the order they were kept in; asked for one person, only that person's. Mutations: `<=` in place of
/// `<`, the comparison turned round, the count not of rows, the nights oldest first or once per row, the person's
/// filter dropped.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn old_snapshots_are_dropped_and_the_nights_left_are_listed_newest_first() -> erris::Result<()> {
    let store = fresh_store().await?;
    let two = [snapshot_todo("Td1", false, None), snapshot_todo("Td2", true, Some(60))];
    let one = [snapshot_todo("Td3", false, None)];
    store.keep_snapshot("T1", "U1", NIGHT, &two).await?;
    store.keep_snapshot("T1", "U2", NIGHT, &one).await?;
    store.keep_snapshot("T1", "U1", NEXT_NIGHT, &two).await?;
    store.keep_snapshot("T1", "U1", EARLIER_NIGHT, &two).await?;
    store.keep_snapshot("T1", "U2", EARLIER_NIGHT, &one).await?;
    be::eq!(store.snapshot_nights(None).await?, vec![NEXT_NIGHT, NIGHT, EARLIER_NIGHT])?;
    be::eq!(store.snapshot_nights(Some("U2")).await?, vec![NIGHT, EARLIER_NIGHT])?;
    be::empty!(store.snapshot_nights(Some("U9")).await?)?;

    be::eq!(store.drop_snapshots_before(NIGHT).await?, 3)?;
    be::eq!(store.snapshot_nights(None).await?, vec![NEXT_NIGHT, NIGHT])?;
    be::empty!(store.snapshots(EARLIER_NIGHT, None).await?)?;
    be::eq!(
        store.snapshots(NIGHT, None).await?,
        vec![snapshot("T1", "U1", two.to_vec()), snapshot("T1", "U2", one.to_vec())]
    )?;
    be::eq!(store.snapshots(NEXT_NIGHT, None).await?, vec![snapshot("T1", "U1", two.to_vec())])?;
    be::eq!(store.drop_snapshots_before(NIGHT).await?, 0)?;
    be::eq!(store.snapshot_nights(Some("U2")).await?, vec![NIGHT])?;
    be::eq!(store.snapshot_nights(None).await?, vec![NEXT_NIGHT, NIGHT])?;
    Ok(())
}

/// A snapshot survives its person's reconnect, unlike the pairs of the replaced connection, and a person nobody
/// connected can have one. Mutations: a foreign key to `connection` (the unconnected person refused), with
/// `ON DELETE CASCADE` (gone with the reconnect).
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_snapshot_survives_a_reconnect() -> erris::Result<()> {
    let store = fresh_store().await?;
    let old = upsert(&store, &new_connection("U1", "O1", "a")).await?;
    let todos = [snapshot_todo("Td1", true, Some(60))];
    store.keep_snapshot("T1", "U1", NIGHT, &todos).await?;
    store.keep_snapshot("T1", "U404", NIGHT, &todos).await?;
    let new = upsert(&store, &new_connection("U1", "O1", "b")).await?;
    be::ne!(new.id, old.id)?;
    be::eq!(store.snapshots(NIGHT, Some("U1")).await?, vec![snapshot("T1", "U1", todos.to_vec())])?;
    be::eq!(store.snapshots(NIGHT, Some("U404")).await?, vec![snapshot("T1", "U404", todos.to_vec())])?;
    Ok(())
}

/// A night that is no date (a word, a day the month does not have, a date not written YYYY-MM-DD) is an error naming
/// it wherever a night is taken, and keeping one stores nothing, while the same calls with a date go through.
/// Mutations: the night written or compared as text, the value left out of the error, a bad night read as "no
/// snapshot", PostgreSQL's loose reading of a date trusted (`infinity` handed to the drop deletes every snapshot).
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_night_that_is_no_date_is_an_error() -> erris::Result<()> {
    let store = fresh_store().await?;
    let todos = [snapshot_todo("Td1", false, None)];
    for night in ["tonight", "2026-02-30", "infinity", "-infinity", "today", "epoch", "12/01/2026", "2026-12-1"] {
        let kept = be::err!(store.keep_snapshot("T1", "U1", night, &todos).await)?;
        let read = be::err!(store.snapshots(night, None).await)?;
        let dropped = be::err!(store.drop_snapshots_before(night).await)?;
        for failed in [&kept, &read, &dropped] {
            be::contains!(format!("{failed:?}"), night)?;
        }
    }
    be::eq!(count(&store, "SELECT count(*) FROM todo_snapshot").await?, 0)?;

    be::sure!(store.keep_snapshot("T1", "U1", NIGHT, &todos).await?, "a date was refused")?;
    be::eq!(store.snapshots(NIGHT, None).await?, vec![snapshot("T1", "U1", todos.to_vec())])?;
    be::eq!(store.drop_snapshots_before(NIGHT).await?, 0)?;
    let refused = be::err!(store.drop_snapshots_before("infinity").await)?;
    be::contains!(format!("{refused:?}"), "infinity")?;
    be::eq!(store.snapshots(NIGHT, None).await?, vec![snapshot("T1", "U1", todos.to_vec())])?;
    Ok(())
}

/// Catches the advisory lock left out: two first snapshots of one night at once would both find the night free and
/// end up merged into one.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn two_snapshots_of_one_night_at_once_keep_one_of_them_whole() -> erris::Result<()> {
    let store = fresh_store().await?;
    let first = [snapshot_todo("Td1", false, None), snapshot_todo("Td2", true, Some(1_700_000_000))];
    let second = [snapshot_todo("Td3", false, None), snapshot_todo("Td4", false, Some(1_700_000_060))];
    let (kept_first, kept_second) =
        tokio::join!(store.keep_snapshot("T1", "U1", NIGHT, &first), store.keep_snapshot("T1", "U1", NIGHT, &second),);
    let (kept_first, kept_second) = (kept_first?, kept_second?);
    be::sure!(kept_first != kept_second, "both or neither snapshot was kept")?;
    let winner = if kept_first { first.to_vec() } else { second.to_vec() };
    be::eq!(store.snapshots(NIGHT, None).await?, vec![snapshot("T1", "U1", winner)])?;
    Ok(())
}
