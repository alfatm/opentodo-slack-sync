//! What a person asks of the app in Slack, and the answers they get.
//!
//! | Trigger | What happens |
//! |---|---|
//! | message shortcut `add_task` | a task for that message in the person's Inbox; a private reply with buttons |
//! | message shortcut `sync_message` | the message gets its task if it has none, then a full pass; a private reply |
//! | global shortcut `sync_all` | a full pass; a direct message with the summary |
//! | a saved message (`star_added`) | a full pass, silently: its to-do carries the text the event does not |
//! | button `task_done` / `task_remove` | the task is completed / moved to the Trash; the reply is replaced |
//!
//! - Slack's to-do list is read only by a full pass, which the cooldown and the one-at-a-time rule of
//!   [`crate::fleet`] bound. A pass refused by the cooldown is answered with the wait; a saved message refused by it
//!   gets one pass at the end of the cooldown, however many more are saved meanwhile.
//! - A person without an active connection is told to connect, with the button that opens the connect page, and
//!   nothing else is done; a message they save is passed by.
//! - The buttons never touch Slack: the OpenTodo watch carries the change over.
//! - The log names the Slack and OpenTodo user ids, never a token, a reply address, a message's text or a task's
//!   title.

use crate::fleet::{Fleet, PassEnd, Person};
use crate::pass::Outcome;
use crate::web::BASE;
use erris::prelude::*;
use model::{Task, TaskPatch};
use slack::{Incoming, Reply, ReplyButton};
use std::sync::Arc;
use std::time::Duration;
use store::{Connection, Store};
use sync::SavedMessage;

const ADD_TASK: &str = "add_task";
const SYNC_MESSAGE: &str = "sync_message";
const SYNC_ALL: &str = "sync_all";
const TASK_DONE: &str = "task_done";
const TASK_REMOVE: &str = "task_remove";
/// The action ids of the link buttons: Slack reports their clicks too, and they ask for nothing.
const OPEN_TASK: &str = "open_task";
const CONNECT: &str = "connect";

const NOT_CONNECTED: &str = "Сначала подключите OpenTodo к Slack.";
const RECONNECT: &str = "Подключение перестало работать. Подключите заново.";
const CONNECT_BUTTON: &str = "Подключить";
const PASS_FAILED: &str = "Не получилось сверить. Попробуйте позже.";
const SLACK_WAIT: &str = "Slack просит подождать. Попробуйте через минуту.";
const ADD_FAILED: &str = "Не получилось добавить задачу. Попробуйте позже.";
const LOOKUP_FAILED: &str = "Не получилось. Попробуйте позже.";
const TASK_UNAVAILABLE: &str = "Не получилось: задача недоступна.";
const REMOVED: &str = "Убрано в корзину.";
const DRY_RUN_NOTE: &str = "\n_Пробный запуск: ничего не создано и не отправлено._";

/// Everything a person can trigger. Cheap to clone: clones share one state.
#[derive(Clone)]
pub struct Commands {
    inner: Arc<Inner>,
}

struct Inner {
    fleet: Arc<Fleet>,
    store: Store,
    app: Arc<slack::App>,
    /// The origin people open OpenTodo at, for the links of the buttons.
    origin: String,
}

/// The message a message shortcut names.
struct Message {
    channel_id: String,
    message_ts: String,
    text: String,
}

/// Who asked, as far as the store can tell.
enum Asker {
    Connected(Connection),
    Stranger,
    Unknown,
}

/// Where an answer goes.
#[derive(Clone, Copy)]
enum To<'a> {
    /// The private reply address Slack gave with the shortcut or the button.
    Response(&'a str),
    /// The person's direct messages with the app.
    Dm,
}

/// The task that stands for a message after it was asked for.
enum Ensured {
    Existing(Task),
    Created(Task),
    /// A dry run: the task that would have been made.
    WouldCreate,
}

impl Commands {
    /// `origin` is the public origin people open OpenTodo at.
    pub fn new(fleet: Arc<Fleet>, store: Store, app: Arc<slack::App>, origin: &str) -> Self {
        Self { inner: Arc::new(Inner { fleet, store, app, origin: origin.to_owned() }) }
    }

    /// Does what `incoming` asks and answers the person. Every failure is a warning in the log and, where the person
    /// waits for an answer, a reply saying so.
    pub async fn handle(&self, incoming: Incoming) {
        match incoming {
            Incoming::MessageShortcut {
                callback_id,
                user_id,
                team_id: _,
                channel_id,
                message_ts,
                text,
                response_url,
            } => {
                let message = Message { channel_id, message_ts, text };
                match callback_id.as_str() {
                    ADD_TASK => self.add_task(&user_id, &message, &response_url).await,
                    SYNC_MESSAGE => self.sync_message(&user_id, &message, &response_url).await,
                    other => tracing::debug!(callback_id = other, slack_user = %user_id, "an unknown message shortcut"),
                }
            }
            Incoming::GlobalShortcut { callback_id, user_id, team_id: _ } => {
                match callback_id.as_str() {
                    SYNC_ALL => self.sync_all(&user_id).await,
                    other => tracing::debug!(callback_id = other, slack_user = %user_id, "an unknown global shortcut"),
                }
            }
            Incoming::Button { action_id, value, user_id, team_id: _, response_url } => {
                match action_id.as_str() {
                    TASK_DONE | TASK_REMOVE => {
                        self.button(&user_id, action_id == TASK_DONE, &value, response_url.as_deref()).await;
                    }
                    OPEN_TASK | CONNECT => {}
                    other => tracing::debug!(action_id = other, slack_user = %user_id, "an unknown button"),
                }
            }
            Incoming::StarAdded { user_id, channel_id: _, message_ts: _ } => self.star_added(&user_id).await,
            Incoming::Other { kind } => tracing::debug!(%kind, "passed by"),
        }
    }

    async fn add_task(&self, user: &str, message: &Message, response_url: &str) {
        let to = To::Response(response_url);
        let asked = self.connection_or_answer(user, to).await;
        let Some(connection) = asked else { return };
        let mut person = self.inner.fleet.person(connection.id).await;
        let ensured = self.ensure_task(&connection, &mut person, message).await;
        drop(person);
        let reply = match ensured {
            Ok((Ensured::Created(task), _)) => {
                self.task_reply(&format!("Добавлено в OpenTodo: {}", escape(&task.title)), &task)
            }
            Ok((Ensured::Existing(task), _)) => {
                self.task_reply(&format!("Эта задача уже есть в OpenTodo: {}", escape(&task.title)), &task)
            }
            Ok((Ensured::WouldCreate, _)) => plain(format!("Задача была бы добавлена в OpenTodo.{DRY_RUN_NOTE}")),
            Err(report) => {
                warn_failed(&connection, &report, "adding a task for a message failed");
                if dead(&report) { self.reconnect_reply() } else { plain(ADD_FAILED.to_owned()) }
            }
        };
        self.answer(&connection.slack_user_id, to, &reply).await;
    }

    async fn sync_message(&self, user: &str, message: &Message, response_url: &str) {
        let to = To::Response(response_url);
        let asked = self.connection_or_answer(user, to).await;
        let Some(connection) = asked else { return };
        let fleet = &self.inner.fleet;
        let mut person = fleet.person(connection.id).await;
        let ensured = self.ensure_task(&connection, &mut person, message).await;
        let permalink = match ensured {
            Ok((_, permalink)) => permalink,
            Err(report) => {
                warn_failed(&connection, &report, "the task for a message could not be ensured; the pass still runs");
                None
            }
        };
        let reply = match fleet.cooldown_left(&person) {
            Some(left) => wait_reply(left),
            None => {
                let end = fleet.full_pass(&self.inner.store, &connection, &mut person).await;
                match end {
                    PassEnd::Done(outcome) => {
                        let task = self.task_of(&connection, &mut person, message, permalink.as_deref()).await;
                        let text = self.summary(outcome);
                        match task {
                            Some(task) => self.task_reply(&text, &task),
                            None => plain(text),
                        }
                    }
                    end => self.failure_reply(end),
                }
            }
        };
        drop(person);
        self.answer(&connection.slack_user_id, to, &reply).await;
    }

    async fn sync_all(&self, user: &str) {
        let asked = self.connection_or_answer(user, To::Dm).await;
        let Some(connection) = asked else { return };
        let fleet = &self.inner.fleet;
        let mut person = fleet.person(connection.id).await;
        let reply = match fleet.cooldown_left(&person) {
            Some(left) => wait_reply(left),
            None => {
                let end = fleet.full_pass(&self.inner.store, &connection, &mut person).await;
                match end {
                    PassEnd::Done(outcome) => plain(self.summary(outcome)),
                    end => self.failure_reply(end),
                }
            }
        };
        drop(person);
        self.answer(&connection.slack_user_id, To::Dm, &reply).await;
    }

    /// A saved message: a full pass now, or one at the end of the cooldown when none is scheduled yet.
    async fn star_added(&self, user: &str) {
        let asked = self.asker(user).await;
        let Asker::Connected(connection) = asked else { return };
        let fleet = &self.inner.fleet;
        let mut person = fleet.person(connection.id).await;
        match fleet.cooldown_left(&person) {
            None => {
                let end = fleet.full_pass(&self.inner.store, &connection, &mut person).await;
                tracing::debug!(slack_user = %connection.slack_user_id, ?end, "a saved message was synced");
            }
            Some(left) => {
                if !person.delayed {
                    person.delayed = true;
                    tokio::spawn(self.clone().delayed_pass(connection.id, connection.slack_user_id.clone(), left));
                }
            }
        }
    }

    /// The one pass scheduled for the end of a person's cooldown. When another pass started meanwhile, that one
    /// already read the saved messages, and this one is not run.
    async fn delayed_pass(self, connection_id: i64, user: String, wait: Duration) {
        tokio::time::sleep(wait).await;
        let fleet = &self.inner.fleet;
        let mut person = fleet.person(connection_id).await;
        person.delayed = false;
        if fleet.cooldown_left(&person).is_some() {
            return;
        }
        let asked = self.asker(&user).await;
        // A connection replaced or disabled meanwhile is not passed: the new one starts on its own.
        let connection = match asked {
            Asker::Connected(connection) if connection.id == connection_id => connection,
            _ => return,
        };
        let end = fleet.full_pass(&self.inner.store, &connection, &mut person).await;
        tracing::debug!(slack_user = %connection.slack_user_id, ?end, "the saved messages were synced");
    }

    /// `task_done` (`done`) or `task_remove` on the task `task_id`, with the person's own token: OpenTodo decides
    /// whether the task is theirs.
    async fn button(&self, user: &str, done: bool, task_id: &str, response_url: Option<&str>) {
        let Some(response_url) = response_url else {
            tracing::warn!(slack_user = %user, "a button came without a reply address; nothing was done");
            return;
        };
        let to = To::Response(response_url);
        let asked = self.connection_or_answer(user, to).await;
        let Some(connection) = asked else { return };
        let fleet = &self.inner.fleet;
        let mut person = fleet.person(connection.id).await;
        let reply = if task_id.is_empty() {
            plain(TASK_UNAVAILABLE.to_owned())
        } else if fleet.dry_run() {
            let slack_user = &connection.slack_user_id;
            tracing::info!(%slack_user, task = %task_id, done, "dry run: would change a task");
            plain(format!("Задача не изменена.{DRY_RUN_NOTE}"))
        } else {
            self.change_task(&connection, &mut person, done, task_id).await
        };
        drop(person);
        self.answer(&connection.slack_user_id, to, &reply).await;
    }

    async fn change_task(&self, connection: &Connection, person: &mut Person, done: bool, task_id: &str) -> Reply {
        let built = self.inner.fleet.sides(person, connection);
        let sides = match built {
            Ok(sides) => sides,
            Err(report) => {
                warn_failed(connection, &report, "the clients could not start");
                return plain(LOOKUP_FAILED.to_owned());
            }
        };
        let changed = if done {
            let patch = TaskPatch { completed_at: Some(Some(jiff::Timestamp::now().as_millisecond())), due: None };
            let patched = sides.opentodo.patch_task(task_id, &patch).await;
            patched.map(|task| {
                let open = vec![self.open_button(&task.id)];
                Reply {
                    text: format!("Выполнено: {}", escape(&task.title)), buttons: open, replace_original: true
                }
            })
        } else {
            let deleted = sides.opentodo.delete_task(task_id).await;
            deleted.map(|()| Reply { text: REMOVED.to_owned(), buttons: Vec::new(), replace_original: true })
        };
        match changed {
            Ok(reply) => {
                let (slack_user, opentodo_user) = (&connection.slack_user_id, &connection.opentodo_user_id);
                tracing::info!(%slack_user, %opentodo_user, task = %task_id, done, "task changed by a button");
                reply
            }
            Err(report) => {
                warn_failed(connection, &report, "a button's change of a task failed");
                if opentodo::dead_token(&report) { self.reconnect_reply() } else { plain(TASK_UNAVAILABLE.to_owned()) }
            }
        }
    }

    /// The task that stands for `message`, made when there is none, and the message's web address. Slack's to-do
    /// list is not read.
    async fn ensure_task(
        &self,
        connection: &Connection,
        person: &mut Person,
        message: &Message,
    ) -> erris::Result<(Ensured, Option<String>)> {
        let fleet = &self.inner.fleet;
        let sides = fleet.sides(person, connection)?;
        let (channel, ts) = (message.channel_id.as_str(), message.message_ts.as_str());
        let found = sides.slack.permalink(channel, ts).await;
        let permalink = match found {
            Ok(permalink) => permalink,
            Err(report) => {
                warn_failed(connection, &report, "the message's web address could not be read");
                None
            }
        };
        let tasks = sides.opentodo.list_tasks().await.wrap_report("listing the OpenTodo tasks")?;
        let existing = sync::task_of_message(&tasks, channel, ts, permalink.as_deref());
        if let Some(task) = existing {
            return Ok((Ensured::Existing(task.clone()), permalink));
        }
        let names = fleet.names().of(&sides.slack, sync::mentioned_users(&message.text)).await;
        let saved = SavedMessage {
            channel_id: message.channel_id.clone(),
            message_ts: message.message_ts.clone(),
            text: message.text.clone(),
            permalink: permalink.clone(),
        };
        let new = sync::task_for_message(&saved, &connection.slack_team_id, &names);
        let (slack_user, opentodo_user) = (&connection.slack_user_id, &connection.opentodo_user_id);
        if fleet.dry_run() {
            tracing::info!(%slack_user, %opentodo_user, %channel, message = %ts, "dry run: would create a task");
            return Ok((Ensured::WouldCreate, permalink));
        }
        let created = sides.opentodo.create_task(&new).await.wrap_report("creating the task for a message")?;
        let task = &created.id;
        tracing::info!(%slack_user, %opentodo_user, %task, %channel, message = %ts, "task created for a message");
        Ok((Ensured::Created(created), permalink))
    }

    /// The task that stands for `message` now, if any; a failure to look is a warning and `None`.
    async fn task_of(
        &self,
        connection: &Connection,
        person: &mut Person,
        message: &Message,
        permalink: Option<&str>,
    ) -> Option<Task> {
        let sides = self.inner.fleet.sides(person, connection).ok()?;
        let listed = sides.opentodo.list_tasks().await;
        let tasks = match listed {
            Ok(tasks) => tasks,
            Err(report) => {
                warn_failed(connection, &report, "the task of a message could not be looked up");
                return None;
            }
        };
        sync::task_of_message(&tasks, &message.channel_id, &message.message_ts, permalink).cloned()
    }

    /// The person's active connection, or `None` once they were told to connect (or that the lookup failed).
    async fn connection_or_answer(&self, user: &str, to: To<'_>) -> Option<Connection> {
        let asked = self.asker(user).await;
        let reply = match asked {
            Asker::Connected(connection) => return Some(connection),
            Asker::Stranger => self.connect_reply(NOT_CONNECTED),
            Asker::Unknown => plain(LOOKUP_FAILED.to_owned()),
        };
        self.answer(user, to, &reply).await;
        None
    }

    async fn asker(&self, user: &str) -> Asker {
        let found = self.inner.store.connection_by_slack_user(user).await;
        match found {
            Ok(Some(connection)) => Asker::Connected(connection),
            Ok(None) => Asker::Stranger,
            Err(report) => {
                tracing::warn!(slack_user = %user, error = ?report, "the connection could not be read");
                Asker::Unknown
            }
        }
    }

    async fn answer(&self, user: &str, to: To<'_>, reply: &Reply) {
        let sent = match to {
            To::Response(address) => self.inner.app.respond(address, reply).await,
            To::Dm => self.inner.app.dm(user, reply).await,
        };
        if let Err(report) = sent {
            tracing::warn!(slack_user = %user, error = ?report, "the answer could not be sent");
        }
    }

    /// The summary of a full pass.
    fn summary(&self, outcome: Outcome) -> String {
        let Outcome { created, to_slack, to_opentodo, skipped: _, failed } = outcome;
        let mut text = format!(
            "Сверено: новых задач — {created}, отправлено в Slack — {to_slack}, обновлено в OpenTodo — {to_opentodo}"
        );
        if failed > 0 {
            text.push_str(&format!(", не удалось — {failed}"));
        }
        text.push('.');
        if self.inner.fleet.dry_run() {
            text.push_str(DRY_RUN_NOTE);
        }
        text
    }

    fn failure_reply(&self, end: PassEnd) -> Reply {
        match end {
            PassEnd::DeadToken => self.reconnect_reply(),
            PassEnd::RateLimited => plain(SLACK_WAIT.to_owned()),
            PassEnd::Done(_) | PassEnd::Failed => plain(PASS_FAILED.to_owned()),
        }
    }

    /// `text` with the buttons of `task`: open it, complete it unless it is, and remove it.
    fn task_reply(&self, text: &str, task: &Task) -> Reply {
        let mut buttons = vec![self.open_button(&task.id)];
        if task.completed_at.is_none() {
            buttons.push(action("Выполнено", TASK_DONE, &task.id));
        }
        buttons.push(action("Убрать", TASK_REMOVE, &task.id));
        Reply { text: text.to_owned(), buttons, replace_original: false }
    }

    fn open_button(&self, task_id: &str) -> ReplyButton {
        let url = format!("{}/?task={}", self.inner.origin, query_value(task_id));
        ReplyButton {
            text: "Открыть".to_owned(),
            action_id: OPEN_TASK.to_owned(),
            value: String::new(),
            url: Some(url),
        }
    }

    fn connect_reply(&self, text: &str) -> Reply {
        let url = format!("{}{BASE}/connect", self.inner.origin);
        let button = ReplyButton {
            text: CONNECT_BUTTON.to_owned(),
            action_id: CONNECT.to_owned(),
            value: String::new(),
            url: Some(url),
        };
        Reply { text: text.to_owned(), buttons: vec![button], replace_original: false }
    }

    fn reconnect_reply(&self) -> Reply {
        self.connect_reply(RECONNECT)
    }
}

fn plain(text: String) -> Reply {
    Reply { text, buttons: Vec::new(), replace_original: false }
}

fn action(text: &str, action_id: &str, value: &str) -> ReplyButton {
    ReplyButton { text: text.to_owned(), action_id: action_id.to_owned(), value: value.to_owned(), url: None }
}

fn wait_reply(left: Duration) -> Reply {
    let seconds = left.as_secs().saturating_add(u64::from(left.subsec_nanos() > 0)).max(1);
    plain(format!("Сверка была только что. Повторите через {seconds} с."))
}

/// Whether either side refused the person's token as dead.
fn dead(report: &erris::Report) -> bool {
    slack::dead_token(report) || opentodo::dead_token(report)
}

fn warn_failed(connection: &Connection, report: &erris::Report, what: &str) {
    let (slack_user, opentodo_user) = (&connection.slack_user_id, &connection.opentodo_user_id);
    tracing::warn!(%slack_user, %opentodo_user, error = ?report, "{what}");
}

/// `text` safe inside Slack's `mrkdwn`: its three control characters escaped as Slack asks.
fn escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// `value` percent-encoded for a query: the unreserved characters of RFC 3986 pass, every other byte is `%XX`.
fn query_value(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}
