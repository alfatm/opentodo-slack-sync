//! Tests of the webhook listener, its worker and [`crate::hooks::ensure`], against the stateful stand-ins of
//! [`crate::test_rig`] and a store of their own (`just test-db`).

use crate::hooks::{EVENTS, IN_FLIGHT, Pending, REQUEST_TIMEOUT, Receiver, Work, ensure, path_of, router, work};
use crate::test_rig::{Rig, UpdateAnswer, hooks_rig, rig, task};
use crate::test_support::{browser, requests, sample, serve};
use aws_lc_rs::hmac;
use axum::http::StatusCode;
use erris::be;
use erris::prelude::*;
use jiff::Timestamp;
use serde_json::{Value, json};
use std::time::Duration;
use store::{Connection, Hook, PairMemory};
use tokio::sync::{mpsc, watch};

const PATH: &str = "/api/slack-sync/hooks/opentodo";
const HOOKS_URL: &str = "https://todo.example.com/api/slack-sync/hooks/opentodo";
const SECRET: &str = "whsec_test-secret";
const PENDING: PairMemory = PairMemory { done: false, due: None };
const DONE: PairMemory = PairMemory { done: true, due: None };

/// `v1=` and the lower-case hex of HMAC-SHA256 with `secret` over `"{timestamp}.{body}"`, as OpenTodo signs.
fn sign(secret: &str, timestamp: &str, body: &str) -> String {
    let key = hmac::Key::new(hmac::HMAC_SHA256, secret.as_bytes());
    let tag = hmac::sign(&key, format!("{timestamp}.{body}").as_bytes());
    let hex: String = tag.as_ref().iter().map(|byte| format!("{byte:02x}")).collect();
    format!("v1={hex}")
}

/// A delivery's body: `event` about `task_id`, the task's copy in the payload completed.
fn body(id: &str, event: &str, task_id: &str) -> String {
    let data = json!({ "task": { "id": task_id, "completed_at": 5 } });
    json!({ "version": 1, "id": id, "event": event, "data": data }).to_string()
}

/// The listener of a connection `U1`–`O1` that owns the webhook `w1`, its queue held by the test.
struct Hooked {
    rig: Rig,
    connection: Connection,
    base: String,
    deliveries: mpsc::Receiver<Work>,
    pending: Pending,
    _stop: watch::Sender<bool>,
    client: reqwest::Client,
}

async fn hooked(capacity: usize) -> erris::Result<Hooked> {
    bounded_hooked(capacity, IN_FLIGHT, REQUEST_TIMEOUT).await
}

/// [`hooked`] whose listener works at most `in_flight` requests at once and cuts one after `timeout`.
async fn bounded_hooked(capacity: usize, in_flight: usize, timeout: Duration) -> erris::Result<Hooked> {
    bounded_on(rig(Duration::ZERO).await?, capacity, in_flight, timeout).await
}

/// [`hooked`] on `rig`.
async fn hooked_on(rig: Rig, capacity: usize) -> erris::Result<Hooked> {
    bounded_on(rig, capacity, IN_FLIGHT, REQUEST_TIMEOUT).await
}

/// [`bounded_hooked`] on `rig`.
async fn bounded_on(rig: Rig, capacity: usize, in_flight: usize, timeout: Duration) -> erris::Result<Hooked> {
    let connection = rig.connect("U1", "O1").await?;
    rig.store.set_webhook(connection.id, Some(&Hook { id: "w1".to_owned(), secret: SECRET.to_owned() })).await?;
    let (queue, deliveries) = mpsc::channel(capacity);
    let (stop, stopped) = watch::channel(false);
    let pending = Pending::default();
    let receiver =
        Receiver::new(rig.store.clone(), queue, pending.clone(), stopped, std::sync::Arc::clone(&rig.metrics));
    let base = serve(router(PATH, receiver, in_flight, timeout)).await?;
    Ok(Hooked { rig, connection, base, deliveries, pending, _stop: stop, client: browser()? })
}

impl Hooked {
    /// Posts `body` to `path` with `headers`: the status and the body of the answer.
    async fn post_to(&self, path: &str, headers: &[(&str, String)], body: &str) -> erris::Result<(u16, String)> {
        let mut request = self.client.post(format!("{}{path}", self.base)).body(body.to_owned());
        for (name, value) in headers {
            request = request.header(*name, value);
        }
        let answer = request.send().await?;
        let status = answer.status().as_u16();
        Ok((status, answer.text().await?))
    }

    /// Posts `body` signed with `secret` at `timestamp` for the webhook `webhook`.
    async fn post(&self, webhook: &str, secret: &str, timestamp: i64, body: &str) -> erris::Result<(u16, String)> {
        let timestamp = timestamp.to_string();
        let headers = [
            ("x-opentodo-webhook", webhook.to_owned()),
            ("x-opentodo-timestamp", timestamp.clone()),
            ("x-opentodo-signature", sign(secret, &timestamp, body)),
        ];
        self.post_to(PATH, &headers, body).await
    }

    /// Delivers `event` of `task_id` as OpenTodo would, now: the status of the answer.
    async fn deliver(&self, id: &str, event: &str, task_id: &str) -> erris::Result<u16> {
        let (status, _) = self.post("w1", SECRET, Timestamp::now().as_second(), &body(id, event, task_id)).await?;
        Ok(status)
    }

    /// Works every delivery queued to the end, through the worker as the service runs it.
    async fn work_all(self) -> erris::Result<Rig> {
        let (stop, stopped) = watch::channel(false);
        let fleet = std::sync::Arc::clone(&self.rig.fleet);
        let worker = tokio::spawn(work(
            fleet,
            self.rig.store.clone(),
            self.pending,
            self.deliveries,
            stopped,
            Duration::from_secs(5),
        ));
        stop.send_replace(true);
        worker.await?;
        Ok(self.rig)
    }
}

/// The requests OpenTodo received for `path` with `GET`.
fn gets(rig: &Rig, path: &str) -> usize {
    requests(&rig.opentodo).iter().filter(|seen| seen.method == reqwest::Method::GET && seen.path == path).count()
}

/// The `(todo_id, status)` of every `todos.update` Slack received, in order.
fn updates(rig: &Rig) -> Vec<(String, String)> {
    let field = |seen: &crate::test_support::Seen, name: &str| {
        seen.body.get(name).and_then(Value::as_str).unwrap_or_default().to_owned()
    };
    rig.slack_calls("todos.update").iter().map(|seen| (field(seen, "todo_id"), field(seen, "status"))).collect()
}

fn update(todo_id: &str, status: &str) -> (String, String) {
    (todo_id.to_owned(), status.to_owned())
}

/// Sets `field` of the webhook `id` OpenTodo holds.
fn set_field(rig: &Rig, id: &str, field: &str, value: Value) {
    let mut world = rig.world();
    let webhook = world.webhooks.get_mut(id).and_then(Value::as_object_mut);
    if let Some(webhook) = webhook {
        webhook.insert(field.to_owned(), value);
    }
}

/// The value of the counter `todosync_<name>_total{<label>="<value>"}` on `rig`, as encoded; `None` when it is not
/// there.
fn counted(rig: &Rig, name: &str, label: &str, value: &str) -> erris::Result<Option<String>> {
    sample(&rig.metrics, &format!("todosync_{name}_total{{{label}=\"{value}\"}}"))
}

fn some(value: &str) -> Option<String> {
    Some(value.to_owned())
}

/// The active connection of `U1` as the store has it now.
async fn current(rig: &Rig) -> erris::Result<Connection> {
    be::some!(rig.store.connection_by_slack_user("U1").await?)
}

/// What the store remembers of one to-do of a connection.
async fn memory(rig: &Rig, connection: i64, todo_id: &str) -> erris::Result<Option<PairMemory>> {
    let pairs = rig.store.pairs(connection).await?;
    Ok(pairs.into_iter().find(|pair| pair.todo_id == todo_id).map(|pair| pair.memory))
}

/// The path served is that of `HOOKS_URL`; an address that is not http or https, or carries a query, is refused at
/// boot. Mutations: the whole address used as the path, a query let through.
#[test]
fn the_listener_serves_the_path_of_hooks_url() -> erris::Result<()> {
    be::eq!(path_of(HOOKS_URL)?, PATH)?;
    for wrong in ["todo.example.com/hooks", "ftp://todo.example.com/hooks", "https://todo.example.com/hooks?x=1"] {
        let refused = be::err!(path_of(wrong))?;
        be::contains!(refused.to_string(), "HOOKS_URL")?;
    }
    Ok(())
}

/// A missing header, an unknown webhook id, a signature made with another secret and a timestamp more than five
/// minutes old are each 401 with an empty body and queue nothing, each counted `unauthorized`; a signed body that is
/// not a delivery is 400, counted `bad_request`; another path (`/metrics` too) is 404 and another method 405.
/// Mutations: a header check dropped, an unknown id answered apart from a bad signature, the signature or the clock
/// not checked, a refusal that says why in its body, an unreadable body taken, a route other than the one path, the
/// metrics served on the hooks listener, a refusal counted under another result or not at all.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn refusals_are_401_with_an_empty_body_and_queue_nothing() -> erris::Result<()> {
    let mut hooked = hooked(16).await?;
    let now = Timestamp::now().as_second();
    let delivery = body("d1", "task.completed", "k1");
    let signed = |timestamp: i64| sign(SECRET, &timestamp.to_string(), &delivery);
    let all = [
        ("x-opentodo-webhook", "w1".to_owned()),
        ("x-opentodo-timestamp", now.to_string()),
        ("x-opentodo-signature", signed(now)),
    ];
    for missing in 0..all.len() {
        let headers: Vec<(&str, String)> =
            all.iter().enumerate().filter(|(index, _)| *index != missing).map(|(_, header)| header.clone()).collect();
        be::eq!(hooked.post_to(PATH, &headers, &delivery).await?, (401, String::new()), "without header {missing}")?;
    }
    be::eq!(hooked.post("w9", SECRET, now, &delivery).await?, (401, String::new()))?;
    be::eq!(hooked.post("w1", "whsec_other", now, &delivery).await?, (401, String::new()))?;
    be::eq!(hooked.post("w1", SECRET, now - 301, &delivery).await?, (401, String::new()))?;
    be::sure!(hooked.deliveries.try_recv().is_err(), "a refused delivery was queued")?;
    be::eq!(counted(&hooked.rig, "hook_deliveries", "result", "unauthorized")?, some("6"))?;

    let (status, _) = hooked.post("w1", SECRET, now, "{\"not\": \"a delivery\"}").await?;
    be::eq!(status, 400)?;
    be::eq!(counted(&hooked.rig, "hook_deliveries", "result", "bad_request")?, some("1"))?;
    let (status, _) = hooked.post_to("/api/slack-sync/connect", &all, &delivery).await?;
    be::eq!(status, 404)?;
    let metrics = hooked.client.get(format!("{}/metrics", hooked.base)).send().await?;
    be::eq!(metrics.status(), reqwest::StatusCode::NOT_FOUND)?;
    let got = hooked.client.get(format!("{}{PATH}", hooked.base)).send().await?;
    be::eq!(got.status(), reqwest::StatusCode::METHOD_NOT_ALLOWED)?;
    be::sure!(hooked.deliveries.try_recv().is_err(), "a refused delivery was queued")?;
    be::eq!(counted(&hooked.rig, "hook_deliveries", "result", "queued")?, some("0"))?;
    Ok(())
}

/// A webhook id that is not 1 to 64 ASCII letters, digits and `-` is 401 with an empty body, counted `unauthorized`,
/// without the database asked: with the table of connections gone, such ids are still 401, while a well-formed id
/// (64 characters too) reaches the store, fails there and is 503. Mutations: the check dropped or placed after the
/// lookup (each malformed id would be 503), a 64-character id refused, a 65-character one taken.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_malformed_webhook_id_is_refused_without_a_store_call() -> erris::Result<()> {
    let hooked = hooked(16).await?;
    sqlx::query("ALTER TABLE connection RENAME TO connection_gone").execute(&hooked.rig.pool).await?;
    let now = Timestamp::now().as_second();
    let delivery = body("d1", "task.completed", "k1");
    let malformed = ["", "w 1", "w_1", "w1/../w2", "w1%00", &"a".repeat(65)];
    for webhook in malformed {
        be::eq!(hooked.post(webhook, SECRET, now, &delivery).await?, (401, String::new()), "{webhook:?}")?;
    }
    be::eq!(counted(&hooked.rig, "hook_deliveries", "result", "unauthorized")?, some("6"))?;
    be::eq!(counted(&hooked.rig, "hook_deliveries", "result", "busy")?, some("0"))?;
    for webhook in ["w9", &"a".repeat(64)] {
        be::eq!(hooked.post(webhook, SECRET, now, &delivery).await?.0, 503, "{webhook:?}")?;
    }
    be::eq!(counted(&hooked.rig, "hook_deliveries", "result", "busy")?, some("2"))?;
    Ok(())
}

/// Opens a connection to the listener at `base` and sends a delivery's headers and the start of a body that never
/// ends: the request stays in flight until the listener cuts it or the connection is dropped.
async fn stall(base: &str) -> erris::Result<tokio::net::TcpStream> {
    let address = base.trim_start_matches("http://");
    let stream = tokio::net::TcpStream::connect(address).await?;
    let request = format!(
        "POST {PATH} HTTP/1.1\r\nhost: {address}\r\ncontent-length: 1000\r\nx-opentodo-webhook: w1\r\n\r\n{{\"version\""
    );
    let mut rest = request.as_bytes();
    while !rest.is_empty() {
        stream.writable().await?;
        let written = stream.try_write(rest);
        match written {
            core::result::Result::Ok(count) => rest = rest.get(count..).unwrap_or_default(),
            core::result::Result::Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
            core::result::Result::Err(error) => return Err(error.into()),
        }
    }
    Ok(stream)
}

/// The status line the listener answered on `stream`, waiting at most 5 s; what came by then otherwise.
async fn status_line(stream: &tokio::net::TcpStream) -> erris::Result<String> {
    let mut got = Vec::new();
    let read = tokio::time::timeout(Duration::from_secs(5), async {
        let mut open = true;
        while open && !got.contains(&b'\n') {
            stream.readable().await?;
            let mut buffer = [0_u8; 256];
            let read = stream.try_read(&mut buffer);
            match read {
                core::result::Result::Ok(0) => open = false,
                core::result::Result::Ok(count) => got.extend(buffer.iter().take(count)),
                core::result::Result::Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                core::result::Result::Err(error) => return core::result::Result::Err(error),
            }
        }
        core::result::Result::Ok::<(), std::io::Error>(())
    })
    .await;
    if let core::result::Result::Ok(read) = read {
        read?;
    }
    Ok(String::from_utf8_lossy(&got).lines().next().unwrap_or_default().to_owned())
}

/// A request whose body stalls is cut once the listener's time is out: answered 408, and nothing queued. Mutation:
/// no bound on a request's time (the request would hang, and the test's own 5 s wait would see no answer).
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_request_whose_body_stalls_is_cut() -> erris::Result<()> {
    let mut hooked = bounded_hooked(16, IN_FLIGHT, Duration::from_millis(300)).await?;
    let stalled = stall(&hooked.base).await?;
    be::eq!(status_line(&stalled).await?, "HTTP/1.1 408 Request Timeout")?;
    be::sure!(hooked.deliveries.try_recv().is_err(), "a cut request was queued")?;
    Ok(())
}

/// With the listener's limit of requests in flight taken by a request whose body stalls, a delivery is answered 503
/// and counted `busy`; once that request is gone, the next is taken. Mutations: no limit on requests in flight (the
/// delivery would be 204), a refusal over the limit not counted, a slot never given back.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_request_over_the_in_flight_limit_is_503() -> erris::Result<()> {
    let hooked = bounded_hooked(16, 1, Duration::from_secs(30)).await?;
    let stalled = stall(&hooked.base).await?;
    // The listener reads the stalled request's headers and starts working it.
    tokio::time::sleep(Duration::from_millis(200)).await;
    be::eq!(hooked.deliver("d1", "task.completed", "k1").await?, 503)?;
    be::eq!(counted(&hooked.rig, "hook_deliveries", "result", "busy")?, some("1"))?;
    drop(stalled);
    let mut status = 503;
    for _ in 0..50 {
        if status != 503 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        status = hooked.deliver("d1", "task.completed", "k1").await?;
    }
    be::eq!(status, 204)?;
    Ok(())
}

/// A `ping` is 204 and queues nothing; the same delivery id twice is queued once; a full queue answers 503 and
/// does not remember the id, so the same delivery sent again once there is room is taken. Mutations: a ping queued,
/// no memory of ids, the id remembered before the queue took it (the retry would be dropped for good), a full queue
/// answered 204.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn pings_and_repeats_queue_nothing_and_a_full_queue_is_sent_again() -> erris::Result<()> {
    let mut hooked = hooked(1).await?;
    let now = Timestamp::now().as_second();
    let ping = json!({ "version": 1, "id": "p1", "event": "ping", "data": {} }).to_string();
    be::eq!(hooked.post("w1", SECRET, now, &ping).await?, (204, String::new()))?;
    be::sure!(hooked.deliveries.try_recv().is_err(), "a ping was queued")?;

    be::eq!(hooked.deliver("d1", "task.completed", "k1").await?, 204)?;
    be::eq!(hooked.deliver("d1", "task.completed", "k1").await?, 204)?;
    be::eq!(hooked.deliver("d2", "task.updated", "k2").await?, 503)?;
    let first = be::ok!(hooked.deliveries.try_recv())?;
    be::eq!(
        first,
        Work { connection_id: hooked.connection.id, webhook_id: "w1".to_owned(), task_id: "k1".to_owned() }
    )?;
    be::sure!(hooked.deliveries.try_recv().is_err(), "a repeated delivery was queued twice")?;
    be::eq!(hooked.deliver("d2", "task.updated", "k2").await?, 204)?;
    let second = be::ok!(hooked.deliveries.try_recv())?;
    be::eq!(second.task_id, "k2")?;
    Ok(())
}

/// A `task.completed` delivery of a paired task completes its to-do in Slack and remembers it done, reading that one
/// task once and never listing the tasks; it is counted `queued`, then worked as `pushed`, with one to-do updated.
/// Mutations: the delivery not worked, the whole list read for one task, the memory not stored, a taken delivery not
/// counted or counted under another result, a push that told Slack something counted as `nothing`, the watch's
/// to-do update not counted.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_delivery_completes_the_todo_reading_its_task_once() -> erris::Result<()> {
    let hooked = hooked(16).await?;
    let id = hooked.connection.id;
    hooked.rig.world().tasks.push(task("k1", "Call Bob", "T1", Some(5)));
    hooked.rig.store.remember_pair(id, "T1", "k1", PENDING, None).await?;
    be::eq!(hooked.deliver("d1", "task.completed", "k1").await?, 204)?;
    be::eq!(counted(&hooked.rig, "hook_deliveries", "result", "queued")?, some("1"))?;
    be::eq!(counted(&hooked.rig, "hook_work", "result", "pushed")?, some("0"))?;
    let rig = hooked.work_all().await?;
    be::eq!(updates(&rig), vec![update("T1", "completed")])?;
    be::eq!(gets(&rig, "/api/v1/tasks/k1"), 1)?;
    be::eq!(gets(&rig, "/api/v1/tasks"), 0)?;
    be::eq!(memory(&rig, id, "T1").await?, Some(DONE))?;
    be::eq!(counted(&rig, "hook_work", "result", "pushed")?, some("1"))?;
    be::eq!(counted(&rig, "hook_work", "result", "nothing")?, some("0"))?;
    be::eq!(sample(&rig.metrics, "todosync_todos_updated_total")?, some("1"))?;
    Ok(())
}

/// OpenTodo sends a delivery for every task a re-import rewrote; the worker reads the task, finds its done state and
/// due as remembered, and calls Slack for nothing: title and place are not synced. Mutations: a rewrite read as a
/// change to send to Slack, the task's new place or text taken for a due or a completion.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_delivery_for_a_rewritten_task_calls_slack_for_nothing() -> erris::Result<()> {
    let hooked = hooked(16).await?;
    let id = hooked.connection.id;
    {
        let mut world = hooked.rig.world();
        world.todos.push(crate::test_rig::todo("T1", "pending", "Call Bob", None));
        world.tasks.push(crate::test_rig::old_task("k1", "Call Bob", "T1"));
    }
    hooked.rig.store.remember_pair(id, "T1", "k1", PENDING, None).await?;
    hooked.rig.ask_reimport("U1").await;
    be::len!(hooked.rig.rewrites(), 1)?;
    let to_slack = |rig: &Rig| {
        requests(&rig.slack)
            .iter()
            .filter(|seen| !matches!(seen.path.as_str(), "/api/chat.postMessage" | "/api/views.publish"))
            .count()
    };
    let before = to_slack(&hooked.rig);
    be::eq!(hooked.deliver("d1", "task.updated", "k1").await?, 204)?;
    let rig = hooked.work_all().await?;
    be::eq!(gets(&rig, "/api/v1/tasks/k1"), 1)?;
    be::eq!(to_slack(&rig), before)?;
    be::empty!(updates(&rig))?;
    be::eq!(memory(&rig, id, "T1").await?, Some(PENDING))?;
    Ok(())
}

/// A delivery that says completed while the task, read back, is open sends Slack nothing: deliveries come in no
/// order, and the payload's copy may be older than the task. Mutation: the payload's copy of the task used.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_stale_payload_is_not_trusted() -> erris::Result<()> {
    let hooked = hooked(16).await?;
    hooked.rig.world().tasks.push(task("k1", "Call Bob", "T1", None));
    hooked.rig.store.remember_pair(hooked.connection.id, "T1", "k1", PENDING, None).await?;
    be::eq!(hooked.deliver("d1", "task.completed", "k1").await?, 204)?;
    let rig = hooked.work_all().await?;
    be::eq!(gets(&rig, "/api/v1/tasks/k1"), 1)?;
    be::empty!(updates(&rig))?;
    Ok(())
}

/// A delivery for a task without a pair calls neither Slack nor OpenTodo and is worked as `nothing`; one whose
/// connection was disabled after it was taken is dropped, and counted so. Mutations: the pair not looked up before
/// the task is read, the connection not read again (a disabled person's to-do would still change), the two told
/// apart wrongly in the counts.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn deliveries_without_a_pair_or_a_live_connection_do_nothing() -> erris::Result<()> {
    let unpaired = hooked(16).await?;
    unpaired.rig.world().tasks.push(task("k9", "Not ours", "T9", Some(5)));
    be::eq!(unpaired.deliver("d1", "task.completed", "k9").await?, 204)?;
    let rig = unpaired.work_all().await?;
    be::empty!(requests(&rig.slack))?;
    be::eq!(gets(&rig, "/api/v1/tasks/k9"), 0)?;
    be::eq!(counted(&rig, "hook_work", "result", "nothing")?, some("1"))?;

    let disabled = hooked(16).await?;
    let id = disabled.connection.id;
    disabled.rig.world().tasks.push(task("k1", "Call Bob", "T1", Some(5)));
    disabled.rig.store.remember_pair(id, "T1", "k1", PENDING, None).await?;
    be::eq!(disabled.deliver("d1", "task.completed", "k1").await?, 204)?;
    disabled.rig.store.disable(id, "test").await?;
    let rig = disabled.work_all().await?;
    be::empty!(updates(&rig))?;
    be::eq!(gets(&rig, "/api/v1/tasks/k1"), 0)?;
    be::eq!(counted(&rig, "hook_work", "result", "dropped")?, some("1"))?;
    Ok(())
}

/// Delivers `task.completed` of `task_id` for the webhook `w1` to the listener at `base`, now: the status.
async fn post_delivery(base: &str, id: &str, task_id: &str) -> erris::Result<u16> {
    let delivery = body(id, "task.completed", task_id);
    let timestamp = Timestamp::now().as_second().to_string();
    let answer = browser()?
        .post(format!("{base}{PATH}"))
        .header("x-opentodo-webhook", "w1")
        .header("x-opentodo-timestamp", &timestamp)
        .header("x-opentodo-signature", sign(SECRET, &timestamp, &delivery))
        .body(delivery)
        .send()
        .await?;
    Ok(answer.status().as_u16())
}

/// The worker of `hooked` running, until the returned sender turns.
fn start_worker(hooked: Hooked) -> (Rig, String, watch::Sender<bool>, tokio::task::JoinHandle<()>) {
    let Hooked { rig, base, deliveries, pending, .. } = hooked;
    let (stop, stopped) = watch::channel(false);
    let fleet = std::sync::Arc::clone(&rig.fleet);
    let worker = tokio::spawn(work(fleet, rig.store.clone(), pending, deliveries, stopped, Duration::from_secs(5)));
    (rig, base, stop, worker)
}

/// With one person held (a pass in flight) and ten deliveries of theirs taken, a delivery for a second person is
/// worked at once; the first person's are worked once they are free. Mutation: a slot taken before the person, so the
/// first person's deliveries fill all eight slots waiting for them and nobody else's is worked.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_held_person_does_not_stall_the_others_deliveries() -> erris::Result<()> {
    let hooked = hooked(64).await?;
    let first = hooked.connection.id;
    let second = hooked.rig.connect("U2", "O2").await?;
    hooked.rig.store.set_webhook(second.id, Some(&Hook { id: "w2".to_owned(), secret: SECRET.to_owned() })).await?;
    for n in 1..=10 {
        hooked.rig.world().tasks.push(task(&format!("k{n}"), "Call Bob", &format!("T{n}"), Some(5)));
        hooked.rig.store.remember_pair(first, &format!("T{n}"), &format!("k{n}"), PENDING, None).await?;
    }
    hooked.rig.world().tasks.push(task("k20", "Call Ann", "T20", Some(5)));
    hooked.rig.store.remember_pair(second.id, "T20", "k20", PENDING, None).await?;
    let held = hooked.rig.fleet.person(first).await;
    for n in 1..=10 {
        be::eq!(hooked.deliver(&format!("d{n}"), "task.completed", &format!("k{n}")).await?, 204)?;
    }
    let now = Timestamp::now().as_second();
    be::eq!(hooked.post("w2", SECRET, now, &body("d20", "task.completed", "k20")).await?.0, 204)?;
    let (rig, _base, stop, worker) = start_worker(hooked);
    let worked = crate::test_rig::until(|| updates(&rig) == vec![update("T20", "completed")]).await;
    be::sure!(worked, "the second person's delivery waited for the first person")?;
    drop(held);
    be::sure!(crate::test_rig::until(|| updates(&rig).len() == 11).await, "the held person's deliveries were lost")?;
    stop.send_replace(true);
    worker.await?;
    Ok(())
}

/// Two deliveries for one task while its work waits for the person: the second is answered 204 and counted
/// `duplicate`, and the task is read once and Slack called once. Mutations: no coalescing (two reads, two calls), the
/// task let go when its work is taken from the queue rather than when it starts reading.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn deliveries_of_one_waiting_task_coalesce() -> erris::Result<()> {
    let hooked = hooked(16).await?;
    let id = hooked.connection.id;
    hooked.rig.world().tasks.push(task("k1", "Call Bob", "T1", Some(5)));
    hooked.rig.store.remember_pair(id, "T1", "k1", PENDING, None).await?;
    let held = hooked.rig.fleet.person(id).await;
    let (rig, base, stop, worker) = start_worker(hooked);
    be::eq!(post_delivery(&base, "d1", "k1").await?, 204)?;
    // The worker takes it from the queue and waits for the person.
    tokio::time::sleep(Duration::from_millis(200)).await;
    be::eq!(post_delivery(&base, "d2", "k1").await?, 204)?;
    be::eq!(counted(&rig, "hook_deliveries", "result", "duplicate")?, some("1"))?;
    drop(held);
    stop.send_replace(true);
    worker.await?;
    be::eq!(gets(&rig, "/api/v1/tasks/k1"), 1)?;
    be::eq!(updates(&rig), vec![update("T1", "completed")])?;
    Ok(())
}

/// A delivery that arrives while the work of an earlier one for the same task is reading that task is queued and
/// worked again: the task, completed in OpenTodo after that read was answered (open, nothing to send), is read a
/// second time and its to-do completed in Slack; both deliveries are counted `queued`. Mutation: the task let go of
/// the pending ones after its work rather than before the read (the second delivery taken as a duplicate, the
/// completion left to the watch).
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_delivery_while_the_task_is_read_is_worked_again() -> erris::Result<()> {
    let paced = crate::test_rig::paced_rig(Duration::ZERO, Duration::from_millis(800)).await?;
    let hooked = hooked_on(paced, 16).await?;
    let id = hooked.connection.id;
    hooked.rig.world().tasks.push(task("k1", "Call Bob", "T1", None));
    hooked.rig.store.remember_pair(id, "T1", "k1", PENDING, None).await?;
    let (rig, base, stop, worker) = start_worker(hooked);
    be::eq!(post_delivery(&base, "d1", "k1").await?, 204)?;
    // OpenTodo has answered the read, and holds the answer back for the pace.
    let reading = crate::test_rig::until(|| gets(&rig, "/api/v1/tasks/k1") == 1).await;
    be::sure!(reading, "the first delivery's work never read the task")?;
    {
        let mut world = rig.world();
        let found = world.tasks.iter_mut().find(|task| task.get("id") == Some(&json!("k1")));
        let fields = be::some!(found.and_then(Value::as_object_mut))?;
        fields.insert("completed_at".to_owned(), json!(5));
    }
    be::eq!(post_delivery(&base, "d2", "k1").await?, 204)?;
    be::eq!(counted(&rig, "hook_deliveries", "result", "queued")?, some("2"))?;
    let completed = crate::test_rig::until(|| updates(&rig) == vec![update("T1", "completed")]).await;
    be::sure!(completed, "the delivery that came during the read was not worked")?;
    be::eq!(gets(&rig, "/api/v1/tasks/k1"), 2)?;
    stop.send_replace(true);
    worker.await?;
    Ok(())
}

/// Slack refused the watch's update of one to-do for good; a delivery for another task of the same person leaves
/// that refusal in place, so the next round does not send it again. Mutation: the one-task push pruning every
/// refusal it was not given.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_delivery_keeps_the_refusal_of_another_todo() -> erris::Result<()> {
    let rig = rig(Duration::ZERO).await?;
    let connection = rig.connect("U1", "O1").await?;
    rig.world().tasks.extend([task("k1", "Call Bob", "T1", Some(5)), task("k2", "Call Ann", "T2", None)]);
    rig.world().update = UpdateAnswer::Refused("not_allowed");
    rig.store.remember_pair(connection.id, "T1", "k1", PENDING, None).await?;
    rig.store.remember_pair(connection.id, "T2", "k2", PENDING, None).await?;
    rig.fleet.watch_round(&rig.store).await;
    be::eq!(updates(&rig), vec![update("T1", "completed")])?;

    let pair = be::some!(rig.store.pair_by_task(connection.id, "k2").await?)?;
    {
        let mut person = rig.fleet.person(connection.id).await;
        rig.fleet.push_task(&rig.store, &connection, &mut person, &pair).await;
    }
    rig.fleet.watch_round(&rig.store).await;
    be::eq!(updates(&rig), vec![update("T1", "completed")])?;
    Ok(())
}

/// The webhook is kept as `HOOKS_URL` asks: made and stored when there is none; switched on again when OpenTodo
/// switched it off; made anew when OpenTodo no longer has it; replaced when its address differs; deleted and cleared
/// once `HOOKS_URL` is unset; each is counted by what it did. Mutations: a webhook made but not stored, a
/// switched-off one left off, a gone one never made again, one pointing elsewhere kept, one left behind without
/// `HOOKS_URL`, a repair counted under another action.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn ensure_keeps_the_webhook_as_hooks_url_asks() -> erris::Result<()> {
    let rig = rig(Duration::ZERO).await?;
    rig.connect("U1", "O1").await?;
    let client = opentodo::Client::new(&rig.opentodo_base, "ot-secret-O1")?;
    let hook_of = |connection: &Connection| connection.webhook.clone().map(|hook| (hook.id, hook.secret));

    ensure(&rig.store, &client, &current(&rig).await?, Some(HOOKS_URL), &rig.metrics).await?;
    let made = be::some!(hook_of(&current(&rig).await?))?;
    let webhook = be::some!(rig.world().webhooks.get(&made.0).cloned())?;
    be::eq!(webhook.get("url"), Some(&json!(HOOKS_URL)))?;
    be::eq!(webhook.get("events"), Some(&json!(EVENTS)))?;
    be::eq!(made.1, format!("whsec_{}", made.0.trim_start_matches('w')))?;

    set_field(&rig, &made.0, "enabled", json!(false));
    ensure(&rig.store, &client, &current(&rig).await?, Some(HOOKS_URL), &rig.metrics).await?;
    be::eq!(hook_of(&current(&rig).await?), Some(made.clone()))?;
    let enabled = rig.world().webhooks.get(&made.0).and_then(|webhook| webhook.get("enabled").cloned());
    be::eq!(enabled, Some(json!(true)))?;

    rig.world().webhooks.clear();
    ensure(&rig.store, &client, &current(&rig).await?, Some(HOOKS_URL), &rig.metrics).await?;
    let anew = be::some!(hook_of(&current(&rig).await?))?;
    be::sure!(anew.0 != made.0, "a gone webhook was not made anew")?;
    be::sure!(rig.world().webhooks.contains_key(&anew.0), "the new webhook is not in OpenTodo")?;

    set_field(&rig, &anew.0, "url", json!("https://elsewhere.example.com/hooks"));
    ensure(&rig.store, &client, &current(&rig).await?, Some(HOOKS_URL), &rig.metrics).await?;
    let replaced = be::some!(hook_of(&current(&rig).await?))?;
    be::sure!(replaced.0 != anew.0, "a webhook pointing elsewhere was kept")?;
    be::eq!(rig.world().webhooks.keys().cloned().collect::<Vec<_>>(), vec![replaced.0.clone()])?;

    ensure(&rig.store, &client, &current(&rig).await?, None, &rig.metrics).await?;
    be::none!(hook_of(&current(&rig).await?))?;
    be::empty!(rig.world().webhooks)?;
    for (action, times) in [("created", "2"), ("enabled", "1"), ("replaced", "1"), ("removed", "1"), ("failed", "0")] {
        be::eq!(counted(&rig, "webhook_repairs", "action", action)?, some(times), "{action}")?;
    }
    Ok(())
}

/// `ensure` called twice for a new connection, the second time with the snapshot taken before the first made the
/// webhook (as the watch round holds one while the connect step makes it), leaves one webhook in OpenTodo and that
/// one stored. Mutation: the snapshot trusted, so the second call makes another webhook and overwrites the first.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn ensure_with_a_stale_snapshot_makes_no_second_webhook() -> erris::Result<()> {
    let rig = rig(Duration::ZERO).await?;
    let stale = rig.connect("U1", "O1").await?;
    let client = opentodo::Client::new(&rig.opentodo_base, "ot-secret-O1")?;
    ensure(&rig.store, &client, &stale, Some(HOOKS_URL), &rig.metrics).await?;
    ensure(&rig.store, &client, &stale, Some(HOOKS_URL), &rig.metrics).await?;
    let made: Vec<String> = rig.world().webhooks.keys().cloned().collect();
    be::len!(made, 1)?;
    let stored = be::some!(current(&rig).await?.webhook)?;
    be::eq!(made, vec![stored.id])?;
    Ok(())
}

/// In a dry run with `HOOKS_URL` the watch round makes no webhook call: a person without a webhook gets none, one whose
/// webhook OpenTodo switched off keeps it off. Mutation: the dry run not read before keeping the webhook (a `POST
/// /webhooks`, a switch-on).
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_dry_run_watch_round_makes_no_webhook_call() -> erris::Result<()> {
    let rig = crate::test_rig::dry_hooks_rig(HOOKS_URL).await?;
    rig.connect("U1", "O1").await?;
    let second = rig.connect("U2", "O2").await?;
    rig.store.set_webhook(second.id, Some(&Hook { id: "w2".to_owned(), secret: SECRET.to_owned() })).await?;
    let switched_off = json!({ "id": "w2", "url": HOOKS_URL, "events": EVENTS, "enabled": false });
    rig.world().webhooks.insert("w2".to_owned(), switched_off);
    rig.fleet.watch_round(&rig.store).await;
    let hook_calls: Vec<String> = requests(&rig.opentodo)
        .into_iter()
        .filter(|seen| seen.path.starts_with("/api/v1/webhooks"))
        .map(|seen| format!("{} {}", seen.method, seen.path))
        .collect();
    be::empty!(hook_calls)?;
    be::none!(current(&rig).await?.webhook)?;
    let enabled = rig.world().webhooks.get("w2").and_then(|webhook| webhook.get("enabled").cloned());
    be::eq!(enabled, Some(json!(false)))?;
    Ok(())
}

/// With `HOOKS_URL` the watch round still sends a change no delivery announced, and keeps the person's webhook: it
/// makes one, and switches it on again once OpenTodo switched it off. OpenTodo refusing the address as private does
/// not stop the round. Mutations: the watch skipped when webhooks are on, the webhook not kept by the round, a
/// webhook failure skipping the person's watch.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn the_watch_round_keeps_the_webhook_and_still_pushes() -> erris::Result<()> {
    let rig = hooks_rig(HOOKS_URL).await?;
    let connection = rig.connect("U1", "O1").await?;
    rig.world().tasks.push(task("k1", "Call Bob", "T1", Some(5)));
    rig.store.remember_pair(connection.id, "T1", "k1", PENDING, None).await?;
    rig.fleet.watch_round(&rig.store).await;
    be::eq!(updates(&rig), vec![update("T1", "completed")])?;
    let hook = be::some!(current(&rig).await?.webhook)?;
    be::sure!(rig.world().webhooks.contains_key(&hook.id), "the round made no webhook")?;

    set_field(&rig, &hook.id, "enabled", json!(false));
    rig.fleet.watch_round(&rig.store).await;
    let enabled = rig.world().webhooks.get(&hook.id).and_then(|webhook| webhook.get("enabled").cloned());
    be::eq!(enabled, Some(json!(true)))?;

    let rig = hooks_rig(HOOKS_URL).await?;
    let connection = rig.connect("U1", "O1").await?;
    rig.world().webhook_refusal = Some((StatusCode::BAD_REQUEST, "private_target"));
    rig.world().tasks.push(task("k1", "Call Bob", "T1", Some(5)));
    rig.store.remember_pair(connection.id, "T1", "k1", PENDING, None).await?;
    rig.fleet.watch_round(&rig.store).await;
    be::eq!(updates(&rig), vec![update("T1", "completed")])?;
    be::none!(current(&rig).await?.webhook)?;
    Ok(())
}
