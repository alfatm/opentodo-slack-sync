//! Tests of [`crate::Store`]. The `Debug` ones are pure; the rest need PostgreSQL (`just test-db`), each in a
//! schema of its own so they run in parallel.

use crate::{Connection, NewConnection, PairMemory, PendingSlack, Store, StoredPair};
use aws_lc_rs::rand;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use erris::be;
use erris::prelude::*;
use sqlx::{AssertSqlSafe, PgPool};

const SLACK_TOKEN: &str = "xoxp-1-secret-slack-token";
const OPENTODO_TOKEN: &str = "ot-secret-opentodo-token";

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

/// `Debug` of everything that holds a token shows the ids and none of the tokens. Mutation: a derived `Debug`.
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
    };
    let new = new_connection("U1", "O1", "a");
    let shown = [
        format!("{connection:?}"),
        format!("{connection:#?}"),
        format!("{new:?}"),
        format!("{new:#?}"),
        format!("{:?}", pending("U1")),
        format!("{:#?}", pending("U1")),
    ];
    for text in shown {
        be::contains!(text, "U1")?;
        be::sure!(!text.contains(SLACK_TOKEN), "Debug shows the Slack token: {text}")?;
        be::sure!(!text.contains(OPENTODO_TOKEN), "Debug shows the OpenTodo token: {text}")?;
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
    store.upsert_connection(&new_connection("U1", "O1", "a")).await?;
    store.upsert_connection(&new_connection("U2", "O2", "b")).await?;
    store.upsert_connection(&new_connection("U3", "O3", "c")).await?;
    let kept = store.upsert_connection(&new_connection("U1", "O2", "d")).await?;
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
    let first = store.upsert_connection(&new_connection("U1", "O1", "a")).await?;
    let second = store.upsert_connection(&new_connection("U2", "O2", "b")).await?;
    let third = store.upsert_connection(&new_connection("U3", "O3", "c")).await?;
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
    let old = store.upsert_connection(&new_connection("U1", "O1", "a")).await?;
    store.disable(old.id, "token_revoked").await?;
    be::empty!(store.active_connections().await?)?;
    let new = store.upsert_connection(&new_connection("U1", "O1", "b")).await?;
    be::eq!(active_ids(&store).await?, vec![(new.id, "U1".to_owned(), "O1".to_owned())])?;
    be::eq!(count(&store, "SELECT count(*) FROM connection").await?, 1)?;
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

/// The tokens in the tables are not the plaintext, of a connection or of a pending sign-in. Mutation: the
/// plaintext bound in place of the sealed value.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn the_tables_hold_no_plaintext_token() -> erris::Result<()> {
    let store = fresh_store().await?;
    store.upsert_connection(&new_connection("U1", "O1", "a")).await?;
    store.save_pending(&pending("U2")).await?;
    let (slack, opentodo): (Vec<u8>, Vec<u8>) =
        sqlx::query_as("SELECT slack_token, opentodo_token FROM connection").fetch_one(&store.pool).await?;
    let (waiting,): (Vec<u8>,) = sqlx::query_as("SELECT slack_token FROM pending_slack").fetch_one(&store.pool).await?;
    for raw in [&slack, &opentodo, &waiting] {
        be::sure!(!contains_bytes(raw, SLACK_TOKEN.as_bytes()), "a table holds the Slack token in the clear")?;
        be::sure!(!contains_bytes(raw, OPENTODO_TOKEN.as_bytes()), "a table holds the OpenTodo token in the clear")?;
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
    let kept = store.upsert_connection(&new_connection("U1", "O1", "a")).await?;
    store.upsert_connection(&new_connection("U2", "O2", "b")).await?;
    store.upsert_connection(&new_connection("U3", "O3", "c")).await?;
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
    let mine = store.upsert_connection(&new_connection("U1", "O1", "a")).await?;
    let theirs = store.upsert_connection(&new_connection("U2", "O2", "b")).await?;
    store.remember_pair(mine.id, "Td1", "task-1", PairMemory { done: false, due: Some(1_700_000_040) }).await?;
    store.remember_pair(mine.id, "Td2", "task-2", PairMemory { done: true, due: None }).await?;
    store.remember_pair(theirs.id, "Td1", "task-9", PairMemory { done: true, due: None }).await?;
    let first = store.pair_memories(mine.id).await?;
    be::eq!(
        first.into_iter().collect::<Vec<_>>(),
        vec![
            ("Td1".to_owned(), PairMemory { done: false, due: Some(1_700_000_040) }),
            ("Td2".to_owned(), PairMemory { done: true, due: None }),
        ]
    )?;

    store.remember_pair(mine.id, "Td1", "task-3", PairMemory { done: true, due: Some(1_800_000_000) }).await?;
    store.remember_pair(mine.id, "Td2", "task-2", PairMemory { done: false, due: Some(60) }).await?;
    let second = store.pair_memories(mine.id).await?;
    be::eq!(
        second.into_iter().collect::<Vec<_>>(),
        vec![
            ("Td1".to_owned(), PairMemory { done: true, due: Some(1_800_000_000) }),
            ("Td2".to_owned(), PairMemory { done: false, due: Some(60) }),
        ]
    )?;
    let (task,): (String,) = sqlx::query_as("SELECT task_id FROM pair WHERE connection_id = $1 AND todo_id = 'Td1'")
        .bind(mine.id)
        .fetch_one(&store.pool)
        .await?;
    be::eq!(task, "task-3")?;
    be::eq!(count(&store, "SELECT count(*) FROM pair").await?, 3)?;
    be::eq!(
        store.pair_memories(theirs.id).await?.into_iter().collect::<Vec<_>>(),
        vec![("Td1".to_owned(), PairMemory { done: true, due: None })]
    )?;
    Ok(())
}

/// A connection replaced by a reconnect of the same Slack user takes its pairs with it: the new one has none and the
/// table holds no row of the old one. Mutations: no cascade on the foreign key, the old row kept by the upsert.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_replaced_connection_takes_its_pairs_with_it() -> erris::Result<()> {
    let store = fresh_store().await?;
    let old = store.upsert_connection(&new_connection("U1", "O1", "a")).await?;
    store.remember_pair(old.id, "Td1", "task-1", PairMemory { done: true, due: Some(60) }).await?;
    let new = store.upsert_connection(&new_connection("U1", "O1", "b")).await?;
    be::ne!(new.id, old.id)?;
    be::empty!(store.pair_memories(new.id).await?)?;
    be::empty!(store.pair_memories(old.id).await?)?;
    be::eq!(count(&store, "SELECT count(*) FROM pair").await?, 0)?;
    Ok(())
}

/// Remembering a to-do of a connection that does not exist is an error naming that connection as missing, and
/// writes nothing. Mutations: no foreign key, a connection created on the way, the error not saying what is wrong.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn remembering_a_pair_of_an_unknown_connection_is_an_error() -> erris::Result<()> {
    let store = fresh_store().await?;
    let failed = be::err!(store.remember_pair(4242, "Td1", "task-1", PairMemory { done: false, due: None }).await)?;
    be::contains!(format!("{failed:?}"), "connection 4242 does not exist")?;
    be::eq!(count(&store, "SELECT count(*) FROM pair").await?, 0)?;
    be::eq!(count(&store, "SELECT count(*) FROM connection").await?, 0)?;
    Ok(())
}

/// The pairs of a connection that does not exist are empty, not an error. Mutation: an unknown connection refused.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn the_pairs_of_an_unknown_connection_are_empty() -> erris::Result<()> {
    let store = fresh_store().await?;
    be::empty!(store.pair_memories(4242).await?)?;
    Ok(())
}

/// The pairs of a connection read back with their task and memory, ordered by to-do id whatever the order they were
/// remembered in; another connection's pairs stay out; an unknown connection has none. Mutations: the read not
/// filtered by connection, the order dropped, the task id or the due read from the wrong column.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn the_pairs_of_a_connection_read_back_in_to_do_order() -> erris::Result<()> {
    let store = fresh_store().await?;
    let mine = store.upsert_connection(&new_connection("U1", "O1", "a")).await?;
    let theirs = store.upsert_connection(&new_connection("U2", "O2", "b")).await?;
    store.remember_pair(mine.id, "Td2", "task-2", PairMemory { done: true, due: None }).await?;
    store.remember_pair(mine.id, "Td1", "task-1", PairMemory { done: false, due: Some(1_700_000_040) }).await?;
    store.remember_pair(theirs.id, "Td0", "task-9", PairMemory { done: true, due: None }).await?;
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
    let active = store.upsert_connection(&new_connection("U1", "O1", "a")).await?;
    let disabled = store.upsert_connection(&new_connection("U2", "O2", "b")).await?;
    store.disable(disabled.id, "token_revoked").await?;
    let broken = store.upsert_connection(&new_connection("U3", "O3", "c")).await?;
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
    let mine = store.upsert_connection(&new_connection("U1", "O1", "a")).await?;
    let theirs = store.upsert_connection(&new_connection("U2", "O2", "b")).await?;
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

    let again = store.upsert_connection(&new_connection("U1", "O1", "c")).await?;
    be::sure!(!again.app_links, "a reconnect kept app links")?;
    let found = be::some!(store.connection_by_slack_user("U1").await?)?;
    be::eq!((found.id, found.app_links), (again.id, false))?;
    Ok(())
}
