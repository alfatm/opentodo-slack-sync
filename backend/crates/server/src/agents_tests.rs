//! Tests of the start-up task that lets AI assistants change the tasks of people connected before, against the
//! stateful stand-ins of [`crate::test_rig`] (`just test-db`). The step at connecting is tested with the connect flow.

use crate::agents::catch_up;
use crate::test_rig::{paced_rig, rig};
use crate::test_support::{Seen, requests};
use erris::be;
use erris::prelude::*;
use std::time::Duration;
use tokio::sync::watch;

/// `(method, bearer)` of every request on the agent access the stand-in saw, in order.
fn agent_calls(log: &crate::test_support::Log) -> Vec<(String, String)> {
    requests(log)
        .into_iter()
        .filter(|seen: &Seen| seen.path == "/api/v1/me/agent-access")
        .map(|seen| (seen.method.to_string(), seen.authorization.unwrap_or_default()))
        .collect()
}

/// The task asks, one after another, the people whose connection is active and not set yet, turns their switch on,
/// remembers it, and ends on its own; a connection set already and a disabled one are not asked, and the set one stays
/// set. Mutations: the set flag not filtered (the set person asked again, their later choice overridden); disabled
/// connections asked; the answer not stored; the task never ending.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn the_start_up_task_sets_only_the_unset_connections() -> erris::Result<()> {
    let rig = rig(Duration::ZERO).await?;
    let first = rig.connect("U1", "O1").await?;
    let set = rig.connect("U2", "O2").await?;
    let last = rig.connect("U3", "O3").await?;
    let disabled = rig.connect("U4", "O4").await?;
    rig.store.set_agent_changes_set(set.id).await?;
    rig.store.disable(disabled.id, "token_revoked").await?;

    let (_stop, stopped) = watch::channel(false);
    let task = tokio::spawn(catch_up(rig.store.clone(), rig.opentodo_base.clone(), false, stopped));
    tokio::time::timeout(Duration::from_secs(5), task).await??;

    let bearer = |user: &str| format!("Bearer ot-secret-{user}");
    let call = |method: &str, user: &str| (method.to_owned(), bearer(user));
    be::eq!(
        agent_calls(&rig.opentodo),
        vec![call("GET", "O1"), call("PUT", "O1"), call("GET", "O3"), call("PUT", "O3")]
    )?;
    let flags: Vec<(i64, bool)> = rig
        .store
        .active_connections()
        .await?
        .into_iter()
        .map(|connection| (connection.id, connection.agent_changes_set))
        .collect();
    be::eq!(flags, vec![(first.id, true), (set.id, true), (last.id, true)])?;
    Ok(())
}

/// A stop before the start asks nobody; a stop while a request is in flight ends the task at once, before OpenTodo
/// answers, with nobody else asked and nothing stored. Mutations: the stop not watched at all (everyone is asked after
/// it), or not raced against the request in flight (the task waits for OpenTodo's answer).
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn the_start_up_task_ends_early_on_a_stop() -> erris::Result<()> {
    let rig = paced_rig(Duration::ZERO, Duration::from_secs(3)).await?;
    rig.connect("U1", "O1").await?;
    rig.connect("U2", "O2").await?;

    let (stop, stopped) = watch::channel(false);
    stop.send_replace(true);
    let task = tokio::spawn(catch_up(rig.store.clone(), rig.opentodo_base.clone(), false, stopped));
    tokio::time::timeout(Duration::from_secs(1), task).await??;
    be::eq!(agent_calls(&rig.opentodo).len(), 0)?;

    let (stop, stopped) = watch::channel(false);
    let task = tokio::spawn(catch_up(rig.store.clone(), rig.opentodo_base.clone(), false, stopped));
    let opentodo = rig.opentodo.clone();
    be::sure!(crate::test_rig::until(|| !agent_calls(&opentodo).is_empty()).await, "nobody was asked")?;
    stop.send_replace(true);
    tokio::time::timeout(Duration::from_secs(1), task).await??;
    be::eq!(agent_calls(&rig.opentodo), vec![("GET".to_owned(), "Bearer ot-secret-O1".to_owned())])?;
    let set = rig.store.active_connections().await?.iter().any(|connection| connection.agent_changes_set);
    be::sure!(!set, "a stopped request was stored")?;
    Ok(())
}

/// In a dry run the task asks nobody, marks nobody and ends on its own. Mutation: the dry run not passed on or not
/// read, so every unset person's switch is turned on.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn the_start_up_task_asks_nobody_in_a_dry_run() -> erris::Result<()> {
    let rig = rig(Duration::ZERO).await?;
    rig.connect("U1", "O1").await?;
    let (_stop, stopped) = watch::channel(false);
    let task = tokio::spawn(catch_up(rig.store.clone(), rig.opentodo_base.clone(), true, stopped));
    tokio::time::timeout(Duration::from_secs(5), task).await??;
    be::empty!(agent_calls(&rig.opentodo))?;
    let set = rig.store.active_connections().await?.iter().any(|connection| connection.agent_changes_set);
    be::sure!(!set, "a dry run marked a connection")?;
    Ok(())
}
