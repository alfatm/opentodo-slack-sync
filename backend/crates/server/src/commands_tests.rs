//! Tests of what a person can trigger, through [`crate::commands::Commands::handle`] against stateful stand-ins for
//! Slack and OpenTodo and a store of its own (`just test-db`).

use crate::test_rig::{ORIGIN, Rig, button, buttons, paced_rig, rig, task, text, todo, until};
use crate::test_support::{Seen, requests};
use axum::http::{Method, StatusCode};
use erris::be;
use erris::prelude::*;
use serde_json::{Value, json};
use slack::Incoming;
use std::time::Duration;

const LONG: Duration = Duration::from_secs(3600);

impl Rig {
    /// The tasks OpenTodo was asked to create, in order.
    fn creations(&self) -> Vec<Seen> {
        requests(&self.opentodo)
            .into_iter()
            .filter(|seen| seen.method == Method::POST && seen.path == "/api/v1/tasks")
            .collect()
    }

    fn listings(&self) -> usize {
        self.slack_calls("todos.list").len()
    }

    /// The direct messages the bot sent, in order.
    fn dms(&self) -> Vec<Seen> {
        self.slack_calls("chat.postMessage")
    }

    async fn sync_all(&self, user: &str) {
        let shortcut = Incoming::GlobalShortcut {
            callback_id: "sync_all".to_owned(),
            user_id: user.to_owned(),
            team_id: "T1".to_owned(),
        };
        self.commands.handle(shortcut).await;
    }

    async fn star(&self, user: &str) {
        self.commands.handle(star(user, "T1")).await;
    }

    /// The direct messages the bot sent to `user`, as text, in order.
    fn dms_to(&self, user: &str) -> Vec<String> {
        self.dms()
            .iter()
            .filter(|seen| seen.body.get("channel").and_then(Value::as_str) == Some(user))
            .map(|seen| text(seen).to_owned())
            .collect()
    }

    /// The listings of Slack's to-dos made with `user`'s token.
    fn listings_of(&self, user: &str) -> usize {
        let bearer = format!("Bearer xoxp-secret-{user}");
        self.slack_calls("todos.list").iter().filter(|seen| seen.authorization.as_deref() == Some(&bearer)).count()
    }
}

/// `user` saved a message in the workspace `team`.
fn star(user: &str, team: &str) -> Incoming {
    Incoming::StarAdded {
        user_id: user.to_owned(),
        team_id: team.to_owned(),
        channel_id: "C1".to_owned(),
        message_ts: "5.5".to_owned(),
    }
}

const QUEUED: &str = "Сверка в очереди: сейчас сверяется другой человек.";
const NOTHING_DONE: &str = "Сверено: новых задач — 0, отправлено в Slack — 0, обновлено в OpenTodo — 0.";

fn last(seen: &[Seen]) -> erris::Result<&Seen> {
    be::some!(seen.last()).track()
}

/// The buttons of a reply naming the open task `id`.
fn task_buttons(id: &str) -> Vec<(String, String, String)> {
    vec![
        button("Открыть", "open_task", &format!("{ORIGIN}/?task={id}")),
        button("Выполнено", "task_done", id),
        button("Убрать", "task_remove", id),
    ]
}

fn connect_button() -> Vec<(String, String, String)> {
    vec![button("Подключить", "connect", &format!("{ORIGIN}/api/slack-sync/connect"))]
}

fn origin_field(seen: &Seen, name: &str) -> String {
    seen.body.get("origin").and_then(|origin| origin.get(name)).and_then(Value::as_str).unwrap_or_default().to_owned()
}

/// `add_task` makes one task in the Inbox under the message's key, with the message's web address as its origin
/// address, and answers privately with the title and the buttons Открыть / Выполнено / Убрать naming the new task;
/// asked again for the same message it makes nothing and says the task exists. Slack's to-do list is never read.
/// Mutations: the origin keyed by anything but the message, the permalink dropped, the existing task not looked for
/// (a second POST), a button missing or naming another task, a listing of Slack.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn add_task_makes_one_task_per_message_and_answers_with_its_buttons() -> erris::Result<()> {
    let rig = rig(LONG).await?;
    rig.connect("U1", "O1").await?;
    rig.commands.handle(rig.message_shortcut("add_task", "U1", "1700000000.000100", "Call Bob")).await;

    let creations = rig.creations();
    be::len!(creations, 1)?;
    let created = last(&creations)?;
    be::eq!(origin_field(created, "id"), "message:C1:1700000000.000100")?;
    be::eq!(origin_field(created, "url"), "https://x.slack.com/archives/C1/p1700000000000100")?;
    be::eq!(created.body.get("title"), Some(&json!("14.11.2023 22:13: Call Bob")))?;
    let replies = rig.replies();
    let reply = last(&replies)?;
    be::eq!(text(reply), "Добавлено в OpenTodo: 14.11.2023 22:13: Call Bob")?;
    be::eq!(buttons(reply), task_buttons("k1"))?;
    be::eq!(reply.body.get("replace_original"), Some(&json!(false)))?;

    rig.commands.handle(rig.message_shortcut("add_task", "U1", "1700000000.000100", "Call Bob")).await;
    be::len!(rig.creations(), 1)?;
    let replies = rig.replies();
    be::len!(replies, 2)?;
    let reply = last(&replies)?;
    be::eq!(text(reply), "Эта задача уже есть в OpenTodo: 14.11.2023 22:13: Call Bob")?;
    be::eq!(buttons(reply), task_buttons("k1"))?;
    be::eq!(rig.listings(), 0)?;
    Ok(())
}

/// A task made by `add_task` says who wrote the message and where, in its title and the reply; asked again for the
/// same message, the existing task is answered without asking Slack anything about the message; a message whose
/// lookup Slack limits still gets its task at once, without the header. Mutations: no lookup before making the task,
/// a lookup for a task that exists, a limited lookup refusing or putting off the task.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn add_task_says_who_wrote_the_message_and_where() -> erris::Result<()> {
    let rig = rig(LONG).await?;
    rig.connect("U1", "O1").await?;
    {
        let mut world = rig.world();
        world.authors.insert("1700000000.000100".to_owned(), json!({ "user": "UA" }));
        world.channels.insert("C1".to_owned(), json!({ "name": "general" }));
        world.users.insert("UA".to_owned(), "Ann".to_owned());
        world.limited.insert("1700000060.000200".to_owned());
    }
    rig.commands.handle(rig.message_shortcut("add_task", "U1", "1700000000.000100", "Call Bob")).await;
    be::eq!(text(last(&rig.replies())?), "Добавлено в OpenTodo: 14.11.2023 22:13 · #general · Ann: Call Bob")?;
    rig.commands.handle(rig.message_shortcut("add_task", "U1", "1700000000.000100", "Call Bob")).await;
    be::eq!(
        text(last(&rig.replies())?),
        "Эта задача уже есть в OpenTodo: 14.11.2023 22:13 · #general · Ann: Call Bob"
    )?;
    be::eq!(rig.histories(), vec!["1700000000.000100".to_owned()])?;
    be::len!(rig.slack_calls("conversations.info"), 1)?;

    rig.commands.handle(rig.message_shortcut("add_task", "U1", "1700000060.000200", "Call Ann")).await;
    be::eq!(text(last(&rig.replies())?), "Добавлено в OpenTodo: 14.11.2023 22:14: Call Ann")?;
    be::eq!(rig.titles(), vec!["14.11.2023 22:13 · #general · Ann: Call Bob", "14.11.2023 22:14: Call Ann"])?;
    Ok(())
}

/// Someone without an active connection (never connected, or disabled) is told to connect, with the one button that
/// opens the connect page: privately for a message shortcut, as a direct message for the global one; a message they
/// save is passed by. OpenTodo is never asked, nor Slack for anything but the answer. Mutations: a stranger's
/// request carried on, a disabled connection taken as active, the wrong address or channel for the answer, an
/// answer to a saved message.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn someone_not_connected_is_told_to_connect_and_nothing_else_happens() -> erris::Result<()> {
    let rig = rig(LONG).await?;
    let disabled = rig.connect("U8", "O8").await?;
    rig.store.disable(disabled.id, "token_revoked").await?;
    for user in ["U9", "U8"] {
        rig.commands.handle(rig.message_shortcut("add_task", user, "1.1", "Call Bob")).await;
        let replies = rig.replies();
        let reply = last(&replies)?;
        be::eq!(text(reply), "Сначала подключите OpenTodo к Slack.")?;
        be::eq!(buttons(reply), connect_button())?;
    }
    rig.sync_all("U9").await;
    rig.star("U9").await;
    let dms = rig.dms();
    be::len!(dms, 1)?;
    let dm = last(&dms)?;
    be::eq!(dm.body.get("channel"), Some(&json!("U9")))?;
    be::eq!(text(dm), "Сначала подключите OpenTodo к Slack.")?;
    be::eq!(buttons(dm), connect_button())?;
    be::empty!(requests(&rig.opentodo))?;
    let other_calls = requests(&rig.slack)
        .into_iter()
        .filter(|seen| !seen.path.starts_with("/hooks/") && seen.path != "/api/chat.postMessage")
        .count();
    be::eq!(other_calls, 0)?;
    be::len!(rig.replies(), 2)?;
    Ok(())
}

/// `sync_all` runs a full pass and sends its summary as a direct message; asked again inside the cooldown it lists
/// nothing and says how long to wait; once the cooldown is over it runs again. Mutations: the cooldown not checked,
/// a refused request still passing, the cooldown never running out, the wrong summary.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn sync_all_passes_and_answers_and_waits_out_the_cooldown() -> erris::Result<()> {
    let rig = rig(Duration::from_secs(30)).await?;
    rig.connect("U1", "O1").await?;
    rig.world().todos.push(todo("T1", "pending", "Call Bob", None));

    rig.sync_all("U1").await;
    be::eq!(rig.listings(), 1)?;
    let dms = rig.dms();
    be::eq!(text(last(&dms)?), "Сверено: новых задач — 1, отправлено в Slack — 0, обновлено в OpenTodo — 0.")?;
    be::eq!(last(&dms)?.body.get("channel"), Some(&json!("U1")))?;

    rig.sync_all("U1").await;
    be::eq!(rig.listings(), 1)?;
    be::eq!(text(last(&rig.dms())?), "Сверка была только что. Повторите через 30 с.")?;

    rig.clock.advance(Duration::from_secs(30));
    rig.sync_all("U1").await;
    be::eq!(rig.listings(), 2)?;
    be::eq!(text(last(&rig.dms())?), "Сверено: новых задач — 0, отправлено в Slack — 0, обновлено в OpenTodo — 0.")?;
    be::len!(rig.creations(), 1)?;
    Ok(())
}

/// `sync_message` makes the message's task when it has none, then runs a full pass and answers with the summary and
/// the task's buttons; inside the cooldown it still makes the task of another message, lists nothing and says to
/// wait. Mutations: the task not ensured first, the task not ensured when the cooldown refuses the pass, the pass run
/// inside the cooldown, the buttons of the message's task missing.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn sync_message_ensures_the_task_then_passes() -> erris::Result<()> {
    let rig = rig(LONG).await?;
    rig.connect("U1", "O1").await?;
    rig.commands.handle(rig.message_shortcut("sync_message", "U1", "1.1", "Call Bob")).await;
    let creations = rig.creations();
    be::len!(creations, 1)?;
    be::eq!(origin_field(last(&creations)?, "id"), "message:C1:1.1")?;
    be::eq!(rig.listings(), 1)?;
    let replies = rig.replies();
    let reply = last(&replies)?;
    be::eq!(text(reply), "Сверено: новых задач — 0, отправлено в Slack — 0, обновлено в OpenTodo — 0.")?;
    be::eq!(buttons(reply), task_buttons("k1"))?;

    rig.commands.handle(rig.message_shortcut("sync_message", "U1", "2.2", "Call Ann")).await;
    let creations = rig.creations();
    be::len!(creations, 2)?;
    be::eq!(origin_field(last(&creations)?, "id"), "message:C1:2.2")?;
    be::eq!(rig.listings(), 1)?;
    be::eq!(text(last(&rig.replies())?), "Сверка была только что. Повторите через 3600 с.")?;
    Ok(())
}

/// A saved message runs a full pass at once; two more inside the cooldown give exactly one more pass, at its end,
/// and nobody is answered. Mutations: no pass for a saved message, the later ones dropped (no delayed pass), each
/// later one passing on its own (three passes), the cooldown ignored, an answer sent.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn saved_messages_inside_the_cooldown_give_one_delayed_pass() -> erris::Result<()> {
    let rig = rig(Duration::from_secs(1)).await?;
    rig.connect("U1", "O1").await?;
    rig.star("U1").await;
    be::eq!(rig.listings(), 1)?;
    rig.star("U1").await;
    rig.star("U1").await;
    be::eq!(rig.listings(), 1)?;
    let mut waited = 0;
    while rig.listings() < 2 && waited < 50 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        waited += 1;
    }
    be::eq!(rig.listings(), 2)?;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    be::eq!(rig.listings(), 2)?;
    be::empty!(rig.replies())?;
    be::empty!(rig.dms())?;
    Ok(())
}

/// `task_done` completes the task with the person's token and replaces the reply with «Выполнено» and the one button
/// Открыть; `task_remove` moves the task to the Trash and replaces the reply with no button; a task OpenTodo refuses
/// (403) is answered «недоступна». Slack's to-dos are not touched. Mutations: no `completed_at` sent, the wrong
/// task, the reply added instead of replacing, a refusal read as success, Slack updated by a button.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn the_buttons_complete_or_remove_the_task_and_replace_the_reply() -> erris::Result<()> {
    let rig = rig(LONG).await?;
    rig.connect("U1", "O1").await?;
    rig.world().tasks.extend([task("k1", "Call Bob", "message:C1:1.1", None), task("k2", "Call Ann", "T2", None)]);

    rig.commands.handle(rig.button("task_done", "U1", "k1")).await;
    let patch = requests(&rig.opentodo).into_iter().find(|seen| seen.method == Method::PATCH);
    let patch = be::some!(patch)?;
    be::eq!(patch.path, "/api/v1/tasks/k1")?;
    be::sure!(patch.body.get("completed_at").is_some_and(Value::is_i64), "{:?}", patch.body)?;
    be::eq!(patch.authorization.as_deref(), Some("Bearer ot-secret-O1"))?;
    let replies = rig.replies();
    let reply = last(&replies)?;
    be::eq!(text(reply), "Выполнено: Call Bob")?;
    be::eq!(buttons(reply), vec![button("Открыть", "open_task", &format!("{ORIGIN}/?task=k1"))])?;
    be::eq!(reply.body.get("replace_original"), Some(&json!(true)))?;

    rig.commands.handle(rig.button("task_remove", "U1", "k2")).await;
    let deletes: Vec<String> = requests(&rig.opentodo)
        .into_iter()
        .filter(|seen| seen.method == Method::DELETE)
        .map(|seen| seen.path)
        .collect();
    be::eq!(deletes, vec!["/api/v1/tasks/k2".to_owned()])?;
    let replies = rig.replies();
    let reply = last(&replies)?;
    be::eq!(text(reply), "Убрано в корзину.")?;
    be::empty!(buttons(reply))?;
    be::eq!(reply.body.get("replace_original"), Some(&json!(true)))?;

    rig.world().task_refusal = Some(StatusCode::FORBIDDEN);
    rig.commands.handle(rig.button("task_done", "U1", "k1")).await;
    be::eq!(text(last(&rig.replies())?), "Не получилось: задача недоступна.")?;
    let slack_calls = requests(&rig.slack).into_iter().filter(|seen| !seen.path.starts_with("/hooks/")).count();
    be::eq!(slack_calls, 0)?;
    Ok(())
}

/// A full pass Slack rate-limits is answered «Slack просит подождать»; one whose token Slack refuses as revoked is
/// answered «Подключение перестало работать» with the connect button, and three such passes in a row disable the
/// connection, while a pass that works between them starts the count over. Mutations: the rate limit or the dead
/// token answered as a plain failure, the connect button missing, the count kept across a working pass, a single
/// dead pass disabling.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_failed_full_pass_says_why_and_dead_passes_disable_the_connection() -> erris::Result<()> {
    let rig = rig(Duration::ZERO).await?;
    let connection = rig.connect("U1", "O1").await?;
    rig.world().listing_limited = true;
    rig.sync_all("U1").await;
    be::eq!(text(last(&rig.dms())?), "Slack просит подождать. Попробуйте через минуту.")?;
    rig.world().listing_limited = false;

    for dead in [true, true, false, true, true] {
        rig.world().slack_dead = dead;
        rig.sync_all("U1").await;
    }
    be::eq!(rig.active().await?, vec![connection.id])?;
    let dms = rig.dms();
    let dm = last(&dms)?;
    be::eq!(text(dm), "Подключение перестало работать. Подключите заново.")?;
    be::eq!(buttons(dm), connect_button())?;
    rig.sync_all("U1").await;
    be::empty!(rig.active().await?)?;
    be::eq!(rig.reason(connection.id).await?.as_deref(), Some("Slack token no longer works"))?;
    Ok(())
}

/// Two `add_task` of one person for the same message at once do not overlap: the second waits, finds the task the
/// first made, and makes none. OpenTodo answers slowly so that, unguarded, both would list before either created.
/// Mutation: the per-connection lock dropped (two tasks).
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn two_requests_of_one_person_do_not_overlap() -> erris::Result<()> {
    let rig = paced_rig(LONG, Duration::from_millis(150)).await?;
    rig.connect("U1", "O1").await?;
    let first = rig.message_shortcut("add_task", "U1", "1.1", "Call Bob");
    let second = rig.message_shortcut("add_task", "U1", "1.1", "Call Bob");
    tokio::join!(rig.commands.handle(first), rig.commands.handle(second));
    be::len!(rig.creations(), 1)?;
    let mut said: Vec<String> = rig.replies().iter().map(|reply| text(reply).to_owned()).collect();
    said.sort();
    be::eq!(
        said,
        vec![
            "Добавлено в OpenTodo: 01.01.1970 00:00: Call Bob".to_owned(),
            "Эта задача уже есть в OpenTodo: 01.01.1970 00:00: Call Bob".to_owned(),
        ]
    )?;
    Ok(())
}

/// While another person's pass holds the service's one slot, a pass that must wait first tells its person so: as a
/// direct message for `sync_all`, as a reply for `sync_message`; each then gets its normal answer once its pass is
/// done. A pass that finds the slot free says nothing of a queue. Mutations: no notice, the notice to the wrong place,
/// the notice instead of the answer, a notice when nothing waits.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_queued_pass_says_so_then_answers() -> erris::Result<()> {
    let rig = rig(Duration::ZERO).await?;
    for (slack, opentodo) in [("U1", "O1"), ("U2", "O2"), ("U3", "O3")] {
        rig.connect(slack, opentodo).await?;
    }
    let slot = be::some!(rig.fleet.pass_slot_now())?;
    let release = async {
        let queued = until(|| {
            rig.dms_to("U2") == vec![QUEUED.to_owned()] && rig.replies().iter().any(|reply| text(reply) == QUEUED)
        })
        .await;
        drop(slot);
        queued
    };
    let (queued, (), ()) = tokio::join!(
        release,
        rig.sync_all("U2"),
        rig.commands.handle(rig.message_shortcut("sync_message", "U3", "1.1", "Call Bob")),
    );
    be::sure!(queued, "no queue notice arrived")?;
    be::eq!(rig.dms_to("U2"), vec![QUEUED.to_owned(), NOTHING_DONE.to_owned()])?;
    let replies: Vec<String> = rig.replies().iter().map(|reply| text(reply).to_owned()).collect();
    be::eq!(replies, vec![QUEUED.to_owned(), NOTHING_DONE.to_owned()])?;

    rig.sync_all("U1").await;
    be::eq!(rig.dms_to("U1"), vec![NOTHING_DONE.to_owned()])?;
    Ok(())
}

/// An item from a workspace other than the connection's is answered as from someone not connected, and nothing else
/// is done: a shortcut, a button, a saved message. Mutations: the workspace not compared (the task made, the pass
/// run), the comparison made against the wrong value, an answer to a saved message.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn an_item_from_another_workspace_is_not_connected() -> erris::Result<()> {
    let rig = rig(Duration::ZERO).await?;
    rig.connect("U1", "O1").await?;
    let shortcut = Incoming::MessageShortcut {
        callback_id: "add_task".to_owned(),
        user_id: "U1".to_owned(),
        team_id: "T2".to_owned(),
        channel_id: "C1".to_owned(),
        message_ts: "1.1".to_owned(),
        text: "Call Bob".to_owned(),
        response_url: rig.response_url(),
    };
    rig.commands.handle(shortcut).await;
    let button = Incoming::Button {
        action_id: "task_done".to_owned(),
        value: "k1".to_owned(),
        user_id: "U1".to_owned(),
        team_id: "T2".to_owned(),
        response_url: Some(rig.response_url()),
    };
    rig.commands.handle(button).await;
    let global = Incoming::GlobalShortcut {
        callback_id: "sync_all".to_owned(),
        user_id: "U1".to_owned(),
        team_id: "T2".to_owned(),
    };
    rig.commands.handle(global).await;
    rig.commands.handle(star("U1", "T2")).await;

    let replies = rig.replies();
    be::len!(replies, 2)?;
    for reply in &replies {
        be::eq!(text(reply), "Сначала подключите OpenTodo к Slack.")?;
        be::eq!(buttons(reply), connect_button())?;
    }
    be::eq!(rig.dms_to("U1"), vec!["Сначала подключите OpenTodo к Slack.".to_owned()])?;
    be::empty!(requests(&rig.opentodo))?;
    be::eq!(rig.listings(), 0)?;
    Ok(())
}

/// A saved message whose pass failed for a reason other than a dead token gets one more pass at the end of the
/// cooldown, and no third; one whose token is dead gets none. Mutations: no retry, a retry after every failure, a
/// retry for a dead token, the retry run before the cooldown.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_failed_pass_of_a_saved_message_is_tried_once_more() -> erris::Result<()> {
    let rig = rig(Duration::from_secs(1)).await?;
    rig.connect("U1", "O1").await?;
    rig.connect("U2", "O2").await?;
    rig.world().listing_limited = true;
    rig.star("U1").await;
    be::eq!(rig.listings_of("U1"), 1)?;
    tokio::time::sleep(Duration::from_millis(500)).await;
    be::eq!(rig.listings_of("U1"), 1)?;
    be::sure!(until(|| rig.listings_of("U1") >= 2).await, "no retry")?;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    be::eq!(rig.listings_of("U1"), 2)?;

    rig.world().listing_limited = false;
    rig.world().slack_dead = true;
    rig.star("U2").await;
    be::eq!(rig.listings_of("U2"), 1)?;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    be::eq!(rig.listings_of("U2"), 1)?;
    be::empty!(rig.dms())?;
    Ok(())
}

/// On stop, a command in flight finishes and its reply is sent; a delayed pass not yet begun does not hold the stop
/// back; and nothing new starts afterwards. OpenTodo answers slowly, so the command is still running when the stop
/// comes. Mutations: the work in flight not waited for (no task, no reply), a sleeping delayed pass waited out, new
/// work started after the stop.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_stop_lets_the_work_in_flight_finish() -> erris::Result<()> {
    let rig = paced_rig(LONG, Duration::from_millis(300)).await?;
    rig.connect("U1", "O1").await?;
    rig.star("U1").await;
    rig.star("U1").await;
    rig.commands.start(rig.message_shortcut("add_task", "U1", "1.1", "Call Bob"));
    tokio::time::sleep(Duration::from_millis(100)).await;
    be::empty!(rig.replies())?;
    let drained = tokio::time::timeout(Duration::from_secs(10), rig.commands.drain(Duration::from_secs(25))).await;
    be::sure!(drained.is_ok(), "the stop waited for a delayed pass")?;
    be::len!(rig.creations(), 1)?;
    be::eq!(text(last(&rig.replies())?), "Добавлено в OpenTodo: 01.01.1970 00:00: Call Bob")?;

    rig.commands.start(rig.message_shortcut("add_task", "U1", "2.2", "Call Ann"));
    tokio::time::sleep(Duration::from_millis(800)).await;
    be::len!(rig.creations(), 1)?;
    be::eq!(rig.listings(), 1)?;
    Ok(())
}
