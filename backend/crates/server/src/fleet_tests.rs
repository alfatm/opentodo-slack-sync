//! Tests of the OpenTodo watch and of the full pass against stateful stand-ins for Slack and OpenTodo and a store of
//! its own (`just test-db`).

use crate::test_rig::{Rig, UpdateAnswer, rig, task, text, todo};
use crate::test_support::requests;
use erris::be;
use erris::prelude::*;
use serde_json::{Value, json};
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

/// The texts of the direct messages the bot sent, in order.
fn dm_texts(rig: &Rig) -> Vec<String> {
    rig.slack_calls("chat.postMessage").iter().map(|seen| text(seen).to_owned()).collect()
}

/// A new to-do of a message gets a task titled with the message's date, `#channel` and the author (a user by the name
/// Slack shows, a bot by the name it posted under), and its description holds the link to the web address and the
/// same header; Slack is asked the name of a channel once for two to-dos in it. Mutations: the sources not looked up
/// or not handed to the second plan, the label of a channel not cached, the author's id in place of their name, the
/// label without its `#`, the app link while the person has none.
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
    be::eq!(
        rig.titles(),
        vec!["14.11.2023 22:13 · #general · Ann: Call Bob", "14.11.2023 22:14 · #general · Jira: Call Ann"]
    )?;
    let description = rig.world().tasks.first().and_then(|task| task.get("description").cloned());
    let link = "[Открыть в Slack](https://x.slack.com/archives/C1/p1700000000000100)";
    be::eq!(description, Some(json!(format!("{link}\n\n14.11.2023 22:13 · #general · Ann\n\nCall Bob"))))?;
    be::len!(rig.slack_calls("conversations.info"), 1)?;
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
    be::eq!(rig.titles(), vec!["14.11.2023 22:13 · @Bob · Bob: Call Bob", "14.11.2023 22:14 · @Ann · Ann: Call Ann"])?;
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
    be::eq!(rig.titles(), vec!["14.11.2023 22:13 · #general · Jira: Call Bob", "Write the report"])?;
    be::eq!(rig.histories(), vec![stamps[0].to_owned(), stamps[1].to_owned()])?;
    be::none!(rig.memory(connection.id, "T2").await?)?;
    be::none!(rig.memory(connection.id, "T3").await?)?;
    be::eq!(
        dm_texts(&rig),
        vec![
            "Сверено: новых задач — 2, отправлено в Slack — 0, обновлено в OpenTodo — 0. Отложено сообщений — 2: Slack \
             ограничивает число запросов. Продолжу сам через минуту."
                .to_owned()
        ]
    )?;

    rig.world().limited.clear();
    rig.commands.handle(sync_all("U1")).await;
    be::eq!(
        rig.titles(),
        vec![
            "14.11.2023 22:13 · #general · Jira: Call Bob",
            "Write the report",
            "14.11.2023 22:14 · #general · Jira: Call Bob",
            "14.11.2023 22:15 · #general · Jira: Call Bob",
        ]
    )?;
    be::eq!(
        dm_texts(&rig).last().cloned(),
        Some("Сверено: новых задач — 2, отправлено в Slack — 0, обновлено в OpenTodo — 0.".to_owned())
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
        vec![
            "14.11.2023 22:13 · #general: Call Bob",
            "14.11.2023 22:14 · Jira: Call Ann",
            "14.11.2023 22:15 · #general: Call Eve",
        ]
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
    be::empty!(rig.store.pair_memories(other.id).await?)?;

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
    be::eq!(titles.first().map(String::as_str), Some("14.11.2023 22:13 · @ann, @bob, @carl · Jira: Call Bob"))?;
    be::len!(rig.histories(), cap)?;
    Ok(())
}
