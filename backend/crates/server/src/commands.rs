//! What a person asks of the app in Slack, and the answers they get.
//!
//! | Trigger | What happens |
//! |---|---|
//! | message shortcut `add_task` | a task for that message in the person's Inbox; a private reply with buttons |
//! | message shortcut `sync_message` | the message gets its task if it has none, then a full pass; a private reply |
//! | global shortcut `sync_all` | a full pass; a direct message with the summary |
//! | a saved message (`star_added`) | a full pass, silently: its to-do carries the text the event does not |
//! | button `task_done` / `task_remove` | the task is completed / moved to the Trash; the reply is replaced |
//! | a connection just made on the connect page | a full pass, silently, so the person sees their to-dos at once |
//! | the Home tab opened (`app_home_opened`) | the tab is published ([`crate::home`]) |
//! | Home button `home_sync_all` | what `sync_all` does, then the tab is published again |
//! | Home button `reimport`, once confirmed | what `home_sync_all` does, starting a re-import first ([`Reimport`]) |
//! | Home button `task_done` | the task is completed and the tab is published again; no reply |
//! | Home button `task_template` | the template window opens, filled with the person's texts or the standard ones |
//! | window `task_template` submitted | checked at once; stored, or removed when cleared or standard; tab published |
//!
//! - Slack's to-do list is read only by a full pass, which the cooldown and the one-at-a-time rule of
//!   [`crate::fleet`] bound. A pass refused by the cooldown is answered with the wait; a saved message refused by it
//!   gets one pass at the end of the cooldown, however many more are saved meanwhile. A pass that waits for another
//!   person's is first answered that it is queued, where the person waits for an answer.
//! - A saved message's pass that failed for any reason but a dead token is tried once more at the end of the
//!   cooldown; a second failure is only logged.
//! - When Slack limits the lookups of who wrote a message and where, a full pass puts the new message to-dos off
//!   and its summary says how many; a shortcut's task is made at once, without them.
//! - A person without an active connection, or one acting from a workspace other than their connection's, is told
//!   to connect, with the button that opens the connect page, and nothing else is done; a message they save is
//!   passed by.
//! - The buttons never touch Slack: the OpenTodo watch carries the change over.
//! - On stop nothing new starts, a delayed pass not yet begun is dropped, and the work in flight gets a deadline to
//!   finish and answer.
//! - The log names the Slack and OpenTodo user ids, never a token, a reply address, a message's text, a task's
//!   title or a template's text.
//! - A Home tab that cannot be published is one warning; a submitted template window is answered within Slack's
//!   three seconds by a check that does no I/O ([`Commands::view_errors`]), and stored afterwards.

use crate::fleet::{Fleet, PassEnd, Person};
use crate::home;
use crate::metrics::Failure;
use crate::pass::{Outcome, Reimport, template_of, worded_by};
use crate::web::BASE;
use erris::prelude::*;
use model::{Task, TaskPatch};
use slack::{Incoming, Reply, ReplyButton};
use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError};
use std::time::Duration;
use store::{Connection, Store};
use sync::{SavedMessage, Source, Template, Wording};
use tokio::sync::{mpsc, watch};
use tokio::task::{JoinError, JoinSet};

const ADD_TASK: &str = "add_task";
const SYNC_MESSAGE: &str = "sync_message";
const SYNC_ALL: &str = "sync_all";
pub(crate) const TASK_DONE: &str = "task_done";
const TASK_REMOVE: &str = "task_remove";
/// The action ids of the link buttons: Slack reports their clicks too, and they ask for nothing.
pub(crate) const OPEN_TASK: &str = "open_task";
pub(crate) const CONNECT: &str = "connect";

const NOT_CONNECTED: &str = "Сначала подключите OpenTodo к Slack.";
const RECONNECT: &str = "Подключение перестало работать. Подключите заново.";
const CONNECT_BUTTON: &str = "Подключить";
const PASS_FAILED: &str = "Не получилось сверить. Попробуйте позже.";
const SLACK_WAIT: &str = "Slack просит подождать. Попробуйте через минуту.";
const ADD_FAILED: &str = "Не получилось добавить задачу. Попробуйте позже.";
const LOOKUP_FAILED: &str = "Не получилось. Попробуйте позже.";
const TASK_UNAVAILABLE: &str = "Не получилось: задача недоступна.";
const REMOVED: &str = "Убрано в корзину.";
const QUEUED: &str = "Сверка в очереди: сейчас сверяется другой человек.";
const REIMPORT_STOPPED: &str = "Переимпорт задач остановлен: несколько сверок подряд не смогли его продвинуть.";
const REIMPORT_AGAIN: &str = "Чтобы попробовать снова, нажмите «Переимпортировать задачи» на вкладке Home.";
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
    /// The work started for incoming items, delayed passes and first passes, so a stop can wait for it.
    tasks: std::sync::Mutex<JoinSet<()>>,
    /// Turns once, on stop: nothing new starts and a delayed pass not yet begun is dropped.
    stop: watch::Sender<bool>,
}

/// The message a message shortcut names.
struct Message {
    channel_id: String,
    message_ts: String,
    text: String,
}

/// The Slack user an item came from and the workspace they acted in.
#[derive(Clone, Copy)]
struct Who<'a> {
    user: &'a str,
    team: &'a str,
}

/// What a full pass the person asked for does besides bringing in step.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Asked {
    Sync,
    /// Their open tasks of this service also get today's wording and the Inbox ([`Reimport`]).
    Reimport,
}

/// Whether a quiet pass that fails is tried once more.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Retry {
    Once,
    No,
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
        let (stop, _) = watch::channel(false);
        let tasks = std::sync::Mutex::new(JoinSet::new());
        Self { inner: Arc::new(Inner { fleet, store, app, origin: origin.to_owned(), tasks, stop }) }
    }

    /// Does what `incoming` asks on a task of its own, so a slow full pass never holds up the next item.
    pub fn start(&self, incoming: Incoming) {
        let commands = self.clone();
        self.spawn(async move { commands.handle(incoming).await });
    }

    /// Starts the first full pass of each connection `connected` names by its Slack user id, until every sender is
    /// gone.
    pub async fn first_passes(self, mut connected: mpsc::UnboundedReceiver<String>) {
        while let Some(user) = connected.recv().await {
            let commands = self.clone();
            self.spawn(async move { commands.first_pass(&user).await });
        }
    }

    /// Stops: nothing new starts, a delayed pass not yet begun is dropped, and the work in flight gets `deadline` to
    /// finish and answer; what still runs then is cut off.
    pub async fn drain(&self, deadline: Duration) {
        let mut tasks = {
            let mut tasks = self.inner.tasks.lock().unwrap_or_else(PoisonError::into_inner);
            self.inner.stop.send_replace(true);
            std::mem::take(&mut *tasks)
        };
        let finished = tokio::time::timeout(deadline, async {
            while let Some(joined) = tasks.join_next().await {
                ended(joined);
            }
        })
        .await;
        if finished.is_err() {
            tracing::warn!(left = tasks.len(), seconds = deadline.as_secs(), "work still running at stop is cut off");
            tasks.shutdown().await;
        }
    }

    /// Runs `work` on a task of its own that [`Commands::drain`] waits for; once stopping, `work` is dropped.
    fn spawn(&self, work: impl Future<Output = ()> + Send + 'static) {
        let mut tasks = self.inner.tasks.lock().unwrap_or_else(PoisonError::into_inner);
        while let Some(joined) = tasks.try_join_next() {
            ended(joined);
        }
        let stopping = *self.inner.stop.borrow();
        if stopping {
            tracing::info!("stopping: new work is not started");
            return;
        }
        tasks.spawn(work);
    }

    /// Does what `incoming` asks and answers the person. Every failure is a warning in the log and, where the person
    /// waits for an answer, a reply saying so.
    pub async fn handle(&self, incoming: Incoming) {
        match incoming {
            Incoming::MessageShortcut { callback_id, user_id, team_id, channel_id, message_ts, text, response_url } => {
                let message = Message { channel_id, message_ts, text };
                let asker = Who { user: &user_id, team: &team_id };
                match callback_id.as_str() {
                    ADD_TASK => self.add_task(asker, &message, &response_url).await,
                    SYNC_MESSAGE => self.sync_message(asker, &message, &response_url).await,
                    other => tracing::debug!(callback_id = other, slack_user = %user_id, "an unknown message shortcut"),
                }
            }
            Incoming::GlobalShortcut { callback_id, user_id, team_id } => {
                match callback_id.as_str() {
                    SYNC_ALL => self.sync_all(Who { user: &user_id, team: &team_id }, Asked::Sync).await,
                    other => tracing::debug!(callback_id = other, slack_user = %user_id, "an unknown global shortcut"),
                }
            }
            Incoming::Button { action_id, value, user_id, team_id, response_url, trigger_id, on_home } => {
                let asker = Who { user: &user_id, team: &team_id };
                match action_id.as_str() {
                    TASK_DONE if on_home => self.home_done(asker, &value).await,
                    TASK_DONE | TASK_REMOVE => {
                        self.button(asker, action_id == TASK_DONE, &value, response_url.as_deref()).await;
                    }
                    home::SYNC_ALL => {
                        self.sync_all(asker, Asked::Sync).await;
                        self.publish_home(asker).await;
                    }
                    home::REIMPORT => {
                        self.sync_all(asker, Asked::Reimport).await;
                        self.publish_home(asker).await;
                    }
                    home::TASK_TEMPLATE => self.open_template(asker, trigger_id.as_deref()).await,
                    OPEN_TASK | CONNECT | home::OPEN_OPENTODO => {}
                    other => tracing::debug!(action_id = other, slack_user = %user_id, "an unknown button"),
                }
            }
            Incoming::StarAdded { user_id, team_id, channel_id: _, message_ts: _ } => {
                self.star_added(Who { user: &user_id, team: &team_id }).await;
            }
            Incoming::HomeOpened { user_id, team_id } => {
                self.publish_home(Who { user: &user_id, team: &team_id }).await
            }
            Incoming::ViewSubmitted { callback_id, user_id, team_id, private_metadata: _, values, envelope_id: _ } => {
                match callback_id.as_str() {
                    home::TASK_TEMPLATE => self.save_template(Who { user: &user_id, team: &team_id }, &values).await,
                    other => tracing::debug!(callback_id = other, slack_user = %user_id, "an unknown window"),
                }
            }
            Incoming::Other { kind } => tracing::debug!(%kind, "passed by"),
        }
    }

    /// The errors to answer a submitted window with, by input `block_id`; none closes it. Pure and fast: Slack waits
    /// three seconds for the answer, so this does no I/O, and the storing comes after ([`Commands::start`]). A window
    /// this build does not know is answered with none.
    pub fn view_errors(
        callback_id: &str,
        values: &BTreeMap<String, BTreeMap<String, String>>,
    ) -> BTreeMap<String, String> {
        match callback_id {
            home::TASK_TEMPLATE => home::read_template(values).err().unwrap_or_default(),
            _ => BTreeMap::new(),
        }
    }

    /// Publishes the Home tab of the person `asker`: the connected page, or the button to connect. A failure is one
    /// warning; when the store cannot tell who they are, nothing is published.
    async fn publish_home(&self, asker: Who<'_>) {
        let asked = self.asker(asker.user, Some(asker.team)).await;
        let view = match asked {
            Asker::Connected(connection) => self.home_view(&connection).await,
            Asker::Stranger => home::stranger(&self.inner.origin),
            Asker::Unknown => return,
        };
        let published = self.inner.app.publish_home(asker.user, &view).await;
        if let Err(report) = published {
            tracing::warn!(slack_user = %asker.user, error = ?report, "the Home tab could not be published");
        }
    }

    /// The Home tab of a connected person. Tasks that cannot be listed are one line of it; a dead token is the
    /// "connect again" tab instead.
    async fn home_view(&self, connection: &Connection) -> serde_json::Value {
        let read = self.inner.store.template(&connection.slack_team_id, &connection.slack_user_id).await;
        let stored = match read {
            Ok(stored) => Some(stored),
            Err(report) => {
                warn_failed(connection, &report, "the task template could not be read for the Home tab");
                None
            }
        };
        let own = stored.as_ref().and_then(Option::as_ref);
        let template = worded_by(own, &connection.slack_team_id, &connection.slack_user_id);
        let shown = match &stored {
            Some(Some(own)) => home::Shown::Own(own),
            Some(None) => home::Shown::Standard,
            None => home::Shown::Unreadable,
        };
        let fleet = &self.inner.fleet;
        let mut person = fleet.person(connection.id).await;
        let last_done = person.last_done;
        let built = fleet.sides(&mut person, connection);
        let sides = match built {
            Ok(sides) => sides,
            Err(report) => {
                warn_failed(connection, &report, "the clients could not start");
                return home::not_connected(LOOKUP_FAILED, &self.inner.origin);
            }
        };
        let listed = sides.opentodo.list_tasks().await;
        let tasks = match listed {
            Ok(tasks) => Some(tasks),
            Err(report) => {
                warn_failed(connection, &report, "the tasks could not be listed for the Home tab");
                if opentodo::dead_token(&report) {
                    return home::not_connected(RECONNECT, &self.inner.origin);
                }
                None
            }
        };
        let tz = sides.zone.tz.clone();
        drop(person);
        let summary = last_done.map(|done| self.summary(done.outcome));
        let page = home::Page {
            origin: &self.inner.origin,
            tz: &tz,
            last_pass: last_done.zip(summary.as_deref()).map(|(done, summary)| (done.at, summary)),
            tasks: tasks.as_deref().map_or(home::Listed::Failed, home::Listed::Tasks),
            template: shown,
            example: &home::example(&template, &tz),
        };
        home::connected(&page)
    }

    /// `task_done` on the Home tab: the task is completed with the person's own token and the tab is published again;
    /// nothing is replied. A failure is a warning and the tab shows the task still open.
    async fn home_done(&self, asker: Who<'_>, task_id: &str) {
        let asked = self.asker(asker.user, Some(asker.team)).await;
        if let Asker::Connected(connection) = asked {
            let fleet = &self.inner.fleet;
            let mut person = fleet.person(connection.id).await;
            if task_id.is_empty() {
                tracing::warn!(slack_user = %asker.user, "a Home button named no task; nothing was done");
            } else if fleet.dry_run() {
                let slack_user = &connection.slack_user_id;
                tracing::info!(%slack_user, task = %task_id, "dry run: would complete a task");
            } else {
                // The reply is for a message; on the Home tab the published tab is the answer.
                let _reply = self.change_task(&connection, &mut person, true, task_id).await;
            }
        }
        self.publish_home(asker).await;
    }

    /// Opens the template window with the click's `trigger_id`, filled with the person's texts, or the standard ones
    /// when they have none. Without a trigger, or when the store cannot be read, nothing opens and a warning says why.
    async fn open_template(&self, asker: Who<'_>, trigger_id: Option<&str>) {
        let Some(trigger_id) = trigger_id else {
            tracing::warn!(slack_user = %asker.user, "the template button came without a trigger; no window opens");
            return;
        };
        let read = self.inner.store.template(asker.team, asker.user).await;
        let (title, description) = match read {
            Ok(Some(own)) => (own.title, own.description),
            Ok(None) => (Template::STANDARD_TITLE.to_owned(), Template::STANDARD_DESCRIPTION.to_owned()),
            Err(report) => {
                tracing::warn!(slack_user = %asker.user, error = ?report, "the task template could not be read");
                return;
            }
        };
        let view = home::template_window(&title, &description);
        let opened = self.inner.app.open_modal(trigger_id, &view).await;
        if let Err(report) = opened {
            tracing::warn!(slack_user = %asker.user, error = ?report, "the template window could not be opened");
        }
    }

    /// Stores what a submitted template window asks for, already answered by [`Commands::view_errors`], and publishes
    /// the Home tab again. A window with errors stores nothing. A failure to store is a warning.
    async fn save_template(&self, asker: Who<'_>, values: &BTreeMap<String, BTreeMap<String, String>>) {
        let read = home::read_template(values);
        let stored = match read {
            core::result::Result::Ok(home::Submitted::Standard) => {
                self.inner.store.set_template(asker.team, asker.user, None).await
            }
            core::result::Result::Ok(home::Submitted::Own(template)) => {
                self.inner.store.set_template(asker.team, asker.user, Some(&template)).await
            }
            core::result::Result::Err(_) => return,
        };
        match stored {
            Ok(()) => tracing::info!(slack_user = %asker.user, "the task template was saved"),
            Err(report) => {
                tracing::warn!(slack_user = %asker.user, error = ?report, "the task template could not be saved");
            }
        }
        self.publish_home(asker).await;
    }

    async fn add_task(&self, asker: Who<'_>, message: &Message, response_url: &str) {
        let to = To::Response(response_url);
        let asked = self.connection_or_answer(asker, to).await;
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

    async fn sync_message(&self, asker: Who<'_>, message: &Message, response_url: &str) {
        let to = To::Response(response_url);
        let asked = self.connection_or_answer(asker, to).await;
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
                let end = self.pass(&connection, &mut person, Some(to)).await;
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

    /// A full pass with its summary by direct message. [`Asked::Reimport`] first starts the person's re-import afresh,
    /// unless the cooldown refuses the pass: then nothing starts and the person is told how long to wait.
    async fn sync_all(&self, asker: Who<'_>, asked_for: Asked) {
        let asked = self.connection_or_answer(asker, To::Dm).await;
        let Some(connection) = asked else { return };
        let fleet = &self.inner.fleet;
        let mut person = fleet.person(connection.id).await;
        let reply = match fleet.cooldown_left(&person) {
            Some(left) => wait_reply(left),
            None => {
                if asked_for == Asked::Reimport {
                    tracing::info!(slack_user = %connection.slack_user_id, "a re-import was asked for");
                    person.reimport = Some(Reimport::default());
                }
                let end = self.pass(&connection, &mut person, Some(To::Dm)).await;
                match end {
                    PassEnd::Done(outcome) => plain(self.summary(outcome)),
                    end => self.failure_reply(end),
                }
            }
        };
        drop(person);
        self.answer(&connection.slack_user_id, To::Dm, &reply).await;
    }

    /// A saved message: a quiet pass, tried once more when it fails.
    async fn star_added(&self, asker: Who<'_>) {
        let asked = self.asker(asker.user, Some(asker.team)).await;
        let Asker::Connected(connection) = asked else { return };
        self.quiet_pass(&connection, Retry::Once, "a saved message was synced").await;
    }

    /// The first pass of a connection just made: a quiet pass.
    async fn first_pass(&self, user: &str) {
        let asked = self.asker(user, None).await;
        let Asker::Connected(connection) = asked else {
            tracing::warn!(slack_user = %user, "a connection just made could not be read; no first pass");
            return;
        };
        self.quiet_pass(&connection, Retry::No, "a new connection was synced").await;
    }

    /// A full pass nobody waits for: now, or one at the end of the cooldown when none is scheduled yet. With
    /// [`Retry::Once`], a pass that fails for any reason but a dead token is tried once more at the end of the
    /// cooldown.
    async fn quiet_pass(&self, connection: &Connection, retry: Retry, done: &'static str) {
        let fleet = &self.inner.fleet;
        let mut person = fleet.person(connection.id).await;
        match fleet.cooldown_left(&person) {
            None => {
                let end = self.pass(connection, &mut person, None).await;
                tracing::debug!(slack_user = %connection.slack_user_id, ?end, "{done}");
                if retry == Retry::Once && failed(end) {
                    self.schedule(connection.id, &connection.slack_user_id, &mut person, Retry::No, Duration::ZERO);
                }
            }
            Some(_) => self.schedule(connection.id, &connection.slack_user_id, &mut person, retry, Duration::ZERO),
        }
    }

    /// One pass of connection `connection_id` (Slack user `user`) at the end of the person's cooldown and no sooner
    /// than `at_least` from now, unless one is scheduled already.
    fn schedule(&self, connection_id: i64, user: &str, person: &mut Person, retry: Retry, at_least: Duration) {
        if person.delayed {
            return;
        }
        person.delayed = true;
        let wait = self.inner.fleet.cooldown_left(person).unwrap_or_default().max(at_least);
        let commands = self.clone();
        let user = user.to_owned();
        self.spawn(async move { commands.delayed_pass(connection_id, user, wait, retry).await });
    }

    /// The one pass scheduled for the end of a person's cooldown. When another pass started meanwhile, that one
    /// already read the saved messages, and this one is not run, unless the person's re-import is still under way:
    /// then it waits for the end of the new cooldown, since the pass that started meanwhile could not schedule its
    /// own follow-up while this one was. On stop it is dropped. A connection replaced or disabled meanwhile ends the
    /// re-import; one that cannot be read counts as a pass of it without progress ([`Commands::unread_connection`]).
    async fn delayed_pass(self, connection_id: i64, user: String, wait: Duration, retry: Retry) {
        let mut stop = self.inner.stop.subscribe();
        let stopped = *stop.borrow_and_update();
        if stopped {
            return;
        }
        let slept = tokio::select! {
            () = tokio::time::sleep(wait) => true,
            _ = stop.changed() => false,
        };
        if !slept {
            tracing::debug!(slack_user = %user, "stopping: a delayed pass is dropped");
            return;
        }
        let fleet = &self.inner.fleet;
        let mut person = fleet.person(connection_id).await;
        person.delayed = false;
        if fleet.cooldown_left(&person).is_some() {
            if person.reimport.is_some() {
                self.schedule(connection_id, &user, &mut person, retry, Duration::ZERO);
            }
            return;
        }
        let asked = self.asker(&user, None).await;
        let connection = match asked {
            Asker::Connected(connection) if connection.id == connection_id => connection,
            Asker::Unknown => {
                self.unread_connection(connection_id, &user, &mut person).await;
                return;
            }
            // A connection replaced or disabled meanwhile is not passed, and its re-import ends: the new one starts on
            // its own.
            Asker::Connected(_) | Asker::Stranger => {
                person.reimport = None;
                return;
            }
        };
        let end = self.pass(&connection, &mut person, None).await;
        tracing::debug!(slack_user = %connection.slack_user_id, ?end, "the saved messages were synced");
        if failed(end) {
            match retry {
                Retry::Once => {
                    self.schedule(connection.id, &connection.slack_user_id, &mut person, Retry::No, Duration::ZERO);
                }
                Retry::No => {
                    let (slack_user, opentodo_user) = (&connection.slack_user_id, &connection.opentodo_user_id);
                    tracing::warn!(%slack_user, %opentodo_user, ?end, "a quiet pass failed twice; left to the next");
                }
            }
        }
    }

    /// A full pass for the person, who must be held. When another person's pass holds the service's one slot, `to`
    /// (where the person waits for an answer) is first told that the pass is queued.
    async fn pass(&self, connection: &Connection, person: &mut Person, to: Option<To<'_>>) -> PassEnd {
        let fleet = &self.inner.fleet;
        let free = fleet.pass_slot_now();
        let slot = match free {
            Some(slot) => slot,
            None => {
                if let Some(to) = to {
                    self.answer(&connection.slack_user_id, to, &plain(QUEUED.to_owned())).await;
                }
                let freed = fleet.pass_slot().await;
                let Some(slot) = freed else { return PassEnd::Failed };
                slot
            }
        };
        let end = fleet.full_pass(&self.inner.store, connection, person, slot).await;
        // A dry run makes no task, so its count of put-off messages would never fall.
        if fleet.dry_run() {
            return end;
        }
        self.give_up_stalled(&connection.slack_user_id, person).await;
        // What a pass put off it picks up itself: nobody should have to press Sync all until the count is zero. A
        // re-import still marked is carried on whatever became of this pass, so the mark never outlives the request
        // and rewrites the tasks days later on some unrelated pass.
        let put_off = matches!(end, PassEnd::Done(outcome) if outcome.postponed > 0);
        if put_off || person.reimport.is_some() {
            let at_least = fleet.continue_after();
            self.schedule(connection.id, &connection.slack_user_id, person, Retry::Once, at_least);
        }
        end
    }

    /// A delayed pass that could not read the connection of the person, Slack user `user`: a re-import still marked
    /// counts it as a pass without progress and, unless that gives it up, waits [`Fleet::continue_after`] for the next
    /// (never the end of the cooldown alone, which once over would run this again at once), so the mark ends rather
    /// than resuming on some pass days later.
    async fn unread_connection(&self, connection_id: i64, user: &str, person: &mut Person) {
        let Some(reimport) = person.reimport.as_mut() else { return };
        let handled = reimport.start_pass();
        reimport.count_pass(handled);
        self.give_up_stalled(user, person).await;
        if person.reimport.is_some() {
            let at_least = self.inner.fleet.continue_after();
            self.schedule(connection_id, user, person, Retry::Once, at_least);
        }
    }

    /// Gives up the re-import of the person, Slack user `slack_user`, once it is [`Reimport::stalled`], and tells them.
    async fn give_up_stalled(&self, slack_user: &str, person: &mut Person) {
        let stalled = person.reimport.take_if(|reimport| reimport.stalled());
        if let Some(stalled) = stalled {
            self.reimport_stopped(slack_user, stalled.left).await;
        }
    }

    /// Tells the person their re-import was given up after passes without progress, with `left`, the tasks left as
    /// they were, when the last pass counted them; when it failed before the re-import, the message names no number.
    async fn reimport_stopped(&self, slack_user: &str, left: Option<usize>) {
        tracing::warn!(
            %slack_user,
            ?left,
            passes = crate::pass::STALLED_PASSES,
            "a re-import made no progress in passes in a row; given up",
        );
        let text = match left {
            Some(left) => format!("{REIMPORT_STOPPED} Осталось как было задач — {left}. {REIMPORT_AGAIN}"),
            None => format!("{REIMPORT_STOPPED} {REIMPORT_AGAIN}"),
        };
        self.answer(slack_user, To::Dm, &plain(text)).await;
    }

    /// `task_done` (`done`) or `task_remove` on the task `task_id`, with the person's own token: OpenTodo decides
    /// whether the task is theirs.
    async fn button(&self, asker: Who<'_>, done: bool, task_id: &str, response_url: Option<&str>) {
        let Some(response_url) = response_url else {
            tracing::warn!(slack_user = %asker.user, "a button came without a reply address; nothing was done");
            return;
        };
        let to = To::Response(response_url);
        let asked = self.connection_or_answer(asker, to).await;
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

    /// The task that stands for `message`, made when there is none and worded by the person's template, and the
    /// message's web address. Slack's to-do list is not read. Only a task about to be made asks Slack who wrote the
    /// message and where; when Slack limits that, the task is made without them. A template that cannot be read
    /// makes no task.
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
        let (slack_user, opentodo_user) = (&connection.slack_user_id, &connection.opentodo_user_id);
        let found = sides.source_of(channel, ts).await;
        // The person asked for this one task: Slack's limit does not put it off, it goes without the header.
        let source = found.unwrap_or_else(|| {
            tracing::warn!(
                %slack_user,
                %opentodo_user,
                %channel,
                message = %ts,
                "Slack limited the lookups; the task goes without its author and channel",
            );
            Source::default()
        });
        let saved = SavedMessage {
            channel_id: message.channel_id.clone(),
            message_ts: message.message_ts.clone(),
            text: message.text.clone(),
            permalink: permalink.clone(),
            source,
        };
        let template = template_of(&self.inner.store, &connection.slack_team_id, slack_user).await?;
        let wording = Wording {
            team_id: &connection.slack_team_id,
            names: &names,
            tz: &sides.zone.tz,
            app_links: sides.app_links,
            template: &template,
        };
        let new = sync::task_for_message(&saved, &wording);
        if fleet.dry_run() {
            tracing::info!(%slack_user, %opentodo_user, %channel, message = %ts, "dry run: would create a task");
            return Ok((Ensured::WouldCreate, permalink));
        }
        let made = sides.opentodo.create_task(&new).await;
        if made.is_err() {
            fleet.metrics().failed(Failure::TaskCreate);
        }
        let created = made.wrap_report("creating the task for a message")?;
        fleet.metrics().task_created();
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
    async fn connection_or_answer(&self, asker: Who<'_>, to: To<'_>) -> Option<Connection> {
        let asked = self.asker(asker.user, Some(asker.team)).await;
        let reply = match asked {
            Asker::Connected(connection) => return Some(connection),
            Asker::Stranger => self.connect_reply(NOT_CONNECTED),
            Asker::Unknown => plain(LOOKUP_FAILED.to_owned()),
        };
        self.answer(asker.user, to, &reply).await;
        None
    }

    /// Who `user` is to the store. Asked from the workspace `team`, a connection made in another workspace is not
    /// theirs there.
    async fn asker(&self, user: &str, team: Option<&str>) -> Asker {
        let found = self.inner.store.connection_by_slack_user(user).await;
        match found {
            Ok(Some(connection)) => {
                let elsewhere = team.filter(|team| *team != connection.slack_team_id);
                match elsewhere {
                    Some(team) => {
                        tracing::info!(slack_user = %user, team, "asked from a workspace other than the connection's");
                        Asker::Stranger
                    }
                    None => Asker::Connected(connection),
                }
            }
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
        let Outcome { created, to_slack, to_opentodo, skipped: _, failed, postponed, reworded } = outcome;
        let mut text = format!(
            "Сверено: новых задач — {created}, отправлено в Slack — {to_slack}, обновлено в OpenTodo — {to_opentodo}"
        );
        if reworded > 0 {
            text.push_str(&format!(", переписано — {reworded}"));
        }
        if failed > 0 {
            text.push_str(&format!(", не удалось — {failed}"));
        }
        text.push('.');
        if postponed > 0 {
            text.push_str(&format!(
                " Отложено сообщений — {postponed}: Slack ограничивает число запросов. Продолжу сам через минуту."
            ));
        }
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
        ReplyButton {
            text: "Открыть".to_owned(),
            action_id: OPEN_TASK.to_owned(),
            value: String::new(),
            url: Some(task_url(&self.inner.origin, task_id)),
        }
    }

    fn connect_reply(&self, text: &str) -> Reply {
        let button = ReplyButton {
            text: CONNECT_BUTTON.to_owned(),
            action_id: CONNECT.to_owned(),
            value: String::new(),
            url: Some(connect_url(&self.inner.origin)),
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

/// Whether a pass failed for a reason that may pass: anything but a dead token or a pass done.
fn failed(end: PassEnd) -> bool {
    matches!(end, PassEnd::Failed | PassEnd::RateLimited)
}

/// Logs a piece of work that ended other than by returning.
fn ended(joined: std::result::Result<(), JoinError>) {
    if let std::result::Result::Err(failure) = joined {
        tracing::warn!(error = %failure, "a piece of work ended abnormally");
    }
}

/// Whether either side refused the person's token as dead.
fn dead(report: &erris::Report) -> bool {
    slack::dead_token(report) || opentodo::dead_token(report)
}

fn warn_failed(connection: &Connection, report: &erris::Report, what: &str) {
    let (slack_user, opentodo_user) = (&connection.slack_user_id, &connection.opentodo_user_id);
    tracing::warn!(%slack_user, %opentodo_user, error = ?report, "{what}");
}

/// The link that opens the task `task_id` in OpenTodo at `origin`.
pub(crate) fn task_url(origin: &str, task_id: &str) -> String {
    format!("{origin}/?task={}", query_value(task_id))
}

/// The connect page under `origin`.
pub(crate) fn connect_url(origin: &str) -> String {
    format!("{origin}{BASE}/connect")
}

/// `text` safe inside Slack's `mrkdwn`: its three control characters escaped as Slack asks.
pub(crate) fn escape(text: &str) -> String {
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
