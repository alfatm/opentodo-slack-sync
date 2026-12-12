//! AI assistants changing a connected person's tasks, when `OPENTODO_ALLOW_AGENT_CHANGES` says so.
//!
//! OpenTodo lets an assistant connected over its MCP endpoint change a person's tasks only while the person's own
//! switch is on, and has no server-wide default. This service holds a full-access token of every person connected to
//! it, so it turns that switch on as the installation's policy:
//!
//! - once per connection, when the person connects, and at start for those connected before the setting was on;
//! - never in a dry run (`DRY_RUN`): neither at connecting nor at start;
//! - never watched: a person who switches it off afterwards keeps it off until they connect again;
//! - OpenTodo refusing (403) stores nothing, so the next start asks again;
//! - nothing here fails or holds up anything else: a failure, a dead token included, is a warning only, and disabling
//!   a connection stays with the passes.

use erris::prelude::*;
use store::{Connection, Store};
use tokio::sync::watch;

/// Turns the person's switch on and remembers that it was done.
pub async fn allow(store: &Store, opentodo: &opentodo::Client, connection: &Connection) {
    let (slack_user, opentodo_user) = (&connection.slack_user_id, &connection.opentodo_user_id);
    let allowed = opentodo.allow_agent_changes().await;
    match allowed {
        Ok(true) => {}
        Ok(false) => {
            tracing::info!(
                %slack_user,
                %opentodo_user,
                "OpenTodo would not let AI apps change the person's tasks; asked again at the next start",
            );
            return;
        }
        Err(report) => {
            tracing::warn!(
                %slack_user,
                %opentodo_user,
                dead_token = opentodo::dead_token(&report),
                error = ?report,
                "AI apps could not be let change the person's tasks; asked again at the next start",
            );
            return;
        }
    }
    let stored = store.set_agent_changes_set(connection.id).await;
    match stored {
        Ok(()) => tracing::info!(%slack_user, %opentodo_user, "AI apps may change the person's tasks"),
        Err(report) => {
            tracing::warn!(
                %slack_user,
                %opentodo_user,
                error = ?report,
                "AI apps may change the person's tasks, but that could not be recorded: the next start turns the \
                 switch on again, even if the person has switched it off in between",
            );
        }
    }
}

/// [`allow`] for every active connection not set yet, one after another, then ends. Once `stop` turns it ends at
/// once, a request in flight dropped: that connection stays unset and is asked again at the next start. In a dry run
/// (`dry_run`) it asks nobody and ends; the start-up line says so.
pub async fn catch_up(store: Store, opentodo_url: String, dry_run: bool, mut stop: watch::Receiver<bool>) {
    if dry_run {
        return;
    }
    let listed = store.active_connections().await;
    let connections = match listed {
        Ok(connections) => connections,
        Err(report) => {
            tracing::warn!(
                error = ?report,
                "the connections could not be listed to let AI apps change their tasks; asked again at the next start",
            );
            return;
        }
    };
    for connection in connections.iter().filter(|connection| !connection.agent_changes_set) {
        if *stop.borrow() {
            return;
        }
        let made = opentodo::Client::new(&opentodo_url, &connection.opentodo_token);
        let opentodo = match made {
            Ok(opentodo) => opentodo,
            Err(report) => {
                tracing::warn!(error = ?report, "no OpenTodo client to let AI apps change people's tasks");
                return;
            }
        };
        tokio::select! {
            () = allow(&store, &opentodo, connection) => {},
            _ = stop.changed() => return,
        }
    }
}
