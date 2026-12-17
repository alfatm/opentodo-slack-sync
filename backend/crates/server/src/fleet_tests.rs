//! Tests of the OpenTodo watch and of the full pass against stateful stand-ins for Slack and OpenTodo and a store of
//! its own (`just test-db`).

use crate::fleet::PassEnd;
use crate::pass::{Keep, Outcome, Reimport, Run};
use crate::test_rig::{Rig, UpdateAnswer, old_task, paced_rig, rig, task, text, todo};
use crate::test_support::{requests, sample};
use erris::be;
use erris::prelude::*;
use serde_json::{Value, json};
use slack::Incoming;
use std::sync::atomic::Ordering;
use std::time::Duration;
use store::{Connection, PairMemory, Snapshot, SnapshotTodo};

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
        let pairs = self.store.pairs(connection).await?;
        Ok(pairs.into_iter().find(|pair| pair.todo_id == todo_id).map(|pair| pair.memory))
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
    rig.store.remember_pair(paired.id, "T1", "k1", PENDING, None).await?;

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
    rig.store.remember_pair(paired.id, "T1", "k1", PENDING, None).await?;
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
    rig.store.remember_pair(paired.id, "T1", "k1", PENDING, None).await?;
    rig.store.remember_pair(paired.id, "T2", "k2", PENDING, None).await?;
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
    rig.store.remember_pair(paired.id, "T1", "k1", PENDING, None).await?;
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

/// A full pass completes the task of a pair remembered open whose to-do Slack no longer lists, remembers the pair
/// done and sends Slack no update; a pass whose listing holds one to-do that cannot be read leaves that task open and
/// its memory as it was. Mutations: the tasks of the pairs not handed to the pass (an empty map: the task stays
/// open), the listing's unread count not handed on (the task completed although a to-do could not be read), the
/// memory not stored (the next pass would complete the task again after the person reopened it), an update sent to
/// Slack for a to-do it no longer has.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_full_pass_completes_the_task_of_a_todo_gone_from_slack() -> erris::Result<()> {
    let rig = rig(Duration::ZERO).await?;
    let paired = rig.connect("U1", "O1").await?;
    rig.world().tasks.push(task("k1", "Call Bob", "T1", None));
    rig.world().todos.push(todo("T9", "archived", "Odd one", None));
    rig.store.remember_pair(paired.id, "T1", "k1", PENDING, None).await?;
    let completed_at = || rig.world().tasks.first().and_then(|task| task.get("completed_at").cloned());

    rig.commands.handle(sync_all("U1")).await;
    be::eq!(completed_at(), Some(Value::Null))?;
    be::eq!(rig.memory(paired.id, "T1").await?, Some(PENDING))?;

    rig.world().todos.clear();
    rig.commands.handle(sync_all("U1")).await;
    be::len!(rig.slack_calls("todos.list"), 2)?;
    be::sure!(completed_at().is_some_and(|at| at.is_i64()), "the task of the gone to-do was not completed")?;
    be::eq!(rig.memory(paired.id, "T1").await?, Some(DONE))?;
    be::empty!(rig.updates())?;
    Ok(())
}

/// A message saved to Later again after the gone rule completed its task: the new to-do reopens the task, its pair
/// replaces the old one in the store, and once it is removed in turn the task is completed again. Mutations:
/// `replaces` not carried from the plan to the store (the old pair, remembered done, stays: the task keeps two pairs
/// and the gone rule never completes it again), the new to-do completed in Slack.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_message_saved_again_replaces_the_pair_of_its_gone_to_do() -> erris::Result<()> {
    let rig = rig(Duration::ZERO).await?;
    let paired = rig.connect("U1", "O1").await?;
    rig.world().tasks.push(task("k1", "Call Bob", "message:C1:1700000000.000100", Some(5)));
    rig.world().todos.push(todo("T2", "pending", "Call Bob", Some(("C1", "1700000000.000100"))));
    rig.store.remember_pair(paired.id, "T1", "k1", DONE, None).await?;
    let completed_at = || rig.world().tasks.first().and_then(|task| task.get("completed_at").cloned());

    rig.commands.handle(sync_all("U1")).await;
    be::eq!(completed_at(), Some(Value::Null))?;
    let pairs: Vec<(String, String)> =
        rig.store.pairs(paired.id).await?.into_iter().map(|pair| (pair.todo_id, pair.task_id)).collect();
    be::eq!(pairs, vec![("T2".to_owned(), "k1".to_owned())])?;
    be::eq!(rig.memory(paired.id, "T2").await?, Some(PENDING))?;
    be::empty!(rig.updates())?;

    rig.world().todos.clear();
    rig.commands.handle(sync_all("U1")).await;
    be::sure!(completed_at().is_some_and(|at| at.is_i64()), "the task of the to-do saved again was not completed")?;
    be::eq!(rig.memory(paired.id, "T2").await?, Some(DONE))?;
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
    rig.store.remember_pair(paired.id, "T1", "k1", PENDING, None).await?;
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
    rig.store.remember_pair(paired.id, "T1", "k1", PENDING, None).await?;
    rig.store.remember_pair(paired.id, "T2", "k2", PENDING, None).await?;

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
    rig.store.remember_pair(paired.id, "T1", "k1", PENDING, None).await?;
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

/// The texts of the direct messages the bot sent, in order.
fn dm_texts(rig: &Rig) -> Vec<String> {
    rig.slack_calls("chat.postMessage").iter().map(|seen| text(seen).to_owned()).collect()
}

/// A new to-do of a message gets a task titled with the message's date, `#channel` and the author (a user by the name
/// Slack shows, a bot by the name it posted under), and its description holds the link to the web address and the
/// same header; Slack is asked the name of a channel once for two to-dos in it. The pass is counted done, with its
/// two tasks created. Mutations: the sources not looked up or not handed to the second plan, the label of a channel
/// not cached, the author's id in place of their name, the label without its `#`, the app link while the person has
/// none, the pass not counted or counted under another end, a created task not counted.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_new_message_todo_gets_a_task_that_says_who_wrote_it_and_where() -> erris::Result<()> {
    let rig = rig(Duration::ZERO).await?;
    rig.connect("U1", "O1").await?;
    {
        let mut world = rig.world();
        world.todos.extend([
            todo("T1", "pending", "Call Bob", Some(("C1", "1700000000.000100"))),
            todo("T2", "pending", "Call Ann", Some(("C1", "1700000060.000200"))),
        ]);
        world.authors.insert("1700000000.000100".to_owned(), json!({ "user": "UA" }));
        world.authors.insert("1700000060.000200".to_owned(), json!({ "username": "Jira" }));
        world.channels.insert("C1".to_owned(), json!({ "name": "general" }));
        world.users.insert("UA".to_owned(), "Ann".to_owned());
    }
    rig.commands.handle(sync_all("U1")).await;
    be::eq!(rig.titles(), vec!["2023.11.14 · #general · Ann: Call Bob", "2023.11.14 · #general · Jira: Call Ann"])?;
    let description = rig.world().tasks.first().and_then(|task| task.get("description").cloned());
    let link = "[Open in Slack](https://x.slack.com/archives/C1/p1700000000000100)";
    be::eq!(description, Some(json!(format!("{link}\n\n2023.11.14 · #general · Ann\n\nCall Bob"))))?;
    be::len!(rig.slack_calls("conversations.info"), 1)?;
    be::eq!(sample(&rig.metrics, "todosync_passes_total{end=\"done\"}")?, Some("1".to_owned()))?;
    be::eq!(sample(&rig.metrics, "todosync_passes_total{end=\"failed\"}")?, Some("0".to_owned()))?;
    be::eq!(sample(&rig.metrics, "todosync_tasks_created_total")?, Some("2".to_owned()))?;
    Ok(())
}

/// A direct conversation is called `@` and the other person's name, and each of its two people gets the other's
/// name: the label is cached per person. Mutations: the cache keyed by the channel alone (the second person would
/// read their own name), the user id in place of the name, the label without its `@`.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn each_person_of_a_direct_conversation_sees_the_other() -> erris::Result<()> {
    let rig = rig(Duration::ZERO).await?;
    rig.connect("U1", "O1").await?;
    rig.connect("U2", "O2").await?;
    {
        let mut world = rig.world();
        world.todos.push(todo("T1", "pending", "Call Bob", Some(("D1", "1700000000.000100"))));
        world.authors.insert("1700000000.000100".to_owned(), json!({ "user": "U2" }));
        world.authors.insert("1700000060.000200".to_owned(), json!({ "user": "U1" }));
        world.channels.insert("D1".to_owned(), json!({ "members": ["U1", "U2"] }));
        world.users.extend([("U1".to_owned(), "Ann".to_owned()), ("U2".to_owned(), "Bob".to_owned())]);
    }
    rig.commands.handle(sync_all("U1")).await;
    // The stand-ins share one list of to-dos and of tasks: the second person's to-do is another message.
    rig.world().todos = vec![todo("T2", "pending", "Call Ann", Some(("D1", "1700000060.000200")))];
    rig.commands.handle(sync_all("U2")).await;
    be::eq!(rig.titles(), vec!["2023.11.14 · @Bob · Bob: Call Bob", "2023.11.14 · @Ann · Ann: Call Ann"])?;
    be::len!(rig.slack_calls("conversations.info"), 2)?;
    Ok(())
}

/// Slack limiting the lookup of the second of three new message to-dos: the first gets its task with its header, the
/// second and third get no task and no memory, the third is not looked up at all, a hand-typed to-do after them still
/// gets its task, and the summary says two were put off; the next pass, unlimited, makes them with their headers.
/// Mutations: the limited to-do made without a header (its text is written once), the lookups going on after the
/// limit, a later to-do of a message made, the hand-typed one put off, a postponed to-do remembered (the next pass
/// would not find it new), the summary silent.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_limited_lookup_puts_the_rest_of_the_message_todos_off() -> erris::Result<()> {
    let rig = rig(Duration::ZERO).await?;
    let connection = rig.connect("U1", "O1").await?;
    let stamps = ["1700000000.000100", "1700000060.000200", "1700000120.000300"];
    {
        let mut world = rig.world();
        for (index, ts) in stamps.iter().enumerate() {
            world.todos.push(todo(&format!("T{}", index + 1), "pending", "Call Bob", Some(("C1", ts))));
            world.authors.insert((*ts).to_owned(), json!({ "username": "Jira" }));
        }
        world.todos.push(todo("T4", "pending", "Write the report", None));
        world.channels.insert("C1".to_owned(), json!({ "name": "general" }));
        world.limited.insert(stamps[1].to_owned());
    }
    rig.commands.handle(sync_all("U1")).await;
    be::eq!(rig.titles(), vec!["2023.11.14 · #general · Jira: Call Bob", "Write the report"])?;
    be::eq!(rig.histories(), vec![stamps[0].to_owned(), stamps[1].to_owned()])?;
    be::none!(rig.memory(connection.id, "T2").await?)?;
    be::none!(rig.memory(connection.id, "T3").await?)?;
    be::eq!(
        dm_texts(&rig),
        vec![
            "Synced. New tasks: 2, sent to Slack: 0, updated in OpenTodo: 0. Messages put off: 2. Slack limits the \
             number of requests. I will continue in a minute."
                .to_owned()
        ]
    )?;

    rig.world().limited.clear();
    rig.commands.handle(sync_all("U1")).await;
    be::eq!(
        rig.titles(),
        vec![
            "2023.11.14 · #general · Jira: Call Bob",
            "Write the report",
            "2023.11.14 · #general · Jira: Call Bob",
            "2023.11.14 · #general · Jira: Call Bob",
        ]
    )?;
    be::eq!(
        dm_texts(&rig).last().cloned(),
        Some("Synced. New tasks: 2, sent to Slack: 0, updated in OpenTodo: 0.".to_owned())
    )?;
    Ok(())
}

/// A part Slack does not give, or whose lookup fails, is left out and the task is still made: an author whose
/// history fails, a channel Slack does not know, a message it does not hand over. Mutations: a failed lookup
/// stopping the task or the pass, an unknown read as limited (the to-do put off for good), the raw id in place of a
/// part.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn an_unknown_or_failed_lookup_leaves_its_part_out() -> erris::Result<()> {
    let rig = rig(Duration::ZERO).await?;
    rig.connect("U1", "O1").await?;
    {
        let mut world = rig.world();
        world.todos.extend([
            todo("T1", "pending", "Call Bob", Some(("C1", "1700000000.000100"))),
            todo("T2", "pending", "Call Ann", Some(("C9", "1700000060.000200"))),
            todo("T3", "pending", "Call Eve", Some(("C1", "1700000120.000300"))),
        ]);
        world.failing.insert("1700000000.000100".to_owned());
        world.authors.insert("1700000060.000200".to_owned(), json!({ "username": "Jira" }));
        world.channels.insert("C1".to_owned(), json!({ "name": "general" }));
    }
    rig.commands.handle(sync_all("U1")).await;
    be::eq!(
        rig.titles(),
        vec!["2023.11.14 · #general: Call Bob", "2023.11.14 · Jira: Call Ann", "2023.11.14 · #general: Call Eve",]
    )?;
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
    be::empty!(rig.store.pairs(other.id).await?)?;

    rig.world().todos = vec![todo("T1", "pending", "Call Bob", None)];
    rig.commands.handle(sync_all("U1")).await;
    be::eq!((patches(&rig), rig.updates().len()), (1, 0))?;
    let reopened = rig.world().tasks.first().and_then(|task| task.get("completed_at").cloned());
    be::eq!(reopened, Some(serde_json::Value::Null))?;
    be::eq!(rig.memory(paired.id, "T1").await?, Some(PENDING))?;
    Ok(())
}

/// One pass looks up no more than [`crate::pass::LOOKUPS_PER_PASS`] messages: the to-do after them is put off with
/// no lookup, and a group conversation is called by its people. Mutations: no cap (a person with hundreds of saved
/// messages would spend the whole pass on lookups and send nothing), the cap off by one, Slack's `mpdm-…` name
/// shown as a channel.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_pass_looks_up_a_bounded_number_of_messages() -> erris::Result<()> {
    let rig = rig(Duration::ZERO).await?;
    rig.connect("U1", "O1").await?;
    let cap = crate::pass::LOOKUPS_PER_PASS;
    {
        let mut world = rig.world();
        for index in 0..=cap {
            let ts = format!("{}.000100", 1_700_000_000 + index);
            world.todos.push(todo(&format!("T{index}"), "pending", "Call Bob", Some(("G1", &ts))));
            world.authors.insert(ts, json!({ "username": "Jira" }));
        }
        world.channels.insert("G1".to_owned(), json!({ "name": "mpdm-ann--bob--carl-1" }));
    }
    rig.commands.handle(sync_all("U1")).await;
    let titles = rig.titles();
    be::len!(&titles, cap)?;
    be::eq!(titles.first().map(String::as_str), Some("2023.11.14 · @ann, @bob, @carl · Jira: Call Bob"))?;
    be::len!(rig.histories(), cap)?;
    Ok(())
}

/// The timestamp of the `n`th message of the re-import tests, all written on 2023.11.14 UTC.
fn stamp(n: usize) -> String {
    format!("{}.000100", 1_700_000_000 + n)
}

/// The rewrite of the task of a message `ts` in `#general` posted by Jira, `Call Bob`, as today's standard template
/// words it with the web link: the body OpenTodo receives.
fn reworded(ts: &str) -> Value {
    let header = "2023.11.14 · #general · Jira";
    let link = format!("[Open in Slack]({})", crate::test_rig::permalink("C1", ts));
    json!({
        "title": format!("{header}: Call Bob"),
        "description": format!("{link}\n\n{header}\n\nCall Bob"),
        "project_id": null,
        "section_id": null,
    })
}

/// `count` to-dos `T<n>` of messages in `#general` posted by Jira, each with an old-worded task `k<n>` in a project.
fn old_message_tasks(rig: &Rig, count: usize) {
    let mut world = rig.world();
    world.channels.insert("C1".to_owned(), json!({ "name": "general" }));
    for n in 1..=count {
        let ts = stamp(n);
        world.todos.push(todo(&format!("T{n}"), "pending", "Call Bob", Some(("C1", &ts))));
        world.tasks.push(old_task(&format!("k{n}"), "Call Bob", &format!("message:C1:{ts}")));
        world.authors.insert(ts, json!({ "username": "Jira" }));
    }
}

fn rewrite_of(task_id: &str, ts: &str) -> (String, Value) {
    (task_id.to_owned(), reworded(ts))
}

/// A person with three old-worded tasks in a project and one already right in the Inbox asks for a re-import: the
/// three are rewritten with the exact texts of a new task and moved to the Inbox, the fourth gets no request, and the
/// summary counts three. Mutations: a task already right rewritten, the project left as it is, the wording apart from
/// a new task's, the count left out of the summary.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_reimport_rewrites_old_tasks_and_leaves_right_ones_alone() -> erris::Result<()> {
    let rig = rig(Duration::ZERO).await?;
    rig.connect("U1", "O1").await?;
    old_message_tasks(&rig, 4);
    {
        let mut world = rig.world();
        let right = world.tasks.iter_mut().find(|task| task.get("id") == Some(&json!("k4")));
        let fields = be::some!(right.and_then(Value::as_object_mut))?;
        let reworded = reworded(&stamp(4));
        fields.insert("title".to_owned(), reworded.get("title").cloned().unwrap_or_default());
        fields.insert("description".to_owned(), reworded.get("description").cloned().unwrap_or_default());
        fields.insert("project_id".to_owned(), Value::Null);
    }
    rig.ask_reimport("U1").await;
    let want: Vec<(String, Value)> = (1..=3).map(|n| rewrite_of(&format!("k{n}"), &stamp(n))).collect();
    be::eq!(rig.rewrites(), want)?;
    be::eq!(
        dm_texts(&rig),
        vec!["Synced. New tasks: 0, sent to Slack: 0, updated in OpenTodo: 0, rewritten: 3.".to_owned()]
    )?;
    Ok(())
}

/// With more candidates than [`crate::pass::LOOKUPS_PER_PASS`], the first pass rewrites that many and puts the rest
/// off, saying so; the next full pass rewrites the rest without looking up the first ones again; then the re-import
/// is over, and an old-worded task that turns up afterwards is left alone by the following pass. Mutations: no cap
/// on the re-import's lookups, the handled tasks looked up again, the mark never cleared (the late task rewritten),
/// the put-off ones not counted (no continuation).
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_reimport_goes_in_portions_within_the_lookups_budget() -> erris::Result<()> {
    let rig = rig(Duration::ZERO).await?;
    rig.connect("U1", "O1").await?;
    let cap = crate::pass::LOOKUPS_PER_PASS;
    old_message_tasks(&rig, cap + 2);
    rig.ask_reimport("U1").await;
    let first: Vec<(String, Value)> = (1..=cap).map(|n| rewrite_of(&format!("k{n}"), &stamp(n))).collect();
    be::eq!(rig.rewrites(), first)?;
    be::len!(rig.histories(), cap)?;
    be::eq!(
        dm_texts(&rig),
        vec![format!(
            "Synced. New tasks: 0, sent to Slack: 0, updated in OpenTodo: 0, rewritten: {cap}. Messages put off: 2. \
             Slack limits the number of requests. I will continue in a minute."
        )]
    )?;

    rig.commands.handle(sync_all("U1")).await;
    let rest = vec![
        rewrite_of(&format!("k{}", cap + 1), &stamp(cap + 1)),
        rewrite_of(&format!("k{}", cap + 2), &stamp(cap + 2)),
    ];
    be::eq!(rig.rewrites().get(cap..).map(<[(String, Value)]>::to_vec), Some(rest))?;
    be::eq!(rig.histories().get(cap..).map(<[String]>::to_vec), Some(vec![stamp(cap + 1), stamp(cap + 2)]))?;

    {
        let mut world = rig.world();
        world.todos.push(todo("T99", "pending", "Call Bob", None));
        world.tasks.push(old_task("k99", "Call Bob", "T99"));
    }
    rig.commands.handle(sync_all("U1")).await;
    be::len!(rig.rewrites(), cap + 2)?;
    be::len!(rig.histories(), cap + 2)?;
    Ok(())
}

/// Creations come first in the lookups budget: with one lookup left after them, one task of the re-import is
/// rewritten and the other put off without a lookup. Slack limiting a lookup puts the rest of the re-import's
/// messages off with no further lookup, while the task of a hand-typed to-do, which needs none, is still rewritten.
/// Mutations: the re-import looking up before the creations, a budget of its own, lookups going on after a limit, a
/// limited message's task rewritten without its header, the hand-typed one put off.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn creations_come_first_and_a_limit_puts_the_reimport_off() -> erris::Result<()> {
    let shared = rig(Duration::ZERO).await?;
    shared.connect("U1", "O1").await?;
    let cap = crate::pass::LOOKUPS_PER_PASS;
    old_message_tasks(&shared, 2);
    {
        let mut world = shared.world();
        for n in 100..100 + cap - 1 {
            let ts = stamp(n);
            world.todos.push(todo(&format!("N{n}"), "pending", "Call Ann", Some(("C1", &ts))));
            world.authors.insert(ts, json!({ "username": "Jira" }));
        }
    }
    shared.ask_reimport("U1").await;
    let mut looked_up: Vec<String> = (100..100 + cap - 1).map(stamp).collect();
    looked_up.push(stamp(1));
    be::eq!(shared.histories(), looked_up)?;
    be::eq!(shared.rewrites(), vec![rewrite_of("k1", &stamp(1))])?;
    be::eq!(
        dm_texts(&shared),
        vec![format!(
            "Synced. New tasks: {}, sent to Slack: 0, updated in OpenTodo: 0, rewritten: 1. Messages put off: 1. \
             Slack limits the number of requests. I will continue in a minute.",
            cap - 1
        )]
    )?;

    let limited = rig(Duration::ZERO).await?;
    limited.connect("U1", "O1").await?;
    old_message_tasks(&limited, 2);
    {
        let mut world = limited.world();
        world.todos.push(todo("M1", "pending", "Write the report", None));
        world.tasks.push(old_task("k9", "Write the report", "M1"));
        world.limited.insert(stamp(1));
    }
    limited.ask_reimport("U1").await;
    be::eq!(limited.histories(), vec![stamp(1)])?;
    let plain = json!({ "title": "Write the report", "description": "", "project_id": null, "section_id": null });
    be::eq!(limited.rewrites(), vec![("k9".to_owned(), plain)])?;
    let summary = dm_texts(&limited).last().cloned().unwrap_or_default();
    be::contains!(summary, "rewritten: 1. Messages put off: 2")?;
    Ok(())
}

/// A completed task, a task in the Trash and a task whose to-do Slack no longer lists get no rewrite; a person who did
/// not ask gets none; a dry run sends none and says what it would have done, and counts nothing as created, updated or
/// reworded. Mutations: the completed, trashed or to-do-less filter dropped, a re-import without a click, a dry run
/// that rewrites, a rewrite not counted, a dry run's would-be creation or rewrite counted as made.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_reimport_touches_only_open_paired_tasks_of_those_who_asked() -> erris::Result<()> {
    let rig = rig(Duration::ZERO).await?;
    rig.connect("U1", "O1").await?;
    let world_of = |rig: &Rig| {
        let mut world = rig.world();
        world.todos.extend([
            todo("T1", "pending", "Call Bob", None),
            todo("T2", "pending", "Call Ann", None),
            todo("T4", "pending", "Call Eve", None),
        ]);
        let mut completed = old_task("k1", "Call Bob", "T1");
        let mut trashed = old_task("k2", "Call Ann", "T2");
        if let Some(fields) = completed.as_object_mut() {
            fields.insert("completed_at".to_owned(), json!(5));
        }
        if let Some(fields) = trashed.as_object_mut() {
            fields.insert("deleted_at".to_owned(), json!(5));
        }
        world.tasks.extend([completed, trashed, old_task("k3", "Call Joe", "T9"), old_task("k4", "Call Eve", "T4")]);
    };
    world_of(&rig);
    rig.commands.handle(sync_all("U1")).await;
    be::empty!(rig.rewrites())?;
    rig.ask_reimport("U1").await;
    let eve = json!({ "title": "Call Eve", "description": "", "project_id": null, "section_id": null });
    be::eq!(rig.rewrites(), vec![("k4".to_owned(), eve)])?;
    be::eq!(sample(&rig.metrics, "todosync_tasks_reworded_total")?, Some("1".to_owned()))?;

    let dry = crate::test_rig::dry_rig().await?;
    dry.connect("U1", "O1").await?;
    world_of(&dry);
    // A to-do without a task: a pass that sends would make one.
    dry.world().todos.push(todo("T5", "pending", "Call Max", None));
    dry.ask_reimport("U1").await;
    let patches = requests(&dry.opentodo).iter().filter(|seen| seen.method == reqwest::Method::PATCH).count();
    be::eq!(patches, 0)?;
    let summary = dm_texts(&dry).last().cloned().unwrap_or_default();
    be::contains!(summary, "New tasks: 1,")?;
    be::contains!(summary, "rewritten: 1.")?;
    be::contains!(summary, "Dry run")?;
    be::eq!(sample(&dry.metrics, "todosync_passes_total{end=\"done\"}")?, Some("1".to_owned()))?;
    for series in ["tasks_created", "tasks_updated", "tasks_reworded", "todos_updated"] {
        be::eq!(sample(&dry.metrics, &format!("todosync_{series}_total"))?, Some("0".to_owned()), "{series}")?;
    }
    Ok(())
}

/// A rewrite OpenTodo refuses is a failure of the pass, counted in the summary, and the task is tried again in the
/// next pass; once it went through, the re-import is over and a further pass sends nothing. Mutations: a failed task
/// taken as handled (never tried again), the re-import cleared despite the failure, the failure not counted.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_failed_rewrite_is_tried_again_in_the_next_pass() -> erris::Result<()> {
    let rig = rig(Duration::ZERO).await?;
    rig.connect("U1", "O1").await?;
    {
        let mut world = rig.world();
        world.todos.push(todo("T1", "pending", "Call Bob", None));
        world.tasks.push(old_task("k1", "Call Bob", "T1"));
        world.task_refusal = Some(axum::http::StatusCode::INTERNAL_SERVER_ERROR);
    }
    rig.ask_reimport("U1").await;
    be::len!(rig.rewrites(), 1)?;
    be::eq!(
        dm_texts(&rig),
        vec!["Synced. New tasks: 0, sent to Slack: 0, updated in OpenTodo: 0, failed: 1.".to_owned()]
    )?;

    rig.world().task_refusal = None;
    rig.commands.handle(sync_all("U1")).await;
    be::len!(rig.rewrites(), 2)?;
    let title = rig.world().tasks.first().and_then(|task| task.get("title").cloned());
    be::eq!(title, Some(json!("Call Bob")))?;
    be::eq!(
        dm_texts(&rig).last().cloned(),
        Some("Synced. New tasks: 0, sent to Slack: 0, updated in OpenTodo: 0, rewritten: 1.".to_owned())
    )?;
    {
        let mut world = rig.world();
        world.todos.push(todo("T2", "pending", "Call Ann", None));
        world.tasks.push(old_task("k2", "Call Ann", "T2"));
    }
    rig.commands.handle(sync_all("U1")).await;
    be::len!(rig.rewrites(), 2)?;
    Ok(())
}

/// A re-import whose lookup of one message's author fails (HTTP 500) rewrites the others, leaves that task's title and
/// description as they were, counts it put off, and rewrites it in a later pass once Slack answers. Mutations: a failed
/// lookup taken as "Slack will not say" (the task rewritten without its author and marked handled), a failure that
/// stops the rest of the re-import like a rate limit, the task not counted as put off.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_failed_lookup_leaves_the_task_to_a_later_reimport_pass() -> erris::Result<()> {
    let rig = rig(Duration::ZERO).await?;
    rig.connect("U1", "O1").await?;
    old_message_tasks(&rig, 3);
    rig.world().broken.insert(stamp(2));
    rig.ask_reimport("U1").await;
    be::eq!(rig.rewrites(), vec![rewrite_of("k1", &stamp(1)), rewrite_of("k3", &stamp(3))])?;
    let kept = rig.world().tasks.iter().find(|task| task.get("id") == Some(&json!("k2"))).cloned();
    let kept = be::some!(kept)?;
    be::eq!(kept.get("title"), Some(&json!("Slack: Call Bob")))?;
    be::eq!(kept.get("description"), Some(&json!("from Slack")))?;
    let summary = dm_texts(&rig).last().cloned().unwrap_or_default();
    be::contains!(summary, "rewritten: 2. Messages put off: 1")?;

    rig.world().broken.clear();
    rig.commands.handle(sync_all("U1")).await;
    be::eq!(rig.rewrites().get(2..).map(<[(String, Value)]>::to_vec), Some(vec![rewrite_of("k2", &stamp(2))]))?;
    Ok(())
}

/// A person whose token lacks `users:read` (Slack answers every `users.info` with `missing_scope`) still gets their
/// re-import: its tasks are rewritten without the author, it is over in one pass, and no message says it was given
/// up. A `users.info` that answers HTTP 500 instead still leaves the task as it was, put off to a later pass.
/// Mutations: every error of a lookup taken as failed (nothing rewritten, the re-import given up after three
/// passes), a refusal taken as a rate limit, a server error taken as Slack's refusal (the task rewritten without its
/// author for good).
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_refusal_to_name_the_author_does_not_hold_the_reimport() -> erris::Result<()> {
    let authored_by_a_user = |rig: &Rig, count: usize, refusal: (axum::http::StatusCode, &'static str)| {
        old_message_tasks(rig, count);
        let mut world = rig.world();
        for n in 1..=count {
            world.authors.insert(stamp(n), json!({ "user": "UA" }));
        }
        world.users_refusal = Some(refusal);
    };
    let rig = rig(Duration::ZERO).await?;
    let connection = rig.connect("U1", "O1").await?;
    authored_by_a_user(&rig, 2, (axum::http::StatusCode::OK, "missing_scope"));
    rig.ask_reimport("U1").await;
    let without_author = |ts: &str| {
        let header = "2023.11.14 · #general";
        let link = format!("[Open in Slack]({})", crate::test_rig::permalink("C1", ts));
        json!({
            "title": format!("{header}: Call Bob"),
            "description": format!("{link}\n\n{header}\n\nCall Bob"),
            "project_id": null,
            "section_id": null,
        })
    };
    let want = vec![("k1".to_owned(), without_author(&stamp(1))), ("k2".to_owned(), without_author(&stamp(2)))];
    be::eq!(rig.rewrites(), want)?;
    be::sure!(rig.fleet.person(connection.id).await.reimport.is_none(), "the re-import outlived its one pass")?;
    be::eq!(
        dm_texts(&rig),
        vec!["Synced. New tasks: 0, sent to Slack: 0, updated in OpenTodo: 0, rewritten: 2.".to_owned()]
    )?;

    let broken = crate::test_rig::rig(Duration::ZERO).await?;
    let connection = broken.connect("U1", "O1").await?;
    authored_by_a_user(&broken, 1, (axum::http::StatusCode::INTERNAL_SERVER_ERROR, "internal"));
    broken.ask_reimport("U1").await;
    be::empty!(broken.rewrites())?;
    be::sure!(broken.fleet.person(connection.id).await.reimport.is_some(), "a server error ended the re-import")?;
    let summary = dm_texts(&broken).last().cloned().unwrap_or_default();
    be::contains!(summary, "Messages put off: 1")?;
    Ok(())
}

/// A saved message of `user` in the workspace `T1`: a quiet full pass.
fn star_added(user: &str) -> Incoming {
    Incoming::StarAdded {
        user_id: user.to_owned(),
        team_id: "T1".to_owned(),
        channel_id: "C1".to_owned(),
        message_ts: "1.1".to_owned(),
    }
}

/// A re-import pass whose one rewrite OpenTodo refuses puts nothing off, yet the next pass is scheduled and the mark
/// kept for it. Mutation: the follow-up scheduled only for a pass that ended `Done` with something put off, which
/// left the mark to a pass days later.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_failed_rewrite_schedules_the_next_pass() -> erris::Result<()> {
    let rig = rig(Duration::ZERO).await?;
    let connection = rig.connect("U1", "O1").await?;
    {
        let mut world = rig.world();
        world.todos.push(todo("T1", "pending", "Call Bob", None));
        world.tasks.push(old_task("k1", "Call Bob", "T1"));
        world.task_refusal = Some(axum::http::StatusCode::INTERNAL_SERVER_ERROR);
    }
    rig.ask_reimport("U1").await;
    be::len!(rig.rewrites(), 1)?;
    let person = rig.fleet.person(connection.id).await;
    be::sure!(person.reimport.is_some(), "the re-import was dropped after one failed rewrite")?;
    be::sure!(person.delayed, "no next pass was scheduled for the re-import")?;
    Ok(())
}

/// Three passes in a row in which the re-import makes no progress (its one rewrite refused each time) give it up: the
/// mark is dropped and the person is told by direct message how many tasks were left; a quiet pass afterwards, with
/// OpenTodo taking rewrites again, rewrites nothing. Mutations: no count of idle passes (the re-import goes on for
/// good), no message, the mark kept after the message.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_reimport_without_progress_is_given_up_after_three_passes() -> erris::Result<()> {
    let rig = rig(Duration::ZERO).await?;
    let connection = rig.connect("U1", "O1").await?;
    {
        let mut world = rig.world();
        world.todos.push(todo("T1", "pending", "Call Bob", None));
        world.tasks.push(old_task("k1", "Call Bob", "T1"));
        world.task_refusal = Some(axum::http::StatusCode::INTERNAL_SERVER_ERROR);
    }
    rig.ask_reimport("U1").await;
    rig.commands.handle(sync_all("U1")).await;
    be::sure!(rig.fleet.person(connection.id).await.reimport.is_some(), "given up after two passes")?;
    be::sure!(!dm_texts(&rig).iter().any(|text| text.contains("The re-import")), "told after two passes")?;
    rig.commands.handle(sync_all("U1")).await;
    be::len!(rig.rewrites(), 3)?;
    be::sure!(rig.fleet.person(connection.id).await.reimport.is_none(), "the mark outlived three idle passes")?;
    let stopped: Vec<String> = dm_texts(&rig).into_iter().filter(|text| text.contains("The re-import")).collect();
    be::eq!(
        stopped,
        vec![
            "The re-import of tasks stopped: several syncs in a row could not move it forward. Tasks left as they \
             were: 1. To try again, press \"Re-import tasks\" on the Home tab."
                .to_owned()
        ]
    )?;

    rig.world().task_refusal = None;
    rig.commands.handle(star_added("U1")).await;
    be::len!(rig.rewrites(), 3)?;
    Ok(())
}

/// Three passes that fail before the re-import step (Slack limits the listing of to-dos) give the re-import up with the
/// message that names no number, since no pass counted what was left; so does a re-import whose first pass counted one
/// task left and whose two following passes failed that early. Mutations: the count read as 0 when no pass counted
/// it, an older pass's count kept by a pass that never reached the re-import.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_reimport_given_up_unread_names_no_count() -> erris::Result<()> {
    let rig = rig(Duration::ZERO).await?;
    rig.connect("U1", "O1").await?;
    stuck_reimport(&rig);
    rig.world().listing_limited = true;
    rig.ask_reimport("U1").await;
    rig.commands.handle(sync_all("U1")).await;
    rig.commands.handle(sync_all("U1")).await;
    let unnumbered = "The re-import of tasks stopped: several syncs in a row could not move it forward. To try \
                      again, press \"Re-import tasks\" on the Home tab.";
    let stopped = |rig: &Rig| -> Vec<String> {
        dm_texts(rig).into_iter().filter(|text| text.starts_with("The re-import")).collect()
    };
    be::eq!(stopped(&rig), vec![unnumbered.to_owned()])?;

    rig.world().listing_limited = false;
    rig.ask_reimport("U1").await;
    be::len!(rig.rewrites(), 1)?;
    rig.world().listing_limited = true;
    rig.commands.handle(sync_all("U1")).await;
    rig.commands.handle(sync_all("U1")).await;
    be::eq!(stopped(&rig), vec![unnumbered.to_owned(), unnumbered.to_owned()])?;
    Ok(())
}

/// A re-import whose passes only wait behind new tasks (the lookup of a new message's author is limited, so the
/// re-import gets none) keeps its mark through three of them in a row with no message, and a pass that has the lookups
/// rewrites its task. Mutation: a pass that never gave the re-import a lookup counted as idle (the re-import of a
/// person with many new saved messages given up).
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn passes_that_wait_behind_new_tasks_are_not_idle() -> erris::Result<()> {
    let rig = rig(Duration::ZERO).await?;
    let connection = rig.connect("U1", "O1").await?;
    old_message_tasks(&rig, 1);
    {
        let mut world = rig.world();
        let ts = stamp(100);
        world.todos.push(todo("N1", "pending", "Call Ann", Some(("C1", &ts))));
        world.authors.insert(ts.clone(), json!({ "username": "Jira" }));
        world.limited.insert(ts);
    }
    rig.ask_reimport("U1").await;
    rig.commands.handle(sync_all("U1")).await;
    rig.commands.handle(sync_all("U1")).await;
    be::eq!(rig.histories(), vec![stamp(100); 3])?;
    be::empty!(rig.rewrites())?;
    be::sure!(rig.fleet.person(connection.id).await.reimport.is_some(), "waiting passes gave the re-import up")?;
    be::sure!(!dm_texts(&rig).iter().any(|text| text.contains("The re-import")), "told it was given up")?;

    rig.world().limited.clear();
    rig.commands.handle(sync_all("U1")).await;
    be::eq!(rig.rewrites(), vec![rewrite_of("k1", &stamp(1))])?;
    Ok(())
}

/// Sync all pressed while a re-import's next pass waits: that pass then finds the cooldown running, and waits for its
/// end instead of ending, so the re-import still finishes by itself. Mutation: the delayed pass ending on a running
/// cooldown, while Sync all's own pass could not schedule one because it was scheduled already.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn sync_all_during_the_wait_does_not_break_the_reimport() -> erris::Result<()> {
    let second = Duration::from_secs(1);
    let rig = crate::test_rig::continued_rig(second, second).await?;
    rig.connect("U1", "O1").await?;
    old_message_tasks(&rig, 1);
    {
        let mut world = rig.world();
        world.todos.push(todo("M1", "pending", "Write the report", None));
        world.tasks.push(old_task("k9", "Write the report", "M1"));
        world.limited.insert(stamp(1));
    }
    rig.ask_reimport("U1").await;
    be::eq!(rig.rewrites().into_iter().map(|(task, _)| task).collect::<Vec<_>>(), vec!["k9".to_owned()])?;

    tokio::time::sleep(Duration::from_millis(500)).await;
    rig.clock.advance(second);
    rig.commands.handle(sync_all("U1")).await;
    be::len!(rig.rewrites(), 1)?;
    rig.world().limited.clear();
    let finished = crate::test_rig::until(|| rig.rewrites().iter().any(|(task, _)| task == "k1")).await;
    be::sure!(finished, "the re-import stopped after Sync all was pressed during its wait")?;
    be::eq!(rig.rewrites().last().cloned(), Some(rewrite_of("k1", &stamp(1))))?;
    Ok(())
}

/// A hand-typed to-do with an old-worded task whose rewrite OpenTodo refuses: a re-import that never moves forward.
fn stuck_reimport(rig: &Rig) {
    let mut world = rig.world();
    world.todos.push(todo("T1", "pending", "Call Bob", None));
    world.tasks.push(old_task("k1", "Call Bob", "T1"));
    world.task_refusal = Some(axum::http::StatusCode::INTERNAL_SERVER_ERROR);
}

/// Whether the person of connection `id` is free now and `check` holds of them.
fn person_is(rig: &Rig, id: i64, check: impl Fn(&crate::fleet::Person) -> bool) -> bool {
    rig.fleet.person_now(id).is_some_and(|person| check(&person))
}

/// A re-import's delayed passes that cannot read the connection (the store fails) each count as a pass without
/// progress and schedule the next one a continuation later, so after the pass that asked, two of them give the
/// re-import up with the message. Mutations: returning on a failed read with the mark set and nothing scheduled (the
/// mark left to resume days later), the failed read not counted, the next one scheduled after `Duration::ZERO`
/// (given up at once instead of a continuation apart).
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_delayed_pass_that_cannot_read_the_connection_counts_as_idle() -> erris::Result<()> {
    let second = Duration::from_secs(1);
    let rig = crate::test_rig::continued_rig(Duration::ZERO, second).await?;
    let connection = rig.connect("U1", "O1").await?;
    stuck_reimport(&rig);
    rig.ask_reimport("U1").await;
    let asked = std::time::Instant::now();
    sqlx::query("ALTER TABLE connection RENAME TO connection_away").execute(&rig.pool).await?;
    let counted = crate::test_rig::until(|| {
        person_is(&rig, connection.id, |person| {
            person.delayed && person.reimport.as_ref().is_some_and(|reimport| reimport.idle == 2)
        })
    })
    .await;
    be::sure!(counted, "a delayed pass that could not read the connection was not counted or scheduled no next")?;
    let given_up = crate::test_rig::until(|| person_is(&rig, connection.id, |person| person.reimport.is_none())).await;
    be::sure!(given_up, "the re-import outlived three passes without progress")?;
    be::sure!(asked.elapsed() >= Duration::from_millis(1500), "the next pass did not wait a continuation")?;
    be::len!(rig.rewrites(), 1)?;
    let stopped = dm_texts(&rig).into_iter().filter(|text| text.contains("The re-import of tasks stopped")).count();
    be::eq!(stopped, 1)?;
    Ok(())
}

/// A re-import whose connection is replaced before its delayed pass ends there: the pass does not run and the mark of
/// the old connection is cleared. Mutation: returning with the mark kept, to resume if that person entry ever passes.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_replaced_connection_ends_its_reimport() -> erris::Result<()> {
    let rig = crate::test_rig::continued_rig(Duration::ZERO, Duration::from_millis(300)).await?;
    let connection = rig.connect("U1", "O1").await?;
    stuck_reimport(&rig);
    rig.ask_reimport("U1").await;
    let replaced = rig.connect("U1", "O2").await?;
    be::sure!(replaced.id != connection.id, "the reconnect kept the row")?;
    let ended = crate::test_rig::until(|| {
        person_is(&rig, connection.id, |person| !person.delayed && person.reimport.is_none())
    })
    .await;
    be::sure!(ended, "the re-import of a replaced connection was kept")?;
    be::len!(rig.rewrites(), 1)?;
    be::sure!(!dm_texts(&rig).iter().any(|text| text.contains("The re-import")), "told about a reconnect")?;
    Ok(())
}

/// The night the tests of a kept snapshot keep it under.
const NIGHT: &str = "2026-12-17";

impl Rig {
    /// One full pass of `connection` run as `run`, holding the person and the service's pass slot as a caller does.
    async fn run_pass(&self, connection: &Connection, run: &Run<'_>) -> erris::Result<PassEnd> {
        let mut person = self.fleet.person(connection.id).await;
        let slot = self.fleet.pass_slot().await.ok_or_report("the full passes were shut down")?;
        Ok(self.fleet.full_pass(&self.store, connection, &mut person, slot, run).await)
    }

    /// The requests OpenTodo received that would change something: anything but a read.
    fn opentodo_writes(&self) -> Vec<String> {
        requests(&self.opentodo)
            .into_iter()
            .filter(|seen| seen.method != axum::http::Method::GET)
            .map(|seen| format!("{} {}", seen.method, seen.path))
            .collect()
    }
}

/// A pass as a person asks for it, keeping the snapshot of [`NIGHT`] in `store`.
fn keeping(store: &store::Store) -> Run<'_> {
    Run { keep: Some(Keep { store, night: NIGHT }), ..Run::asked() }
}

/// A hand-typed to-do Slack lists with the due `date_due`, created at 1.
fn due_todo(id: &str, status: &str, date_due: i64) -> Value {
    json!({
        "id": id, "title": "Call Bob", "status": status, "date_created": 1, "date_due": date_due,
        "source_type": "manual"
    })
}

fn kept(todo_id: &str, done: bool, due: Option<i64>) -> SnapshotTodo {
    SnapshotTodo { todo_id: todo_id.to_owned(), done, due }
}

/// U1's snapshot of [`NIGHT`] holding `todos`.
fn snapshot_of_u1(todos: Vec<SnapshotTodo>) -> Vec<Snapshot> {
    vec![Snapshot { slack_team_id: "T1".to_owned(), slack_user_id: "U1".to_owned(), todos }]
}

/// A pass that keeps a snapshot stores exactly what Slack listed: each to-do's id, whether it is done, and its due
/// to the second, none where Slack wrote a cleared due (the creation time); the pass then sends as it would. A
/// second pass of the same night, over a list that changed meanwhile, still ends done and leaves the first snapshot
/// as it was. That the snapshot comes before the sends is pinned by the pass that cannot keep it, below.
/// Mutations: the due floored to the minute, `done` read from another status, a cleared due kept as a due, the
/// snapshot not kept, the night's existing snapshot (`Ok(false)`) read as a failure, the snapshot replaced.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_pass_keeps_the_snapshot_of_what_slack_listed() -> erris::Result<()> {
    let rig = rig(Duration::ZERO).await?;
    let connection = rig.connect("U1", "O1").await?;
    {
        let mut world = rig.world();
        world.todos.extend([
            due_todo("T1", "pending", 1_765_000_037),
            todo("T2", "completed", "Call Ann", None),
            due_todo("T3", "snoozed", 1),
        ]);
        world.tasks.push(task("k1", "Call Bob", "T1", Some(5)));
    }
    rig.store.remember_pair(connection.id, "T1", "k1", PENDING, None).await?;
    let first = rig.run_pass(&connection, &keeping(&rig.store)).await?;
    be::sure!(matches!(first, PassEnd::Done(_)), "{first:?}")?;
    be::eq!(rig.updates(), vec![update("T1", "completed")])?;
    let want =
        snapshot_of_u1(vec![kept("T1", false, Some(1_765_000_037)), kept("T2", true, None), kept("T3", false, None)]);
    be::eq!(rig.store.snapshots(NIGHT, Some("U1")).await?, want)?;

    rig.world().todos = vec![due_todo("T1", "completed", 1_765_000_037)];
    let second = rig.run_pass(&connection, &keeping(&rig.store)).await?;
    be::sure!(matches!(second, PassEnd::Done(_)), "{second:?}")?;
    be::eq!(rig.store.snapshots(NIGHT, Some("U1")).await?, want)?;
    Ok(())
}

/// A pass whose snapshot cannot be kept (the night is no date) fails after its two reads and sends nothing to Slack
/// or OpenTodo and remembers nothing; the same pass with a good night sends both. Mutations: the failure to keep
/// ignored, the snapshot kept after the sends.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_pass_that_cannot_keep_its_snapshot_sends_nothing() -> erris::Result<()> {
    let rig = rig(Duration::ZERO).await?;
    let connection = rig.connect("U1", "O1").await?;
    {
        let mut world = rig.world();
        world.todos.extend([todo("T1", "pending", "Call Bob", None), todo("T2", "pending", "Call Ann", None)]);
        world.tasks.push(task("k1", "Call Bob", "T1", Some(5)));
    }
    rig.store.remember_pair(connection.id, "T1", "k1", PENDING, None).await?;
    let no_date = Run { keep: Some(Keep { store: &rig.store, night: "tonight" }), ..Run::asked() };
    be::eq!(rig.run_pass(&connection, &no_date).await?, PassEnd::Failed)?;
    be::len!(rig.slack_calls("todos.list"), 1)?;
    be::empty!(rig.updates())?;
    be::empty!(rig.opentodo_writes())?;
    be::eq!(rig.memory(connection.id, "T1").await?, Some(PENDING))?;
    be::empty!(rig.store.snapshot_nights(None).await?)?;

    let end = rig.run_pass(&connection, &keeping(&rig.store)).await?;
    be::eq!(end, PassEnd::Done(Outcome { created: 1, to_slack: 1, ..Outcome::default() }))?;
    be::eq!(rig.updates(), vec![update("T1", "completed")])?;
    be::eq!(rig.opentodo_writes(), vec!["POST /api/v1/tasks".to_owned()])?;
    be::eq!(rig.memory(connection.id, "T1").await?, Some(DONE))?;
    Ok(())
}

/// A shown pass lists, plans and keeps its snapshot, sends and creates nothing, rewrites nothing for a re-import
/// and remembers nothing; it starts the cooldown, leaves the update Slack refused refused (the next watch round still
/// does not send it), leaves the re-import exactly as it was, uncounted, leaves `last_done` unset and is not counted
/// in the metrics, and returns the counts the sent pass then has, the re-import's rewrite aside. The same pass sent
/// does all of it. Mutations: `last_pass` not set, `refused` cleared, the re-import carried on or counted (its idle
/// count moves, or the shown pass rewrites the task), `last_done` replaced, a send or a memory written, the pass
/// counted in `pass_ended`, the snapshot not kept in a shown pass, other counts than `describe`'s.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_shown_pass_sends_nothing_and_leaves_the_person_as_it_was() -> erris::Result<()> {
    let rig = rig(Duration::from_secs(3600)).await?;
    let connection = rig.connect("U1", "O1").await?;
    {
        let mut world = rig.world();
        world.todos.extend([
            todo("T1", "pending", "Call Bob", None),
            todo("T2", "pending", "Call Ann", None),
            todo("T3", "pending", "Call Cid", None),
        ]);
        world.tasks.extend([task("k1", "Call Bob", "T1", Some(5)), old_task("k3", "Call Cid", "T3")]);
        world.update = UpdateAnswer::Refused("not_allowed");
    }
    rig.store.remember_pair(connection.id, "T1", "k1", PENDING, None).await?;
    rig.store.remember_pair(connection.id, "T3", "k3", PENDING, None).await?;
    rig.watch_rounds(1).await;
    be::eq!(rig.updates(), vec![update("T1", "completed")])?;
    rig.world().update = UpdateAnswer::Took;
    {
        let mut person = rig.fleet.person(connection.id).await;
        be::none!(rig.fleet.cooldown_left(&person))?;
        person.reimport = Some(Reimport::default());
    }

    let show = Run { show: true, ..keeping(&rig.store) };
    let shown = rig.run_pass(&connection, &show).await?;
    be::len!(rig.slack_calls("todos.list"), 1)?;
    be::len!(rig.updates(), 1)?;
    be::empty!(rig.opentodo_writes())?;
    be::eq!(rig.memory(connection.id, "T1").await?, Some(PENDING))?;
    be::none!(rig.memory(connection.id, "T2").await?)?;
    be::len!(rig.store.snapshots(NIGHT, Some("U1")).await?, 1)?;
    be::eq!(sample(&rig.metrics, "todosync_passes_total{end=\"done\"}")?, Some("0".to_owned()))?;
    {
        let person = rig.fleet.person(connection.id).await;
        be::some!(rig.fleet.cooldown_left(&person))?;
        be::none!(person.last_done)?;
        let reimport = be::some!(person.reimport.as_ref())?;
        be::eq!((reimport.idle, reimport.left, reimport.done, reimport.handled.len()), (0, None, false, 0))?;
    }
    rig.watch_rounds(1).await;
    be::len!(rig.updates(), 1, "the shown pass let the refused update go")?;

    let sent = rig.run_pass(&connection, &Run::asked()).await?;
    let PassEnd::Done(outcome) = sent else { return Err(erris::report!("the sent pass ended {sent:?}")) };
    be::eq!(outcome, Outcome { created: 1, to_slack: 1, reworded: 1, ..Outcome::default() })?;
    be::eq!(shown, PassEnd::Done(Outcome { reworded: 0, ..outcome }))?;
    be::eq!(rig.updates(), vec![update("T1", "completed"), update("T1", "completed")])?;
    be::eq!(rig.memory(connection.id, "T1").await?, Some(DONE))?;
    be::eq!(rig.rewrites().into_iter().map(|(task, _)| task).collect::<Vec<_>>(), vec!["k3".to_owned()])?;
    be::eq!(sample(&rig.metrics, "todosync_passes_total{end=\"done\"}")?, Some("1".to_owned()))?;
    let person = rig.fleet.person(connection.id).await;
    be::some!(person.last_done)?;
    be::none!(person.reimport.as_ref())?;
    Ok(())
}

/// Shown passes that meet a dead token end as `DeadToken` but are not counted towards disabling: three in a row
/// leave the connection active, where three sent passes disable it. Mutation: a shown pass settled.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_shown_pass_never_counts_a_dead_token() -> erris::Result<()> {
    let rig = rig(Duration::ZERO).await?;
    let connection = rig.connect("U1", "O1").await?;
    rig.world().slack_dead = true;
    let show = Run { show: true, ..Run::asked() };
    for _ in 0..3 {
        be::eq!(rig.run_pass(&connection, &show).await?, PassEnd::DeadToken)?;
    }
    be::eq!(rig.active().await?, vec![connection.id])?;
    for _ in 0..3 {
        be::eq!(rig.run_pass(&connection, &Run::asked()).await?, PassEnd::DeadToken)?;
    }
    be::empty!(rig.active().await?)?;
    Ok(())
}

/// A pass is given up at its own time limit: against an OpenTodo that answers half a second late, a pass given a
/// tenth of a second fails, and the same pass as a person asks for it ends done. Mutation: `PASS_TIMEOUT` used in
/// place of the run's limit.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_pass_is_given_up_at_its_own_time_limit() -> erris::Result<()> {
    let rig = paced_rig(Duration::ZERO, Duration::from_millis(500)).await?;
    let connection = rig.connect("U1", "O1").await?;
    let short = Run { time_limit: Duration::from_millis(100), ..Run::asked() };
    be::eq!(rig.run_pass(&connection, &short).await?, PassEnd::Failed)?;
    be::sure!(matches!(rig.run_pass(&connection, &Run::asked()).await?, PassEnd::Done(_)), "the asked pass failed")?;
    Ok(())
}
