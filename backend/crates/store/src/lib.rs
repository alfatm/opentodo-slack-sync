//! What the service keeps: who connected which Slack user to which OpenTodo account, with both tokens sealed.
//!
//! - Tokens are sealed with AES-256-GCM under the service's key (`ENCRYPTION_KEY`) before they reach PostgreSQL, each
//!   bound to its column and its row's owner: a ciphertext copied to another row or column does not open. A
//!   connection whose token does not open is left out of the active ones with a warning naming its row and users; a
//!   pending sign-in's is an error naming the table only, since its id alone completes the sign-in. Never a token.
//! - No token, sealed or opened, appears in an error, a log line or a `Debug` output.
//! - A Slack sign-in waits at most 15 minutes for its OpenTodo half, by the database's clock, and is read once.
//! - One connection per Slack user and one per OpenTodo account: a new connection replaces every row holding either.
//! - What Slack said about each to-do on the last pass belongs to its connection: a replaced connection takes its
//!   pairs with it, so a reconnect starts with no memory and the sync merges each pair as if it had never seen it.
//!   Whether the person's links open in the Slack app, and whether AI assistants were let change their tasks, are
//!   forgotten alike: a reconnect starts without.
//! - A connection owns at most one OpenTodo webhook, and one webhook belongs to one connection at most. Its secret is
//!   sealed like the tokens, bound to the webhook's id. A reconnect starts without a webhook.
//! - A person's task template belongs to the person (Slack team and user), not to a connection row: a reconnect
//!   keeps it.
//! - A snapshot of a person's to-dos, taken before a night's sync writes anything, belongs to the person alike: a
//!   reconnect keeps it. It holds what the service can change on a to-do in Slack (whether it is done, and its due)
//!   under the to-do's id; no title and no message text reaches the database. A person's first snapshot of a night is
//!   never replaced.

mod seal;
#[cfg(test)]
mod seal_tests;
#[cfg(test)]
mod store_tests;

use crate::seal::{Sealer, aad};
use aws_lc_rs::rand;
use erris::prelude::*;
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

/// Connections one service holds to PostgreSQL at most.
const MAX_CONNECTIONS: u32 = 5;
/// How long a query waits for a free connection before it fails.
const ACQUIRE_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a Slack sign-in waits for its OpenTodo half.
const PENDING_MINUTES: i32 = 15;
/// Random bytes of a pending sign-in's id: unguessable, since the id alone completes the sign-in.
const PENDING_ID_BYTES: usize = 32;
/// The longest reason a disabled connection keeps, in characters.
const MAX_REASON_CHARS: usize = 500;

const CONNECTION_SLACK_TOKEN: &str = "connection.slack_token";
const CONNECTION_OPENTODO_TOKEN: &str = "connection.opentodo_token";
const PENDING_SLACK_TOKEN: &str = "pending_slack.slack_token";
const CONNECTION_WEBHOOK_SECRET: &str = "connection.webhook_secret";

/// A `connection` row as read: id, Slack user, Slack team, sealed Slack token, OpenTodo user, sealed OpenTodo token,
/// whether app links open, whether AI assistants were let change the tasks, webhook id, sealed webhook secret.
type ConnectionRow = (i64, String, String, Vec<u8>, String, Vec<u8>, bool, bool, Option<String>, Option<Vec<u8>>);

/// What keeping a new connection came to ([`Store::upsert_connection`]).
pub struct Upserted {
    pub connection: Connection,
    /// The OpenTodo webhook ids of the rows the new connection replaced, disabled ones included: nothing owns them
    /// any more, and they deliver to nobody until deleted in OpenTodo.
    pub replaced_webhooks: Vec<String>,
}

/// One person's connection, with both tokens opened for the caller.
pub struct Connection {
    pub id: i64,
    pub slack_user_id: String,
    pub slack_team_id: String,
    pub slack_token: String,
    pub opentodo_user_id: String,
    pub opentodo_token: String,
    /// Whether OpenTodo opens this person's links into the Slack app. A new connection, a reconnect too, starts
    /// without.
    pub app_links: bool,
    /// Whether the service turned on the person's own switch that lets AI assistants change their tasks. Set once, not
    /// watched: a person who switches it off afterwards keeps it off. A new connection, a reconnect too, starts
    /// without.
    pub agent_changes_set: bool,
    /// The connection's OpenTodo webhook, its secret opened. A new connection, a reconnect too, starts without.
    pub webhook: Option<Hook>,
}

/// Shows the ids only: the tokens and the webhook's secret stay out of every log line and error that prints a
/// connection.
impl std::fmt::Debug for Connection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Connection")
            .field("id", &self.id)
            .field("slack_user_id", &self.slack_user_id)
            .field("slack_team_id", &self.slack_team_id)
            .field("opentodo_user_id", &self.opentodo_user_id)
            .field("webhook", &self.webhook)
            .finish_non_exhaustive()
    }
}

/// The OpenTodo webhook of a connection. `Debug` shows the id only.
#[derive(Clone, PartialEq, Eq)]
pub struct Hook {
    pub id: String,
    /// A credential: sealed in the table, bound to the webhook's id.
    pub secret: String,
}

/// Shows the id only: the secret stays out of every log line and error that prints it.
impl std::fmt::Debug for Hook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Hook").field("id", &self.id).finish_non_exhaustive()
    }
}

/// A person's own wording of their tasks, in place of the standard one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Template {
    pub title: String,
    pub description: String,
}

/// A connection to keep: both halves of a finished sign-in.
pub struct NewConnection {
    pub slack_user_id: String,
    pub slack_team_id: String,
    pub slack_token: String,
    pub opentodo_user_id: String,
    pub opentodo_token: String,
}

/// Shows the ids only: the tokens stay out of every log line and error that prints it.
impl std::fmt::Debug for NewConnection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NewConnection")
            .field("slack_user_id", &self.slack_user_id)
            .field("slack_team_id", &self.slack_team_id)
            .field("opentodo_user_id", &self.opentodo_user_id)
            .finish_non_exhaustive()
    }
}

/// A Slack sign-in that waits for its OpenTodo half.
pub struct PendingSlack {
    pub slack_user_id: String,
    pub slack_team_id: String,
    pub slack_token: String,
}

/// Shows the ids only: the token stays out of every log line and error that prints it.
impl std::fmt::Debug for PendingSlack {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PendingSlack")
            .field("slack_user_id", &self.slack_user_id)
            .field("slack_team_id", &self.slack_team_id)
            .finish_non_exhaustive()
    }
}

/// What Slack said about one to-do on the last pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PairMemory {
    /// The to-do was completed.
    pub done: bool,
    /// Its due time in unix seconds, to the minute; `None` when it had none.
    pub due: Option<i64>,
}

/// One remembered pair of a connection: the to-do, its task, and what Slack said about the to-do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredPair {
    pub todo_id: String,
    pub task_id: String,
    pub memory: PairMemory,
}

/// One to-do in a snapshot: what the service can change on it in Slack.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotTodo {
    pub todo_id: String,
    pub done: bool,
    /// Unix seconds as Slack had it; `None` when the to-do had no due.
    pub due: Option<i64>,
}

/// One person's snapshot of one night.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    pub slack_team_id: String,
    pub slack_user_id: String,
    pub todos: Vec<SnapshotTodo>,
}

/// The service's database and the key its tokens are sealed with. Cheap to clone: clones share the pool.
#[derive(Clone)]
pub struct Store {
    pool: PgPool,
    sealer: Arc<Sealer>,
}

impl Store {
    /// Opens a pool of at most 5 connections to `database_url`; a query waits at most 10 s for a free connection.
    ///
    /// `key_base64` is 32 random bytes in standard base64; anything else is an error naming the variable
    /// `ENCRYPTION_KEY` (never the value), raised before the database is reached.
    pub async fn connect(database_url: &str, key_base64: &str) -> erris::Result<Self> {
        let sealer = Sealer::from_base64(key_base64)?;
        let pool = PgPoolOptions::new()
            .max_connections(MAX_CONNECTIONS)
            .acquire_timeout(ACQUIRE_TIMEOUT)
            .connect(database_url)
            .await
            .wrap_report("connecting to PostgreSQL")?;
        Ok(Self { pool, sealer: Arc::new(sealer) })
    }

    /// Applies the migrations this build carries that the database lacks, forward only. A database migrated by a
    /// newer build, or one whose applied migration differs from this build's, is an error.
    pub async fn migrate(&self) -> erris::Result<()> {
        sqlx::migrate!("../../../migrations").run(&self.pool).await.wrap_report("migrating the database")?;
        Ok(())
    }

    /// Keeps the Slack half for 15 minutes and answers its id: 32 random bytes in lowercase hex, the only handle
    /// to it. Sign-ins older than 15 minutes are dropped on the way.
    pub async fn save_pending(&self, pending: &PendingSlack) -> erris::Result<String> {
        sqlx::query("DELETE FROM pending_slack WHERE created_at <= now() - make_interval(mins => $1)")
            .bind(PENDING_MINUTES)
            .execute(&self.pool)
            .await
            .wrap_report("dropping expired Slack sign-ins")?;
        let mut random = [0_u8; PENDING_ID_BYTES];
        rand::fill(&mut random).wrap_report("drawing the id of a Slack sign-in")?;
        let id: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
        let token = self.sealer.seal(&aad(PENDING_SLACK_TOKEN, &id), &pending.slack_token)?;
        sqlx::query(
            "INSERT INTO pending_slack (id, slack_user_id, slack_team_id, slack_token) VALUES ($1, $2, $3, $4)",
        )
        .bind(&id)
        .bind(&pending.slack_user_id)
        .bind(&pending.slack_team_id)
        .bind(token)
        .execute(&self.pool)
        .await
        .wrap_report("keeping a Slack sign-in")?;
        Ok(id)
    }

    /// Reads the Slack half and leaves it in place, to show whom a sign-in belongs to before it is finished. `None`
    /// when the id is unknown, malformed or older than 15 minutes.
    pub async fn peek_pending(&self, id: &str) -> erris::Result<Option<PendingSlack>> {
        if !pending_id_well_formed(id) {
            return Ok(None);
        }
        let row: Option<(String, String, Vec<u8>)> = sqlx::query_as(
            "SELECT slack_user_id, slack_team_id, slack_token FROM pending_slack \
             WHERE id = $1 AND created_at > now() - make_interval(mins => $2)",
        )
        .bind(id)
        .bind(PENDING_MINUTES)
        .fetch_optional(&self.pool)
        .await
        .wrap_report("reading a Slack sign-in")?;
        let Some((slack_user_id, slack_team_id, token)) = row else {
            return Ok(None);
        };
        self.open_pending(id, slack_user_id, slack_team_id, &token).map(Some)
    }

    /// Takes the Slack half out: it is gone afterwards, so an id completes one sign-in only. `None` when the id is
    /// unknown, malformed or older than 15 minutes.
    pub async fn take_pending(&self, id: &str) -> erris::Result<Option<PendingSlack>> {
        if !pending_id_well_formed(id) {
            return Ok(None);
        }
        let row: Option<(String, String, Vec<u8>, bool)> = sqlx::query_as(
            "DELETE FROM pending_slack WHERE id = $1 \
             RETURNING slack_user_id, slack_team_id, slack_token, created_at > now() - make_interval(mins => $2)",
        )
        .bind(id)
        .bind(PENDING_MINUTES)
        .fetch_optional(&self.pool)
        .await
        .wrap_report("taking a Slack sign-in")?;
        let Some((slack_user_id, slack_team_id, token, fresh)) = row else {
            return Ok(None);
        };
        if !fresh {
            return Ok(None);
        }
        self.open_pending(id, slack_user_id, slack_team_id, &token).map(Some)
    }

    /// The Slack half with its token opened. The error names the table only: the id alone completes the sign-in.
    fn open_pending(
        &self,
        id: &str,
        slack_user_id: String,
        slack_team_id: String,
        token: &[u8],
    ) -> erris::Result<PendingSlack> {
        let slack_token =
            self.sealer.open(&aad(PENDING_SLACK_TOKEN, id), token).wrap_report("pending_slack: slack_token")?;
        Ok(PendingSlack { slack_user_id, slack_team_id, slack_token })
    }

    /// Keeps `new` as the one connection of its Slack user and of its OpenTodo account: every row holding either
    /// id goes, in the same transaction, so a reconnect or a person switching accounts leaves exactly one row. The
    /// new connection is active. Gives back, besides it, the OpenTodo webhook ids the removed rows held, disabled
    /// ones included, for the caller to delete in OpenTodo.
    pub async fn upsert_connection(&self, new: &NewConnection) -> erris::Result<Upserted> {
        let slack_token = self.sealer.seal(&aad(CONNECTION_SLACK_TOKEN, &new.slack_user_id), &new.slack_token)?;
        let opentodo_token =
            self.sealer.seal(&aad(CONNECTION_OPENTODO_TOKEN, &new.opentodo_user_id), &new.opentodo_token)?;
        let mut tx = self.pool.begin().await.wrap_report("starting to keep a connection")?;
        let removed: Vec<(Option<String>,)> = sqlx::query_as(
            "DELETE FROM connection WHERE slack_user_id = $1 OR opentodo_user_id = $2 RETURNING webhook_id",
        )
        .bind(&new.slack_user_id)
        .bind(&new.opentodo_user_id)
        .fetch_all(&mut *tx)
        .await
        .wrap_report("removing the connections a new one replaces")?;
        let replaced_webhooks: Vec<String> = removed.into_iter().filter_map(|(webhook_id,)| webhook_id).collect();
        let (id, app_links, agent_changes_set): (i64, bool, bool) = sqlx::query_as(
            "INSERT INTO connection (slack_user_id, slack_team_id, slack_token, opentodo_user_id, opentodo_token) \
             VALUES ($1, $2, $3, $4, $5) RETURNING id, app_links, agent_changes_set",
        )
        .bind(&new.slack_user_id)
        .bind(&new.slack_team_id)
        .bind(slack_token)
        .bind(&new.opentodo_user_id)
        .bind(opentodo_token)
        .fetch_one(&mut *tx)
        .await
        .wrap_report("keeping a connection")?;
        tx.commit().await.wrap_report("keeping a connection")?;
        let connection = Connection {
            id,
            slack_user_id: new.slack_user_id.clone(),
            slack_team_id: new.slack_team_id.clone(),
            slack_token: new.slack_token.clone(),
            opentodo_user_id: new.opentodo_user_id.clone(),
            opentodo_token: new.opentodo_token.clone(),
            app_links,
            agent_changes_set,
            webhook: None,
        };
        Ok(Upserted { connection, replaced_webhooks })
    }

    /// Connections that are not disabled, oldest first, tokens opened. A row whose token does not open is left out
    /// with a warning naming the row and both user ids, so one broken row does not stop everyone else's sync; it
    /// stays in the table, untouched, for ops to repair.
    pub async fn active_connections(&self) -> erris::Result<Vec<Connection>> {
        let rows: Vec<ConnectionRow> = sqlx::query_as(
            "SELECT id, slack_user_id, slack_team_id, slack_token, opentodo_user_id, opentodo_token, app_links, \
             agent_changes_set, webhook_id, webhook_secret FROM connection WHERE disabled_at IS NULL \
             ORDER BY created_at, id",
        )
        .fetch_all(&self.pool)
        .await
        .wrap_report("listing active connections")?;
        let mut connections = Vec::with_capacity(rows.len());
        for row in rows {
            let (id, slack_user_id, opentodo_user_id) = (row.0, row.1.clone(), row.4.clone());
            let opened = self.open_connection(row);
            match opened {
                Ok(connection) => connections.push(connection),
                Err(report) => {
                    tracing::warn!(
                        connection = id,
                        %slack_user_id,
                        %opentodo_user_id,
                        error = ?report,
                        "a connection's token does not open; it is left out of the sync",
                    );
                }
            }
        }
        Ok(connections)
    }

    /// The active connection of a Slack user, tokens opened; `None` when the user has none or theirs is disabled. A
    /// row whose token does not open is an error naming the row, never a token: the person is then told it failed,
    /// not that they never connected.
    pub async fn connection_by_slack_user(&self, slack_user_id: &str) -> erris::Result<Option<Connection>> {
        let row: Option<ConnectionRow> = sqlx::query_as(
            "SELECT id, slack_user_id, slack_team_id, slack_token, opentodo_user_id, opentodo_token, app_links, \
             agent_changes_set, webhook_id, webhook_secret FROM connection \
             WHERE slack_user_id = $1 AND disabled_at IS NULL",
        )
        .bind(slack_user_id)
        .fetch_optional(&self.pool)
        .await
        .wrap_report(format_args!("reading the connection of Slack user {slack_user_id}"))?;
        match row {
            Some(row) => self.open_connection(row).map(Some),
            None => Ok(None),
        }
    }

    /// The active connection that owns an OpenTodo webhook, tokens and secret opened; `None` when no connection owns
    /// it or its owner is disabled. A row whose token or secret does not open is an error naming the row, never a
    /// credential.
    pub async fn connection_by_webhook(&self, webhook_id: &str) -> erris::Result<Option<Connection>> {
        let row: Option<ConnectionRow> = sqlx::query_as(
            "SELECT id, slack_user_id, slack_team_id, slack_token, opentodo_user_id, opentodo_token, app_links, \
             agent_changes_set, webhook_id, webhook_secret FROM connection \
             WHERE webhook_id = $1 AND disabled_at IS NULL",
        )
        .bind(webhook_id)
        .fetch_optional(&self.pool)
        .await
        .wrap_report(format_args!("reading the connection of webhook {webhook_id}"))?;
        match row {
            Some(row) => self.open_connection(row).map(Some),
            None => Ok(None),
        }
    }

    /// The active connection `id`, tokens and secret opened, as it is now; `None` when there is no such row or it is
    /// disabled. A row whose token or secret does not open is an error naming the row, never a credential.
    pub async fn connection_by_id(&self, id: i64) -> erris::Result<Option<Connection>> {
        let row: Option<ConnectionRow> = sqlx::query_as(
            "SELECT id, slack_user_id, slack_team_id, slack_token, opentodo_user_id, opentodo_token, app_links, \
             agent_changes_set, webhook_id, webhook_secret FROM connection WHERE id = $1 AND disabled_at IS NULL",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .wrap_report(format_args!("reading connection {id}"))?;
        match row {
            Some(row) => self.open_connection(row).map(Some),
            None => Ok(None),
        }
    }

    /// A `connection` row with both tokens and the webhook's secret opened; the error names the row and the column,
    /// never a credential. The webhook is `Some` only when both its id and its secret are set.
    fn open_connection(&self, row: ConnectionRow) -> erris::Result<Connection> {
        let (
            id,
            slack_user_id,
            slack_team_id,
            slack_token,
            opentodo_user_id,
            opentodo_token,
            app_links,
            agent_changes_set,
            webhook_id,
            webhook_secret,
        ) = row;
        let slack_token = self
            .sealer
            .open(&aad(CONNECTION_SLACK_TOKEN, &slack_user_id), &slack_token)
            .wrap_report(format_args!("connection {id}: slack_token"))?;
        let opentodo_token = self
            .sealer
            .open(&aad(CONNECTION_OPENTODO_TOKEN, &opentodo_user_id), &opentodo_token)
            .wrap_report(format_args!("connection {id}: opentodo_token"))?;
        let webhook = match (webhook_id, webhook_secret) {
            (Some(hook_id), Some(sealed)) => {
                let secret = self
                    .sealer
                    .open(&aad(CONNECTION_WEBHOOK_SECRET, &hook_id), &sealed)
                    .wrap_report(format_args!("connection {id}: webhook_secret"))?;
                Some(Hook { id: hook_id, secret })
            }
            _ => None,
        };
        Ok(Connection {
            id,
            slack_user_id,
            slack_team_id,
            slack_token,
            opentodo_user_id,
            opentodo_token,
            app_links,
            agent_changes_set,
            webhook,
        })
    }

    /// Stops syncing a connection and keeps why (e.g. a revoked token), cut to 500 characters. The first reason
    /// stays: disabling an already disabled connection, or an unknown id, changes nothing and is not an error.
    pub async fn disable(&self, id: i64, reason: &str) -> erris::Result<()> {
        let reason: String = reason.chars().take(MAX_REASON_CHARS).collect();
        sqlx::query(
            "UPDATE connection SET disabled_at = now(), disabled_reason = $2 WHERE id = $1 AND disabled_at IS NULL",
        )
        .bind(id)
        .bind(reason)
        .execute(&self.pool)
        .await
        .wrap_report(format_args!("disabling connection {id}"))?;
        Ok(())
    }

    /// Remembers whether OpenTodo opens the person's links into the Slack app. An unknown id changes nothing and is
    /// not an error.
    pub async fn set_app_links(&self, connection_id: i64, allowed: bool) -> erris::Result<()> {
        sqlx::query("UPDATE connection SET app_links = $2 WHERE id = $1")
            .bind(connection_id)
            .bind(allowed)
            .execute(&self.pool)
            .await
            .wrap_report(format_args!("remembering whether app links open for connection {connection_id}"))?;
        Ok(())
    }

    /// Remembers that the service turned on the person's switch that lets AI assistants change their tasks, so it is
    /// not turned on again for this connection. An unknown id changes nothing and is not an error.
    pub async fn set_agent_changes_set(&self, connection_id: i64) -> erris::Result<()> {
        sqlx::query("UPDATE connection SET agent_changes_set = true WHERE id = $1")
            .bind(connection_id)
            .execute(&self.pool)
            .await
            .wrap_report(format_args!(
                "remembering that AI assistants may change the tasks of connection {connection_id}"
            ))?;
        Ok(())
    }

    /// Stores the connection's OpenTodo webhook, its secret sealed, in place of any it had; `None` clears it. An
    /// unknown connection id changes nothing and is not an error. A webhook id another connection already holds is an
    /// error saying so, and nothing is written.
    pub async fn set_webhook(&self, connection_id: i64, hook: Option<&Hook>) -> erris::Result<()> {
        let (webhook_id, webhook_secret) = match hook {
            Some(hook) => {
                let sealed = self.sealer.seal(&aad(CONNECTION_WEBHOOK_SECRET, &hook.id), &hook.secret)?;
                (Some(hook.id.as_str()), Some(sealed))
            }
            None => (None, None),
        };
        let written = sqlx::query("UPDATE connection SET webhook_id = $2, webhook_secret = $3 WHERE id = $1")
            .bind(connection_id)
            .bind(webhook_id)
            .bind(webhook_secret)
            .execute(&self.pool)
            .await;
        let held_elsewhere = written
            .as_ref()
            .err()
            .and_then(sqlx::Error::as_database_error)
            .is_some_and(|error| error.is_unique_violation());
        let context = match webhook_id {
            Some(webhook_id) if held_elsewhere => {
                format!("storing webhook {webhook_id} of connection {connection_id}: another connection holds it")
            }
            Some(webhook_id) => format!("storing webhook {webhook_id} of connection {connection_id}"),
            None => format!("clearing the webhook of connection {connection_id}"),
        };
        written.wrap_report(context)?;
        Ok(())
    }

    /// The person's own wording of their tasks; `None` when they keep the standard one.
    pub async fn template(&self, slack_team_id: &str, slack_user_id: &str) -> erris::Result<Option<Template>> {
        let row: Option<(String, String)> = sqlx::query_as(
            "SELECT title, description FROM task_template WHERE slack_team_id = $1 AND slack_user_id = $2",
        )
        .bind(slack_team_id)
        .bind(slack_user_id)
        .fetch_optional(&self.pool)
        .await
        .wrap_report(format_args!("reading the task template of Slack user {slack_user_id} of team {slack_team_id}"))?;
        Ok(row.map(|(title, description)| Template { title, description }))
    }

    /// Stores (insert or replace) the person's template; `None` removes it (back to the standard wording). Removing
    /// a template the person does not have changes nothing and is not an error.
    pub async fn set_template(
        &self,
        slack_team_id: &str,
        slack_user_id: &str,
        template: Option<&Template>,
    ) -> erris::Result<()> {
        match template {
            Some(template) => {
                sqlx::query(
                    "INSERT INTO task_template (slack_team_id, slack_user_id, title, description) \
                     VALUES ($1, $2, $3, $4) \
                     ON CONFLICT (slack_team_id, slack_user_id) DO UPDATE SET title = EXCLUDED.title, \
                     description = EXCLUDED.description, updated_at = now()",
                )
                .bind(slack_team_id)
                .bind(slack_user_id)
                .bind(&template.title)
                .bind(&template.description)
                .execute(&self.pool)
                .await
                .wrap_report(format_args!(
                    "storing the task template of Slack user {slack_user_id} of team {slack_team_id}"
                ))?;
            }
            None => {
                sqlx::query("DELETE FROM task_template WHERE slack_team_id = $1 AND slack_user_id = $2")
                    .bind(slack_team_id)
                    .bind(slack_user_id)
                    .execute(&self.pool)
                    .await
                    .wrap_report(format_args!(
                        "removing the task template of Slack user {slack_user_id} of team {slack_team_id}"
                    ))?;
            }
        }
        Ok(())
    }

    /// OpenTodo user ids that have a connection, disabled ones included: a person who connected once is not invited
    /// again.
    pub async fn connected_opentodo_users(&self) -> erris::Result<BTreeSet<String>> {
        let rows: Vec<(String,)> = sqlx::query_as("SELECT opentodo_user_id FROM connection")
            .fetch_all(&self.pool)
            .await
            .wrap_report("listing connected OpenTodo users")?;
        Ok(rows.into_iter().map(|(id,)| id).collect())
    }

    /// OpenTodo user ids the invitation round has already handled, whether or not Slack knew them.
    pub async fn invited_opentodo_users(&self) -> erris::Result<BTreeSet<String>> {
        let rows: Vec<(String,)> = sqlx::query_as("SELECT opentodo_user_id FROM invite")
            .fetch_all(&self.pool)
            .await
            .wrap_report("listing invited OpenTodo users")?;
        Ok(rows.into_iter().map(|(id,)| id).collect())
    }

    /// Remembers that an OpenTodo user was handled: invited as `slack_user_id`, or `None` when Slack knows nobody by
    /// their email, so the lookup is not repeated every round. Recording the same user again replaces the record.
    pub async fn record_invite(&self, opentodo_user_id: &str, slack_user_id: Option<&str>) -> erris::Result<()> {
        sqlx::query(
            "INSERT INTO invite (opentodo_user_id, slack_user_id) VALUES ($1, $2) \
             ON CONFLICT (opentodo_user_id) DO UPDATE SET slack_user_id = EXCLUDED.slack_user_id, invited_at = now()",
        )
        .bind(opentodo_user_id)
        .bind(slack_user_id)
        .execute(&self.pool)
        .await
        .wrap_report(format_args!("recording the invitation of OpenTodo user {opentodo_user_id}"))?;
        Ok(())
    }

    /// Every remembered pair of a connection, by to-do id. Empty for a connection that has none or does not exist.
    pub async fn pairs(&self, connection_id: i64) -> erris::Result<Vec<StoredPair>> {
        let rows: Vec<(String, String, bool, Option<i64>)> = sqlx::query_as(
            "SELECT todo_id, task_id, slack_done, slack_due FROM pair WHERE connection_id = $1 ORDER BY todo_id",
        )
        .bind(connection_id)
        .fetch_all(&self.pool)
        .await
        .wrap_report(format_args!("reading the pairs of connection {connection_id}"))?;
        let pairs = rows
            .into_iter()
            .map(|(todo_id, task_id, done, due)| StoredPair { todo_id, task_id, memory: PairMemory { done, due } })
            .collect();
        Ok(pairs)
    }

    /// The remembered pair of one task of a connection; `None` when the connection has none for it or does not exist.
    /// A task paired with more than one to-do of the connection is an error naming the task and the connection: the
    /// caller cannot tell which to-do it stands for.
    pub async fn pair_by_task(&self, connection_id: i64, task_id: &str) -> erris::Result<Option<StoredPair>> {
        let rows: Vec<(String, String, bool, Option<i64>)> = sqlx::query_as(
            "SELECT todo_id, task_id, slack_done, slack_due FROM pair WHERE connection_id = $1 AND task_id = $2 \
             ORDER BY todo_id LIMIT 2",
        )
        .bind(connection_id)
        .bind(task_id)
        .fetch_all(&self.pool)
        .await
        .wrap_report(format_args!("reading the pair of task {task_id} of connection {connection_id}"))?;
        if rows.len() > 1 {
            return Err(erris::report!(
                "task {task_id} of connection {connection_id} is paired with more than one to-do"
            ));
        }
        let pair = rows
            .into_iter()
            .next()
            .map(|(todo_id, task_id, done, due)| StoredPair { todo_id, task_id, memory: PairMemory { done, due } });
        Ok(pair)
    }

    /// Remembers what Slack said about a to-do and which task it is paired with; a second call for the same to-do of
    /// the same connection replaces the first (the task id too). `replaces` names a to-do whose pair of the same
    /// connection and task this one takes over: that pair alone is forgotten, in the same transaction, after the
    /// write. A message saved to Later again is a to-do with a new id, and the old pair left behind would make
    /// [`Store::pair_by_task`] unable to tell which to-do the task stands for. The task's other pairs stay: two to-dos
    /// Slack lists for one task each keep their own. A connection id that does not exist is an error saying so, and
    /// nothing is written or forgotten: a pair never outlives or precedes its connection.
    pub async fn remember_pair(
        &self,
        connection_id: i64,
        todo_id: &str,
        task_id: &str,
        memory: PairMemory,
        replaces: Option<&str>,
    ) -> erris::Result<()> {
        let mut tx = self
            .pool
            .begin()
            .await
            .wrap_report(format_args!("starting to remember to-do {todo_id} of connection {connection_id}"))?;
        let written = sqlx::query(
            "INSERT INTO pair (connection_id, todo_id, task_id, slack_done, slack_due) VALUES ($1, $2, $3, $4, $5) \
             ON CONFLICT (connection_id, todo_id) DO UPDATE SET task_id = EXCLUDED.task_id, \
             slack_done = EXCLUDED.slack_done, slack_due = EXCLUDED.slack_due, updated_at = now()",
        )
        .bind(connection_id)
        .bind(todo_id)
        .bind(task_id)
        .bind(memory.done)
        .bind(memory.due)
        .execute(&mut *tx)
        .await;
        let unknown_connection = written
            .as_ref()
            .err()
            .and_then(sqlx::Error::as_database_error)
            .is_some_and(|error| error.is_foreign_key_violation());
        let context = if unknown_connection {
            format!("remembering to-do {todo_id}: connection {connection_id} does not exist")
        } else {
            format!("remembering to-do {todo_id} of connection {connection_id}")
        };
        // On an error the transaction is dropped, and with it rolled back: nothing is forgotten.
        written.wrap_report(context)?;
        if let Some(replaced) = replaces {
            sqlx::query("DELETE FROM pair WHERE connection_id = $1 AND task_id = $2 AND todo_id = $3")
                .bind(connection_id)
                .bind(task_id)
                .bind(replaced)
                .execute(&mut *tx)
                .await
                .wrap_report(format_args!(
                    "forgetting the pair of to-do {replaced} of task {task_id} of connection {connection_id}"
                ))?;
        }
        tx.commit().await.wrap_report(format_args!("remembering to-do {todo_id} of connection {connection_id}"))?;
        Ok(())
    }

    /// Keeps `todos` as the person's snapshot of `night` (`YYYY-MM-DD`), unless the person already has one for that
    /// night: the first one is the state before the night's first write and is never replaced. `true` when it was
    /// kept, `false` when one was there already. All rows or none (one transaction).
    ///
    /// - A to-do id that comes twice in `todos` is kept as its first occurrence: Slack may repeat a to-do when its
    ///   list shifts between two pages.
    /// - A person with no to-dos has nothing to keep: an empty `todos` stores nothing and answers `true` (`false`
    ///   only when a snapshot was there already). Nothing then marks the night as taken, so a later call for it is
    ///   kept.
    /// - A `night` that is no date is an error naming it, and nothing is stored.
    pub async fn keep_snapshot(
        &self,
        slack_team_id: &str,
        slack_user_id: &str,
        night: &str,
        todos: &[SnapshotTodo],
    ) -> erris::Result<bool> {
        night_well_formed(night)?;
        let mut seen = BTreeSet::new();
        let mut ids = Vec::with_capacity(todos.len());
        let mut done = Vec::with_capacity(todos.len());
        let mut due = Vec::with_capacity(todos.len());
        for todo in todos {
            let first = seen.insert(todo.todo_id.as_str());
            if first {
                ids.push(todo.todo_id.as_str());
                done.push(todo.done);
                due.push(todo.due);
            }
        }
        let context =
            || format!("keeping the snapshot of night {night} of Slack user {slack_user_id} of team {slack_team_id}");
        let mut tx = self.pool.begin().await.wrap_report(context())?;
        // A snapshot has no row of its own to conflict on, only its to-dos' rows: without the lock, two calls at once
        // would both find the night free, and the second would add its to-dos to the first's.
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('todo_snapshot ' || $1 || ' ' || $2, 0))")
            .bind(slack_team_id)
            .bind(slack_user_id)
            .execute(&mut *tx)
            .await
            .wrap_report(context())?;
        let (taken,): (bool,) = sqlx::query_as(
            "SELECT EXISTS (SELECT 1 FROM todo_snapshot \
             WHERE slack_team_id = $1 AND slack_user_id = $2 AND night = $3::date)",
        )
        .bind(slack_team_id)
        .bind(slack_user_id)
        .bind(night)
        .fetch_one(&mut *tx)
        .await
        .wrap_report(context())?;
        if taken {
            tx.rollback().await.wrap_report(context())?;
            return Ok(false);
        }
        sqlx::query(
            "INSERT INTO todo_snapshot (slack_team_id, slack_user_id, night, todo_id, done, due) \
             SELECT $1, $2, $3::date, todo.id, todo.done, todo.due \
             FROM UNNEST($4::text[], $5::boolean[], $6::bigint[]) AS todo (id, done, due)",
        )
        .bind(slack_team_id)
        .bind(slack_user_id)
        .bind(night)
        .bind(ids)
        .bind(done)
        .bind(due)
        .execute(&mut *tx)
        .await
        .wrap_report(context())?;
        tx.commit().await.wrap_report(context())?;
        Ok(true)
    }

    /// The snapshots of `night`, one per person who has one, ordered by team and user, each one's to-dos ordered by
    /// id; with `slack_user_id`, only that person's (any team). Empty when there is none. A `night` that is no date
    /// is an error naming it.
    pub async fn snapshots(&self, night: &str, slack_user_id: Option<&str>) -> erris::Result<Vec<Snapshot>> {
        night_well_formed(night)?;
        let rows: Vec<(String, String, String, bool, Option<i64>)> = sqlx::query_as(
            "SELECT slack_team_id, slack_user_id, todo_id, done, due FROM todo_snapshot \
             WHERE night = $1::date AND ($2::text IS NULL OR slack_user_id = $2) \
             ORDER BY slack_team_id, slack_user_id, todo_id",
        )
        .bind(night)
        .bind(slack_user_id)
        .fetch_all(&self.pool)
        .await
        .wrap_report(format_args!("reading the snapshots of night {night}"))?;
        let mut snapshots: Vec<Snapshot> = Vec::new();
        for (slack_team_id, slack_user_id, todo_id, done, due) in rows {
            let todo = SnapshotTodo { todo_id, done, due };
            match snapshots.last_mut() {
                Some(last) if last.slack_team_id == slack_team_id && last.slack_user_id == slack_user_id => {
                    last.todos.push(todo);
                }
                _ => snapshots.push(Snapshot { slack_team_id, slack_user_id, todos: vec![todo] }),
            }
        }
        Ok(snapshots)
    }

    /// The nights there is a snapshot of, newest first, as `YYYY-MM-DD`; with `slack_user_id`, only the nights that
    /// person has one of (any team).
    pub async fn snapshot_nights(&self, slack_user_id: Option<&str>) -> erris::Result<Vec<String>> {
        let rows: Vec<(String,)> = sqlx::query_as(
            "SELECT to_char(night, 'YYYY-MM-DD') FROM todo_snapshot \
             WHERE $1::text IS NULL OR slack_user_id = $1 GROUP BY night ORDER BY night DESC",
        )
        .bind(slack_user_id)
        .fetch_all(&self.pool)
        .await
        .wrap_report("listing the nights there is a snapshot of")?;
        Ok(rows.into_iter().map(|(night,)| night).collect())
    }

    /// Deletes every snapshot of a night before `night`; the number of rows deleted. A `night` that is no date is an
    /// error naming it, and nothing is deleted.
    pub async fn drop_snapshots_before(&self, night: &str) -> erris::Result<u64> {
        night_well_formed(night)?;
        let deleted = sqlx::query("DELETE FROM todo_snapshot WHERE night < $1::date")
            .bind(night)
            .execute(&self.pool)
            .await
            .wrap_report(format_args!("deleting the snapshots of the nights before {night}"))?;
        Ok(deleted.rows_affected())
    }
}

/// Refuses a night that is not written `YYYY-MM-DD`. PostgreSQL would read `infinity`, `today`, `epoch`, a BC year
/// or a day-first date as a date, and `infinity` handed to [`Store::drop_snapshots_before`] would delete every
/// snapshot; whether the digits make a calendar day is left to PostgreSQL.
fn night_well_formed(night: &str) -> erris::Result<()> {
    let shape = night.len() == 10
        && night.bytes().enumerate().all(|(at, byte)| {
            match at {
                4 | 7 => byte == b'-',
                _ => byte.is_ascii_digit(),
            }
        });
    if shape {
        return Ok(());
    }
    Err(erris::report!("refusing the night {night:?}: a night is written YYYY-MM-DD"))
}

/// Whether `id` has the shape [`Store::save_pending`] hands out: 64 lowercase hex characters.
fn pending_id_well_formed(id: &str) -> bool {
    id.len() == PENDING_ID_BYTES * 2 && id.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}
