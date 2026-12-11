//! Tests of what a person can trigger, through [`crate::commands::Commands::handle`] against stateful stand-ins for
//! Slack and OpenTodo and a store of its own (`just test-db`).

use crate::test_rig::{ORIGIN, Rig, button, buttons, paced_rig, rig, task, text, todo};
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
        let star =
            Incoming::StarAdded { user_id: user.to_owned(), channel_id: "C1".to_owned(), message_ts: "5.5".to_owned() };
        self.commands.handle(star).await;
    }
}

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
    be::eq!(created.body.get("title"), Some(&json!("Call Bob")))?;
    let replies = rig.replies();
    let reply = last(&replies)?;
    be::eq!(text(reply), "Добавлено в OpenTodo: Call Bob")?;
    be::eq!(buttons(reply), task_buttons("k1"))?;
    be::eq!(reply.body.get("replace_original"), Some(&json!(false)))?;

    rig.commands.handle(rig.message_shortcut("add_task", "U1", "1700000000.000100", "Call Bob")).await;
    be::len!(rig.creations(), 1)?;
    let replies = rig.replies();
    be::len!(replies, 2)?;
    let reply = last(&replies)?;
    be::eq!(text(reply), "Эта задача уже есть в OpenTodo: Call Bob")?;
    be::eq!(buttons(reply), task_buttons("k1"))?;
    be::eq!(rig.listings(), 0)?;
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
        vec!["Добавлено в OpenTodo: Call Bob".to_owned(), "Эта задача уже есть в OpenTodo: Call Bob".to_owned()]
    )?;
    Ok(())
}
