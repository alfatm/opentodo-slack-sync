//! What the service counts for Prometheus, served as `GET /metrics` on the main listener in the text exposition
//! format (0.0.4), every name prefixed `todosync_`.
//!
//! A label holds only a value of a closed set named here: never a person's id, a task id, a channel or any text.
//! Every series of a closed set is there from the start at 0, so a rate over it reads 0 rather than nothing.

use crate::fleet::PassEnd;
use erris::prelude::*;
use jiff::Timestamp;
use prometheus_client::encoding::prometheus_text;
use prometheus_client::metrics::counter::Counter;
use prometheus_client::metrics::family::Family;
use prometheus_client::metrics::gauge::Gauge;
use prometheus_client::registry::Registry;

/// The content type of [`Metrics::encode`]'s text.
pub const CONTENT_TYPE: &str = "text/plain; version=0.0.4; charset=utf-8";

/// One label and its value.
type Label = [(&'static str, &'static str); 1];

/// A single send that failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    TaskCreate,
    TaskUpdate,
    TodoUpdate,
    Rewrite,
}

impl Failure {
    const ALL: [Self; 4] = [Self::TaskCreate, Self::TaskUpdate, Self::TodoUpdate, Self::Rewrite];

    fn value(self) -> &'static str {
        match self {
            Self::TaskCreate => "task_create",
            Self::TaskUpdate => "task_update",
            Self::TodoUpdate => "todo_update",
            Self::Rewrite => "rewrite",
        }
    }
}

/// What the webhook receiver answered a delivery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Delivery {
    Queued,
    /// An id taken before.
    Duplicate,
    /// No task in it: a `ping`.
    Ignored,
    Unauthorized,
    BadRequest,
    /// 503: the listener's requests in flight at their limit, stopping, the connection unreadable, the queue full.
    Busy,
}

impl Delivery {
    const ALL: [Self; 6] =
        [Self::Queued, Self::Duplicate, Self::Ignored, Self::Unauthorized, Self::BadRequest, Self::Busy];

    fn value(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Duplicate => "duplicate",
            Self::Ignored => "ignored",
            Self::Unauthorized => "unauthorized",
            Self::BadRequest => "bad_request",
            Self::Busy => "busy",
        }
    }
}

/// What the worker did with a queued delivery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Worked {
    /// Slack was told something.
    Pushed,
    /// No pair, or nothing to tell.
    Nothing,
    /// The connection is gone.
    Dropped,
    Failed,
}

impl Worked {
    const ALL: [Self; 4] = [Self::Pushed, Self::Nothing, Self::Dropped, Self::Failed];

    fn value(self) -> &'static str {
        match self {
            Self::Pushed => "pushed",
            Self::Nothing => "nothing",
            Self::Dropped => "dropped",
            Self::Failed => "failed",
        }
    }
}

/// What keeping a person's webhook did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Repair {
    Created,
    Enabled,
    Replaced,
    Removed,
    Failed,
}

impl Repair {
    const ALL: [Self; 5] = [Self::Created, Self::Enabled, Self::Replaced, Self::Removed, Self::Failed];

    fn value(self) -> &'static str {
        match self {
            Self::Created => "created",
            Self::Enabled => "enabled",
            Self::Replaced => "replaced",
            Self::Removed => "removed",
            Self::Failed => "failed",
        }
    }
}

const PASS_ENDS: [&str; 4] = ["done", "rate_limited", "dead_token", "failed"];

fn end_value(end: PassEnd) -> &'static str {
    match end {
        PassEnd::Done(_) => "done",
        PassEnd::RateLimited => "rate_limited",
        PassEnd::DeadToken => "dead_token",
        PassEnd::Failed => "failed",
    }
}

/// The service's series. Made once at start and shared; each method moves the series of one thing that happens.
pub struct Metrics {
    registry: Registry,
    socket_connected: Gauge,
    connections: Gauge,
    watch_last_round: Gauge,
    nightly_last_round: Gauge,
    passes: Family<Label, Counter>,
    tasks_created: Counter,
    tasks_updated: Counter,
    tasks_reworded: Counter,
    todos_updated: Counter,
    postponed: Counter,
    failures: Family<Label, Counter>,
    hook_deliveries: Family<Label, Counter>,
    hook_work: Family<Label, Counter>,
    webhook_repairs: Family<Label, Counter>,
    connections_disabled: Family<Label, Counter>,
}

impl Default for Metrics {
    fn default() -> Self {
        Self::new()
    }
}

impl Metrics {
    /// Every series at 0 and `build_info` at 1 for this build's version; holds no global state, so each test may
    /// make its own.
    pub fn new() -> Self {
        let mut registry = Registry::with_prefix("todosync");
        let build_info: Family<Label, Gauge> = Family::default();
        build_info.get_or_create(&[("version", env!("CARGO_PKG_VERSION"))]).set(1);
        registry.register("build_info", "The running version", build_info);

        let socket_connected = Gauge::default();
        let connections = Gauge::default();
        let watch_last_round = Gauge::default();
        let nightly_last_round = Gauge::default();
        let gauges = [
            ("socket_connected", "Whether the Socket Mode connection to Slack is open now", &socket_connected),
            ("connections", "Active connections, as of the last watch round", &connections),
            ("watch_last_round_timestamp_seconds", "Unix time of the last finished watch round", &watch_last_round),
            (
                "nightly_last_round_timestamp_seconds",
                "Unix time of the last nightly sync round that listed the connections",
                &nightly_last_round,
            ),
        ];
        for (name, help, gauge) in gauges {
            registry.register(name, help, gauge.clone());
        }

        let tasks_created = Counter::default();
        let tasks_updated = Counter::default();
        let tasks_reworded = Counter::default();
        let todos_updated = Counter::default();
        let postponed = Counter::default();
        let counters = [
            ("tasks_created", "OpenTodo tasks made, by passes and message shortcuts", &tasks_created),
            ("tasks_updated", "OpenTodo tasks changed from Slack's side", &tasks_updated),
            ("tasks_reworded", "Tasks rewritten by a re-import", &tasks_reworded),
            ("todos_updated", "Slack to-dos changed by passes, the watch and webhook deliveries", &todos_updated),
            ("postponed", "To-dos put off by the lookup budget or Slack's limit", &postponed),
        ];
        for (name, help, counter) in counters {
            registry.register(name, help, counter.clone());
        }

        let passes = family("end", &PASS_ENDS);
        let failures = family("what", &Failure::ALL.map(Failure::value));
        let hook_deliveries = family("result", &Delivery::ALL.map(Delivery::value));
        let hook_work = family("result", &Worked::ALL.map(Worked::value));
        let webhook_repairs = family("action", &Repair::ALL.map(Repair::value));
        let connections_disabled = Family::default();
        let families = [
            ("passes", "Full passes by how they ended", &passes),
            ("failures", "Single sends that failed, by what was sent", &failures),
            ("hook_deliveries", "What the webhook receiver answered", &hook_deliveries),
            ("hook_work", "What the worker did with a queued delivery", &hook_work),
            ("webhook_repairs", "What keeping a person's webhook did", &webhook_repairs),
            ("connections_disabled", "Connections disabled, by reason", &connections_disabled),
        ];
        for (name, help, family) in families {
            registry.register(name, help, family.clone());
        }

        Self {
            registry,
            socket_connected,
            connections,
            watch_last_round,
            nightly_last_round,
            passes,
            tasks_created,
            tasks_updated,
            tasks_reworded,
            todos_updated,
            postponed,
            failures,
            hook_deliveries,
            hook_work,
            webhook_repairs,
            connections_disabled,
        }
    }

    /// Every series in the Prometheus text format, of [`CONTENT_TYPE`].
    pub fn encode(&self) -> erris::Result<String> {
        let mut text = String::new();
        prometheus_text::encode(&mut text, &self.registry).wrap_report("encoding the metrics")?;
        Ok(text)
    }

    /// The Socket Mode connection opened (`true`) or ended (`false`).
    pub fn socket_connected(&self, open: bool) {
        self.socket_connected.set(i64::from(open));
    }

    /// A watch round finished at `at` over `connections` active connections.
    pub fn watch_round_ended(&self, connections: usize, at: Timestamp) {
        self.connections.set(i64::try_from(connections).unwrap_or(i64::MAX));
        self.watch_last_round.set(at.as_second());
    }

    /// A nightly sync round that listed the connections ended at `at`.
    pub fn nightly_round_ended(&self, at: Timestamp) {
        self.nightly_last_round.set(at.as_second());
    }

    /// A full pass ended so; one done adds what it put off.
    pub fn pass_ended(&self, end: PassEnd) {
        self.passes.get_or_create(&[("end", end_value(end))]).inc();
        if let PassEnd::Done(outcome) = end {
            self.postponed.inc_by(u64::try_from(outcome.postponed).unwrap_or(u64::MAX));
        }
    }

    /// OpenTodo took a new task.
    pub fn task_created(&self) {
        self.tasks_created.inc();
    }

    /// OpenTodo took a change of a task that Slack's side asked for.
    pub fn task_updated(&self) {
        self.tasks_updated.inc();
    }

    /// OpenTodo took a re-import's rewrite of a task.
    pub fn task_reworded(&self) {
        self.tasks_reworded.inc();
    }

    /// Slack took a change of a to-do.
    pub fn todo_updated(&self) {
        self.todos_updated.inc();
    }

    /// A single send failed.
    pub fn failed(&self, what: Failure) {
        self.failures.get_or_create(&[("what", what.value())]).inc();
    }

    /// The webhook receiver answered a delivery so.
    pub fn hook_delivered(&self, answer: Delivery) {
        self.hook_deliveries.get_or_create(&[("result", answer.value())]).inc();
    }

    /// The worker was done with a queued delivery so.
    pub fn hook_worked(&self, worked: Worked) {
        self.hook_work.get_or_create(&[("result", worked.value())]).inc();
    }

    /// Keeping a person's webhook did this.
    pub fn webhook_repaired(&self, action: Repair) {
        self.webhook_repairs.get_or_create(&[("action", action.value())]).inc();
    }

    /// A connection was disabled with `reason`, one of the service's fixed reasons.
    pub fn connection_disabled(&self, reason: &'static str) {
        self.connections_disabled.get_or_create(&[("reason", reason)]).inc();
    }
}

/// A family of counters by `key`, each of `values` there at 0.
fn family(key: &'static str, values: &[&'static str]) -> Family<Label, Counter> {
    let family = Family::default();
    for value in values {
        drop(family.get_or_create(&[(key, *value)]));
    }
    family
}
