//! Tests of the OpenTodo watch and of the full pass against stateful stand-ins for Slack and OpenTodo and a store of
//! its own (`just test-db`).

use crate::test_rig::{Rig, UpdateAnswer, rig, task, todo};
use crate::test_support::requests;
use erris::be;
use erris::prelude::*;
use serde_json::Value;
use slack::Incoming;
use std::sync::atomic::Ordering;
use std::time::Duration;
use store::PairMemory;

const PENDING: PairMemory = PairMemory { done: false, due: None };
const DONE: PairMemory = PairMemory { done: true, due: None };

impl Rig {
    async fn watch_rounds(&self, count: usize) {
        for _ in 0..count {
            self.fleet.watch_round(&self.store).await;
        }
    }

    /// The `(todo_id, status)` of every `todos.update` Slack received, in order.
    fn updates(&self) -> Vec<(String, String)> {
        let field = |seen: &crate::test_support::Seen, name: &str| {
            seen.body.get(name).and_then(Value::as_str).unwrap_or_default().to_owned()
        };
        self.slack_calls("todos.update").iter().map(|seen| (field(seen, "todo_id"), field(seen, "status"))).collect()
    }

    async fn memory(&self, connection: i64, todo_id: &str) -> erris::Result<Option<PairMemory>> {
        Ok(self.store.pair_memories(connection).await?.get(todo_id).copied())
    }
}

fn update(todo_id: &str, status: &str) -> (String, String) {
    (todo_id.to_owned(), status.to_owned())
}

/// The global shortcut `sync_all` of `user` in the workspace `T1`.
fn sync_all(user: &str) -> Incoming {
    Incoming::GlobalShortcut { callback_id: "sync_all".to_owned(), user_id: user.to_owned(), team_id: "T1".to_owned() }
}

/// A task completed in OpenTodo whose pair remembers its to-do pending: the watch sends one `todos.update` completing
/// the to-do and remembers it done, and the next round sends nothing. A connected person without pairs costs no
/// request, Slack's list is never read, and every round, one with nobody included, stamps the readiness time.
/// Mutations: the change not sent or sent from a list of Slack, the memory not stored (the next round would send
/// again), a person without pairs still asking OpenTodo, no readiness stamp.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn the_watch_sends_a_task_completed_in_opentodo_to_slack_once() -> erris::Result<()> {
    let rig = rig(Duration::ZERO).await?;
    rig.watch_rounds(1).await;
    be::sure!(rig.progress.load(Ordering::Relaxed) > 0, "a round with nobody stamped no readiness time")?;

    let paired = rig.connect("U1", "O1").await?;
    rig.connect("U2", "O2").await?;
    rig.world().tasks.push(task("k1", "Call Bob", "T1", Some(5)));
    rig.store.remember_pair(paired.id, "T1", "k1", PENDING).await?;

    rig.watch_rounds(1).await;
    be::eq!(rig.updates(), vec![update("T1", "completed")])?;
    be::eq!(rig.memory(paired.id, "T1").await?, Some(DONE))?;
    rig.watch_rounds(1).await;
    be::eq!(rig.updates().len(), 1)?;

    be::empty!(rig.slack_calls("todos.list"))?;
    let asked_for_o2 = requests(&rig.opentodo)
        .iter()
        .filter(|seen| seen.authorization.as_deref() == Some("Bearer ot-secret-O2"))
        .count();
    be::eq!(asked_for_o2, 0)?;
    Ok(())
}

/// Slack answering `todo_not_found` is a refusal the to-do cannot get past: nothing is remembered, and the same
/// update is not sent in the next round; the task changing again sends its new update, and a full pass of the person
/// lets the refused one go once more. Mutations: the refusal remembered as sent (the next full pass would then
/// reopen the task), a refusal sent every round, a refusal never sent again after a change or a full pass, a refusal
/// counted as a dead token.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_refused_update_is_not_remembered_and_waits_for_a_change() -> erris::Result<()> {
    let rig = rig(Duration::ZERO).await?;
    let paired = rig.connect("U1", "O1").await?;
    rig.world().todos.push(todo("T1", "pending", "Call Bob", None));
    rig.world().tasks.push(task("k1", "Call Bob", "T1", Some(5)));
    rig.world().update = UpdateAnswer::Refused("todo_not_found");
    rig.store.remember_pair(paired.id, "T1", "k1", PENDING).await?;
    rig.watch_rounds(2).await;
    be::eq!(rig.updates(), vec![update("T1", "completed")])?;
    be::eq!(rig.memory(paired.id, "T1").await?, Some(PENDING))?;

    // The task changes again: reopened, the pair asks for nothing; completed once more, the update goes out again.
    rig.world().tasks = vec![task("k1", "Call Bob", "T1", None)];
    rig.watch_rounds(1).await;
    rig.world().tasks = vec![task("k1", "Call Bob", "T1", Some(6))];
    rig.watch_rounds(2).await;
    be::eq!(rig.updates().len(), 2)?;

    rig.commands.handle(sync_all("U1")).await;
    be::eq!(rig.updates().len(), 3)?;
    rig.watch_rounds(1).await;
    be::eq!(rig.updates().len(), 4)?;
    be::eq!(rig.memory(paired.id, "T1").await?, Some(PENDING))?;
    be::eq!(rig.active().await?, vec![paired.id])?;
    Ok(())
}

/// Slack's `ok: false` with `ratelimited` is a failure that may pass, like an HTTP error: nothing is remembered, the
/// person's other change waits, and the next round sends the first again. Mutation: every `ok: false` read as a
/// refusal for good (the change then never sent again).
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn ratelimited_as_an_answer_may_pass() -> erris::Result<()> {
    let rig = rig(Duration::ZERO).await?;
    let paired = rig.connect("U1", "O1").await?;
    rig.world().tasks.extend([task("k1", "Call Bob", "T1", Some(5)), task("k2", "Call Ann", "T2", Some(6))]);
    rig.world().update = UpdateAnswer::Refused("ratelimited");
    rig.store.remember_pair(paired.id, "T1", "k1", PENDING).await?;
    rig.store.remember_pair(paired.id, "T2", "k2", PENDING).await?;
    rig.watch_rounds(1).await;
    be::eq!(rig.updates(), vec![update("T1", "completed")])?;
    rig.watch_rounds(1).await;
    be::eq!(rig.updates(), vec![update("T1", "completed"), update("T1", "completed")])?;
    be::eq!(rig.memory(paired.id, "T1").await?, Some(PENDING))?;
    Ok(())
}

/// The regression: a task completed in OpenTodo whose to-do update Slack refused, followed by a full pass in which
/// Slack lists the to-do unchanged, leaves the task completed; the pass sends the change again, and once Slack takes
/// it the pair remembers it. Mutation: the refused change remembered by the watch (the pass then reads Slack's
/// pending to-do as reopened in Slack and reopens the task).
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_refused_watch_update_never_undoes_the_task() -> erris::Result<()> {
    let rig = rig(Duration::ZERO).await?;
    let paired = rig.connect("U1", "O1").await?;
    rig.world().todos.push(todo("T1", "pending", "Call Bob", None));
    rig.world().tasks.push(task("k1", "Call Bob", "T1", Some(5)));
    rig.world().update = UpdateAnswer::Refused("not_allowed");
    rig.store.remember_pair(paired.id, "T1", "k1", PENDING).await?;
    rig.watch_rounds(1).await;

    rig.world().update = UpdateAnswer::Took;
    rig.commands.handle(sync_all("U1")).await;
    let patches = requests(&rig.opentodo).into_iter().filter(|seen| seen.path == "/api/v1/tasks/k1").count();
    be::eq!(patches, 0)?;
    let completed = rig.world().tasks.first().and_then(|task| task.get("completed_at").cloned());
    be::eq!(completed, Some(serde_json::json!(5)))?;
    be::eq!(rig.updates(), vec![update("T1", "completed"), update("T1", "completed")])?;
    be::eq!(rig.memory(paired.id, "T1").await?, Some(DONE))?;
    Ok(())
}

/// A person something else works for (a full pass in flight) is passed by for the round instead of waited for, and
/// the round still stamps the readiness time; the next round sends their change. Mutation: the watch waiting for the
/// person's lock (the round hangs behind the pass).
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn the_watch_passes_a_busy_person_by() -> erris::Result<()> {
    let rig = rig(Duration::ZERO).await?;
    let paired = rig.connect("U1", "O1").await?;
    rig.world().tasks.push(task("k1", "Call Bob", "T1", Some(5)));
    rig.store.remember_pair(paired.id, "T1", "k1", PENDING).await?;
    let busy = rig.fleet.person(paired.id).await;
    let round = tokio::time::timeout(Duration::from_secs(5), rig.watch_rounds(1)).await;
    be::sure!(round.is_ok(), "the round waited for a busy person")?;
    be::empty!(rig.updates())?;
    be::sure!(rig.progress.load(Ordering::Relaxed) > 0, "a round past a busy person stamped no readiness time")?;
    drop(busy);
    rig.watch_rounds(1).await;
    be::eq!(rig.updates(), vec![update("T1", "completed")])?;
    Ok(())
}

/// An HTTP 500 is a failure that may pass and may be one to-do's alone: nothing is remembered, the person's other
/// change is still tried in the same round (a to-do that keeps failing must not hold the others behind it), and
/// the next round sends both again; once Slack takes them both are remembered. Mutations: the failure remembered
/// as sent, the round stopping at the first failure, a failed change never sent again.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn an_update_that_failed_on_the_way_is_sent_again_next_round() -> erris::Result<()> {
    let rig = rig(Duration::ZERO).await?;
    let paired = rig.connect("U1", "O1").await?;
    rig.world().tasks.extend([task("k1", "Call Bob", "T1", Some(5)), task("k2", "Call Ann", "T2", Some(6))]);
    rig.world().update = UpdateAnswer::Http500;
    rig.store.remember_pair(paired.id, "T1", "k1", PENDING).await?;
    rig.store.remember_pair(paired.id, "T2", "k2", PENDING).await?;

    rig.watch_rounds(1).await;
    be::eq!(rig.updates(), vec![update("T1", "completed"), update("T2", "completed")])?;
    be::eq!(rig.memory(paired.id, "T1").await?, Some(PENDING))?;
    be::eq!(rig.memory(paired.id, "T2").await?, Some(PENDING))?;
    rig.watch_rounds(1).await;
    be::eq!(rig.updates().len(), 4)?;

    rig.world().update = UpdateAnswer::Took;
    rig.watch_rounds(1).await;
    be::eq!(rig.updates().len(), 6)?;
    be::eq!(rig.memory(paired.id, "T1").await?, Some(DONE))?;
    be::eq!(rig.memory(paired.id, "T2").await?, Some(DONE))?;
    Ok(())
}

/// Slack refusing the token as revoked in three watch rounds in a row disables the connection with the reason; two
/// leave it active, and a disabled connection is not watched again. Mutations: a single refusal disabling, the dead
/// token remembered like a refusal, the count never reaching the limit, the wrong reason, a disabled connection
/// watched.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn three_dead_token_rounds_disable_the_connection() -> erris::Result<()> {
    let rig = rig(Duration::ZERO).await?;
    let paired = rig.connect("U1", "O1").await?;
    rig.world().tasks.push(task("k1", "Call Bob", "T1", Some(5)));
    rig.world().slack_dead = true;
    rig.store.remember_pair(paired.id, "T1", "k1", PENDING).await?;
    rig.watch_rounds(2).await;
    be::eq!(rig.active().await?, vec![paired.id])?;
    be::eq!(rig.memory(paired.id, "T1").await?, Some(PENDING))?;
    rig.watch_rounds(1).await;
    be::empty!(rig.active().await?)?;
    be::eq!(rig.reason(paired.id).await?.as_deref(), Some("Slack token no longer works"))?;
    rig.watch_rounds(1).await;
    be::eq!(rig.updates().len(), 3)?;
    Ok(())
}

/// The memory a full pass stores is read by the next one. The first pass finds the to-do and the task both completed
/// and no memory: it sends nothing and remembers the to-do completed. The person then reopens the to-do in Slack, and
/// the second pass, remembering Slack said completed, reads that as reopened in Slack and reopens the task.
/// Mutations: the memory not stored or not loaded (the second pass, without memory, would complete the to-do again
/// and leave the task), the memory of another connection read.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_full_pass_remembers_what_slack_said_for_the_next_one() -> erris::Result<()> {
    let rig = rig(Duration::ZERO).await?;
    let other = rig.connect("U2", "O2").await?;
    let paired = rig.connect("U1", "O1").await?;
    rig.world().todos.push(todo("T1", "completed", "Call Bob", None));
    rig.world().tasks.push(task("k1", "Call Bob", "T1", Some(5)));
    let patches = |rig: &Rig| requests(&rig.opentodo).iter().filter(|seen| seen.path == "/api/v1/tasks/k1").count();

    rig.commands.handle(sync_all("U1")).await;
    be::eq!((patches(&rig), rig.updates().len()), (0, 0))?;
    be::eq!(rig.memory(paired.id, "T1").await?, Some(DONE))?;
    be::empty!(rig.store.pair_memories(other.id).await?)?;

    rig.world().todos = vec![todo("T1", "pending", "Call Bob", None)];
    rig.commands.handle(sync_all("U1")).await;
    be::eq!((patches(&rig), rig.updates().len()), (1, 0))?;
    let reopened = rig.world().tasks.first().and_then(|task| task.get("completed_at").cloned());
    be::eq!(reopened, Some(serde_json::Value::Null))?;
    be::eq!(rig.memory(paired.id, "T1").await?, Some(PENDING))?;
    Ok(())
}
