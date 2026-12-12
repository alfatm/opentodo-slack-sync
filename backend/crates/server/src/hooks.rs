//! OpenTodo's webhooks: the listener their deliveries reach, the worker that sends Slack what a delivered task asks
//! for, and keeping each person's webhook as `HOOKS_URL` asks ([`ensure`]).
//!
//! The listener serves one route, `POST` on the path of `HOOKS_URL`, on an address of its own, so the one opened to
//! the internet reaches nothing else of the service whatever the ingress does. It works at most 64 requests at once
//! and gives each 10 s from its start to the answer. A delivery is answered at once and worked behind it:
//!
//! | Delivery | Answer |
//! |---|---|
//! | 64 requests in flight already | 503 |
//! | not answered within 10 s of its start (a body that stalls) | 408, cut |
//! | the service is stopping | 503 |
//! | a header of webhook id, timestamp or signature missing | 401, empty |
//! | a webhook id not 1–64 letters, digits or `-` (the database is not asked) | 401, empty |
//! | a webhook no active connection owns | 401, empty |
//! | a signature not made with that webhook's secret, a timestamp more than 5 minutes off | 401, empty |
//! | the connection cannot be read | 503 |
//! | signed, but not a delivery this service reads | 400 |
//! | an id among the last 2048 taken, an event without a task (`ping`) | 204, nothing done |
//! | a task of the same connection already waiting to be worked | 204, nothing more done: the waiting work reads it |
//! | the queue of 1024 deliveries is full | 503: OpenTodo retries, and the id is not remembered as taken |
//! | anything else | 204; its task is worked behind the answer |
//!
//! An unknown webhook and a bad signature get the same answer, so nothing tells an outsider which ids exist. No
//! secret, signature or body reaches a log line.
//!
//! The worker reads the delivered task again from OpenTodo rather than trusting the copy in the payload: deliveries
//! come at least once and in no order, and an older copy worked after a newer one would send Slack a stale state.
//! So deliveries of one task coalesce ([`Pending`]): while its work waits, a newer delivery adds nothing; once the
//! work starts reading, a change after that is queued again. A piece of work first waits for its person, as a command
//! does, and only then takes one of 8 slots: a person held by a long pass holds no slot, and the others' deliveries
//! go on.

use crate::fleet::{Fleet, Person};
use crate::metrics::{Delivery, Metrics, Repair, Worked};
use crate::web::harden;
use axum::body::Bytes;
use axum::error_handling::HandleErrorLayer;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::routing::post;
use axum::{BoxError, Router};
use erris::prelude::*;
use jiff::Timestamp;
use opentodo::hook::{self, Signed};
use std::collections::{BTreeSet, HashSet, VecDeque};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use store::{Connection, Hook, Store};
use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::{Semaphore, mpsc, watch};
use tokio::task::{JoinError, JoinSet};
use tower::ServiceBuilder;
use tower::load_shed::error::Overloaded;

/// The events each person's webhook is made for: every change of a task that may change its to-do.
pub const EVENTS: [&str; 4] = ["task.updated", "task.completed", "task.reopened", "task.deleted"];
/// Deliveries taken and not yet worked; one more is answered 503.
pub const QUEUE_CAPACITY: usize = 1024;
/// The largest delivery body read.
const MAX_BODY: usize = 256 * 1024;
/// How far a delivery's timestamp may be from now, in seconds, either way.
const TOLERANCE_SECS: i64 = 300;
/// How many delivery ids are remembered as taken, the oldest dropped first.
const SEEN_IDS: usize = 2048;
/// Deliveries worked at once.
const WORKERS: usize = 8;
/// Requests the listener works at once; one more is answered 503.
pub const IN_FLIGHT: usize = 64;
/// The longest a request may take from its start to the answer; one still unanswered then, its body still coming
/// included, is cut with 408.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// The longest webhook id taken; OpenTodo's are far shorter.
const MAX_WEBHOOK_ID: usize = 64;

const WEBHOOK_HEADER: &str = "x-opentodo-webhook";
const TIMESTAMP_HEADER: &str = "x-opentodo-timestamp";
const SIGNATURE_HEADER: &str = "x-opentodo-signature";

/// One delivered task to work: the connection and the webhook it came through, and the task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Work {
    pub connection_id: i64,
    pub webhook_id: String,
    pub task_id: String,
}

/// The path the listener serves: that of `url`, an absolute `http` or `https` address without a query.
pub fn path_of(url: &str) -> erris::Result<String> {
    let uri = Uri::try_from(url).wrap_report(format_args!("HOOKS_URL {url:?} is not an address"))?;
    let scheme = uri.scheme_str();
    let web = matches!(scheme, Some("http" | "https")) && uri.authority().is_some();
    if !web || uri.query().is_some() {
        return Err(erris::report!("HOOKS_URL {url:?} is not an http or https address without a query"));
    }
    Ok(uri.path().to_owned())
}

/// The tasks, by connection id and task id, queued or waiting to be worked: shared by the listener, which takes no
/// second delivery for one of them, and the worker, which lets each go as its work starts reading the task. Cheap to
/// clone: clones share one set.
#[derive(Clone, Default)]
pub struct Pending {
    keys: Arc<Mutex<HashSet<(i64, String)>>>,
}

impl Pending {
    /// Adds the task `task_id` of connection `connection_id`; `false` when it is waiting already.
    fn add(&self, connection_id: i64, task_id: &str) -> bool {
        let mut keys = self.keys.lock().unwrap_or_else(PoisonError::into_inner);
        keys.insert((connection_id, task_id.to_owned()))
    }

    fn remove(&self, connection_id: i64, task_id: &str) {
        let mut keys = self.keys.lock().unwrap_or_else(PoisonError::into_inner);
        keys.remove(&(connection_id, task_id.to_owned()));
    }
}

/// What the listener needs. Cheap to clone.
#[derive(Clone)]
pub struct Receiver {
    inner: Arc<ReceiverInner>,
}

struct ReceiverInner {
    store: Store,
    queue: mpsc::Sender<Work>,
    pending: Pending,
    seen: Mutex<Seen>,
    /// Turns once, on stop: every delivery is then answered 503.
    stopped: watch::Receiver<bool>,
    metrics: Arc<Metrics>,
}

/// The delivery ids taken last, oldest first.
#[derive(Default)]
struct Seen {
    order: VecDeque<String>,
    ids: HashSet<String>,
}

impl Seen {
    fn remember(&mut self, id: String) {
        if self.order.len() >= SEEN_IDS {
            let oldest = self.order.pop_front();
            if let Some(oldest) = oldest {
                self.ids.remove(&oldest);
            }
        }
        self.ids.insert(id.clone());
        self.order.push_back(id);
    }
}

impl Receiver {
    /// Deliveries taken go to `queue`, their tasks into `pending`, which the worker shares; once `stopped` turns,
    /// every delivery is answered 503. Each answer is counted in `metrics`.
    pub fn new(
        store: Store,
        queue: mpsc::Sender<Work>,
        pending: Pending,
        stopped: watch::Receiver<bool>,
        metrics: Arc<Metrics>,
    ) -> Self {
        Self { inner: Arc::new(ReceiverInner { store, queue, pending, seen: Mutex::default(), stopped, metrics }) }
    }
}

/// The listener's one route, `POST path`; every other path and method is axum's 404 or 405. At most `in_flight`
/// requests are worked at once, one more answered 503 and counted `busy`; a request not answered within `timeout` of
/// its start is cut with 408 and not counted. The service passes [`IN_FLIGHT`] and [`REQUEST_TIMEOUT`].
pub fn router(path: &str, receiver: Receiver, in_flight: usize, timeout: Duration) -> Router {
    let metrics = Arc::clone(&receiver.inner.metrics);
    let bounds = ServiceBuilder::new()
        .layer(HandleErrorLayer::new(move |error: BoxError| {
            let metrics = Arc::clone(&metrics);
            async move { refused(&metrics, &error) }
        }))
        .load_shed()
        .concurrency_limit(in_flight)
        .timeout(timeout);
    let route = post(receive).layer(DefaultBodyLimit::max(MAX_BODY));
    harden(Router::new().route(path, route).with_state(receiver).layer(bounds))
}

/// The answer of a request the bounds refused: 503 over the limit of requests in flight, 408 once its time is out.
fn refused(metrics: &Metrics, error: &BoxError) -> StatusCode {
    if error.is::<Overloaded>() {
        metrics.hook_delivered(Delivery::Busy);
        return StatusCode::SERVICE_UNAVAILABLE;
    }
    tracing::debug!(error = %error, "a request to the hooks listener was cut");
    StatusCode::REQUEST_TIMEOUT
}

/// Whether `id` can be a webhook id: 1 to 64 ASCII letters, digits and `-`. Anything else is refused before the
/// database is asked.
fn well_formed(id: &str) -> bool {
    (1..=MAX_WEBHOOK_ID).contains(&id.len()) && id.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

async fn receive(State(receiver): State<Receiver>, headers: HeaderMap, body: Bytes) -> StatusCode {
    let inner = &receiver.inner;
    let (answer, status) = answer(inner, &headers, &body).await;
    inner.metrics.hook_delivered(answer);
    status
}

/// What a delivery is answered, and how that is counted.
async fn answer(inner: &ReceiverInner, headers: &HeaderMap, body: &Bytes) -> (Delivery, StatusCode) {
    let stopping = *inner.stopped.borrow();
    if stopping {
        return (Delivery::Busy, StatusCode::SERVICE_UNAVAILABLE);
    }
    let header = |name: &str| headers.get(name).and_then(|value| value.to_str().ok());
    let (Some(webhook_id), Some(timestamp), Some(signature)) =
        (header(WEBHOOK_HEADER), header(TIMESTAMP_HEADER), header(SIGNATURE_HEADER))
    else {
        return (Delivery::Unauthorized, StatusCode::UNAUTHORIZED);
    };
    if !well_formed(webhook_id) {
        tracing::debug!("a delivery for a webhook id that cannot be one");
        return (Delivery::Unauthorized, StatusCode::UNAUTHORIZED);
    }
    let found = inner.store.connection_by_webhook(webhook_id).await;
    let connection = match found {
        Ok(Some(connection)) => connection,
        Ok(None) => {
            tracing::debug!(webhook = webhook_id, "a delivery for a webhook no active connection owns");
            return (Delivery::Unauthorized, StatusCode::UNAUTHORIZED);
        }
        Err(report) => {
            tracing::warn!(webhook = webhook_id, error = ?report, "the connection of a delivery could not be read");
            return (Delivery::Busy, StatusCode::SERVICE_UNAVAILABLE);
        }
    };
    let Some(secret) = connection.webhook.as_ref().map(|hook| hook.secret.as_str()) else {
        return (Delivery::Unauthorized, StatusCode::UNAUTHORIZED);
    };
    let signed = Signed { timestamp, signature };
    let checked = hook::verify(secret, &signed, body, Timestamp::now().as_second(), TOLERANCE_SECS);
    if let core::result::Result::Err(refusal) = checked {
        tracing::debug!(webhook = webhook_id, ?refusal, "a delivery was refused");
        return (Delivery::Unauthorized, StatusCode::UNAUTHORIZED);
    }
    let read = hook::read(body);
    // The error would quote the body: it is left out.
    let Some(delivery) = read.ok() else {
        tracing::warn!(webhook = webhook_id, "a signed delivery could not be read");
        return (Delivery::BadRequest, StatusCode::BAD_REQUEST);
    };
    let Some(task_id) = delivery.task_id else {
        tracing::debug!(webhook = webhook_id, event = %delivery.event, "a delivery without a task");
        return (Delivery::Ignored, StatusCode::NO_CONTENT);
    };
    let mut seen = inner.seen.lock().unwrap_or_else(PoisonError::into_inner);
    if seen.ids.contains(&delivery.id) {
        tracing::debug!(webhook = webhook_id, delivery = %delivery.id, "a delivery taken before");
        return (Delivery::Duplicate, StatusCode::NO_CONTENT);
    }
    // Added before it is queued: the worker may start on it, and let it go, before `try_send` returns.
    let added = inner.pending.add(connection.id, &task_id);
    if !added {
        tracing::debug!(webhook = webhook_id, task = %task_id, "the task waits to be worked already");
        seen.remember(delivery.id);
        return (Delivery::Duplicate, StatusCode::NO_CONTENT);
    }
    let work = Work { connection_id: connection.id, webhook_id: webhook_id.to_owned(), task_id };
    let queued = inner.queue.try_send(work);
    let refused = match queued {
        core::result::Result::Ok(()) => {
            seen.remember(delivery.id);
            return (Delivery::Queued, StatusCode::NO_CONTENT);
        }
        core::result::Result::Err(TrySendError::Full(work)) => {
            tracing::warn!(webhook = webhook_id, "the queue of deliveries is full; OpenTodo sends this one again");
            work
        }
        core::result::Result::Err(TrySendError::Closed(work)) => work,
    };
    inner.pending.remove(refused.connection_id, &refused.task_id);
    (Delivery::Busy, StatusCode::SERVICE_UNAVAILABLE)
}

/// What every piece of work of the worker shares.
#[derive(Clone)]
struct Shared {
    fleet: Arc<Fleet>,
    store: Store,
    pending: Pending,
    /// The slots of the deliveries worked at once.
    slots: Arc<Semaphore>,
}

/// Works the deliveries of `queue` until `stop` turns, each once its person is free and then in one of 8 slots,
/// letting its task go from `pending` as it starts; at most 1024 wait taken from the queue. Then what is queued and
/// running gets `deadline` to finish, and what is left is dropped with one warning saying how many: the watch carries
/// those changes over.
pub async fn work(
    fleet: Arc<Fleet>,
    store: Store,
    pending: Pending,
    mut queue: mpsc::Receiver<Work>,
    mut stop: watch::Receiver<bool>,
    deadline: Duration,
) {
    let shared = Shared { fleet, store, pending, slots: Arc::new(Semaphore::new(WORKERS)) };
    // Taken from the queue, a piece of work waits for its person outside the queue's bound: this bounds it again.
    let waiting = Arc::new(Semaphore::new(QUEUE_CAPACITY));
    let mut running = JoinSet::new();
    let mut open = true;
    while open {
        let next = async {
            let admitted = Arc::clone(&waiting).acquire_owned().await.ok();
            let work = queue.recv().await;
            (admitted, work)
        };
        tokio::select! {
            (admitted, work) = next => match work {
                Some(work) => {
                    let shared = shared.clone();
                    running.spawn(async move {
                        let _admitted = admitted;
                        deliver(&shared, work).await;
                    });
                }
                None => open = false,
            },
            _ = stop.changed() => open = false,
        }
        while let Some(joined) = running.try_join_next() {
            ended(joined);
        }
    }
    queue.close();
    let drained = tokio::time::timeout(deadline, async {
        while let Some(work) = queue.recv().await {
            let shared = shared.clone();
            running.spawn(async move { deliver(&shared, work).await });
        }
        while let Some(joined) = running.join_next().await {
            ended(joined);
        }
    })
    .await;
    if drained.is_err() {
        let left = running.len().saturating_add(queue.len());
        tracing::warn!(left, seconds = deadline.as_secs(), "deliveries not worked at stop are dropped");
        running.shutdown().await;
    }
}

fn ended(joined: core::result::Result<(), JoinError>) {
    if let core::result::Result::Err(failure) = joined {
        tracing::warn!(error = %failure, "working a delivery ended abnormally");
    }
}

/// Works one delivery: waits for its person, then for a slot, lets its task go from the pending ones, works it and
/// counts what it came to.
async fn deliver(shared: &Shared, work: Work) {
    let Shared { fleet, store, pending, slots } = shared;
    let mut person = fleet.person(work.connection_id).await;
    let slot = slots.acquire().await;
    if slot.is_err() {
        tracing::warn!("the slots of the deliveries were shut down");
    }
    pending.remove(work.connection_id, &work.task_id);
    let worked = work_one(fleet, store, &mut person, work).await;
    fleet.metrics().hook_worked(worked);
}

/// Works one delivery while its person is held: the connection is read again (one disabled or replaced since is
/// passed by), a task without a pair is not this service's, and a paired one is sent as the watch would send it.
async fn work_one(fleet: &Fleet, store: &Store, person: &mut Person, work: Work) -> Worked {
    let Work { connection_id, webhook_id, task_id } = work;
    let read = store.connection_by_webhook(&webhook_id).await;
    let connection = match read {
        Ok(Some(connection)) if connection.id == connection_id => connection,
        Ok(_) => {
            tracing::debug!(connection = connection_id, task = %task_id, "the connection is gone; delivery dropped");
            return Worked::Dropped;
        }
        Err(report) => {
            tracing::warn!(
                connection = connection_id,
                task = %task_id,
                error = ?report,
                "the connection of a delivery could not be read; the watch carries the change",
            );
            return Worked::Failed;
        }
    };
    let (slack_user, opentodo_user) = (&connection.slack_user_id, &connection.opentodo_user_id);
    let paired = store.pair_by_task(connection.id, &task_id).await;
    let pair = match paired {
        Ok(Some(pair)) => pair,
        Ok(None) => {
            tracing::debug!(%slack_user, %opentodo_user, task = %task_id, "a task without a to-do; nothing to send");
            return Worked::Nothing;
        }
        Err(report) => {
            tracing::warn!(
                %slack_user,
                %opentodo_user,
                task = %task_id,
                error = ?report,
                "the pair of a delivered task could not be read; the watch carries the change",
            );
            return Worked::Failed;
        }
    };
    fleet.push_task(store, &connection, person, &pair).await
}

/// Keeps the connection's OpenTodo webhook as `hooks_url` asks, through `opentodo`, a client under the connection's
/// token, and stores what it made or removed:
///
/// | `hooks_url` | The connection's webhook | Done |
/// |---|---|---|
/// | set | none, or one OpenTodo no longer has | one made and stored |
/// | set | its address or events differ | deleted, one made and stored |
/// | set | switched off (OpenTodo does after 20 failed deliveries) | switched on |
/// | unset | any | deleted, and cleared |
///
/// A webhook made but not stored is deleted again, so it does not deliver under an id nobody owns. What was done, or
/// a failure, is counted in `metrics`.
///
/// `connection` may be a snapshot older than the webhook: its row is read again first, and a connection no longer
/// active is left alone. The caller holds the person ([`crate::fleet::Fleet::person`]), so the connect step and the
/// watch never both make one for the same connection.
pub async fn ensure(
    store: &Store,
    opentodo: &opentodo::Client,
    connection: &Connection,
    hooks_url: Option<&str>,
    metrics: &Metrics,
) -> erris::Result<()> {
    let read = store.connection_by_id(connection.id).await;
    let current = match read {
        Ok(Some(current)) => current,
        Ok(None) => return Ok(()),
        Err(report) => {
            metrics.webhook_repaired(Repair::Failed);
            return Err(report);
        }
    };
    let kept = keep(store, opentodo, &current, hooks_url).await;
    let (repair, kept) = match kept {
        Ok(repair) => (repair, Ok(())),
        Err(report) => (Some(Repair::Failed), Err(report)),
    };
    if let Some(repair) = repair {
        metrics.webhook_repaired(repair);
    }
    kept
}

/// [`ensure`]'s work: what it did, `None` for nothing.
async fn keep(
    store: &Store,
    opentodo: &opentodo::Client,
    connection: &Connection,
    hooks_url: Option<&str>,
) -> erris::Result<Option<Repair>> {
    let (slack_user, opentodo_user) = (&connection.slack_user_id, &connection.opentodo_user_id);
    let Some(url) = hooks_url else {
        let Some(hook) = &connection.webhook else { return Ok(None) };
        opentodo.delete_webhook(&hook.id).await?;
        store.set_webhook(connection.id, None).await?;
        tracing::info!(%slack_user, %opentodo_user, webhook = %hook.id, "webhook removed: HOOKS_URL is unset");
        return Ok(Some(Repair::Removed));
    };
    let Some(hook) = &connection.webhook else {
        create(store, opentodo, connection, url).await?;
        return Ok(Some(Repair::Created));
    };
    let found = opentodo.webhook(&hook.id).await?;
    let Some(webhook) = found else {
        tracing::info!(%slack_user, %opentodo_user, webhook = %hook.id, "OpenTodo no longer has the webhook; made anew");
        create(store, opentodo, connection, url).await?;
        return Ok(Some(Repair::Created));
    };
    let events: BTreeSet<&str> = webhook.events.iter().map(String::as_str).collect();
    if webhook.url != url || events != BTreeSet::from(EVENTS) {
        opentodo.delete_webhook(&webhook.id).await?;
        tracing::info!(%slack_user, %opentodo_user, webhook = %hook.id, "the webhook asked for other things; replaced");
        create(store, opentodo, connection, url).await?;
        return Ok(Some(Repair::Replaced));
    }
    if webhook.enabled {
        return Ok(None);
    }
    let enabled = opentodo.enable_webhook(&webhook.id).await?;
    if !enabled {
        create(store, opentodo, connection, url).await?;
        return Ok(Some(Repair::Created));
    }
    tracing::info!(%slack_user, %opentodo_user, webhook = %hook.id, "OpenTodo had switched the webhook off; on again");
    Ok(Some(Repair::Enabled))
}

async fn create(store: &Store, opentodo: &opentodo::Client, connection: &Connection, url: &str) -> erris::Result<()> {
    let made = opentodo.create_webhook(url, &EVENTS).await?;
    let hook = Hook { id: made.webhook.id, secret: made.secret };
    let stored = store.set_webhook(connection.id, Some(&hook)).await;
    if let Err(report) = stored {
        let removed = opentodo.delete_webhook(&hook.id).await;
        if let Err(failure) = removed {
            tracing::warn!(webhook = %hook.id, error = ?failure, "a webhook not stored could not be deleted");
        }
        return Err(report);
    }
    let (slack_user, opentodo_user) = (&connection.slack_user_id, &connection.opentodo_user_id);
    tracing::info!(%slack_user, %opentodo_user, webhook = %hook.id, "webhook made");
    Ok(())
}

/// Whether OpenTodo refused to make a webhook because `HOOKS_URL` resolves to a private address (`private_target`).
pub fn private_target(report: &erris::Report) -> bool {
    report.chain().any(|link| link.as_error().to_string().contains("private_target"))
}
