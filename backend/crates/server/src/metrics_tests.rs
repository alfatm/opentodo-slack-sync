//! Pure tests of [`crate::metrics::Metrics`]: what each method does to the encoded text.

use crate::fleet::PassEnd;
use crate::metrics::{Delivery, Failure, Metrics, Repair, Worked};
use crate::pass::Outcome;
use erris::be;
use erris::prelude::*;
use jiff::Timestamp;

/// The sample lines of `metrics`, without the `# HELP` and `# TYPE` lines.
fn samples(metrics: &Metrics) -> erris::Result<Vec<String>> {
    let text = metrics.encode()?;
    Ok(text.lines().filter(|line| !line.starts_with('#')).map(str::to_owned).collect())
}

/// The sample lines `act` changed on a fresh [`Metrics`], as they read after it.
fn moved(act: impl FnOnce(&Metrics)) -> erris::Result<Vec<String>> {
    let metrics = Metrics::new();
    let before = samples(&metrics)?;
    act(&metrics);
    let after = samples(&metrics)?;
    be::eq!(after.len(), before.len(), "a series appeared or went")?;
    Ok(after.into_iter().filter(|line| !before.contains(line)).collect())
}

fn lines<S: AsRef<str>>(expected: &[S]) -> Vec<String> {
    expected.iter().map(|line| line.as_ref().to_owned()).collect()
}

/// A fresh set holds the build's version at 1 and every series of the closed label sets at 0, each name prefixed.
/// Mutations: the version not this build's, the prefix dropped, a value of a closed set missing until first counted,
/// a counter registered with `_total` twice.
#[test]
fn a_fresh_set_holds_every_closed_series_at_zero() -> erris::Result<()> {
    let all = samples(&Metrics::new())?;
    let version = env!("CARGO_PKG_VERSION");
    be::sure!(all.contains(&format!("todosync_build_info{{version=\"{version}\"}} 1")), "{all:?}")?;
    for line in [
        "todosync_socket_connected 0",
        "todosync_connections 0",
        "todosync_watch_last_round_timestamp_seconds 0",
        "todosync_nightly_last_round_timestamp_seconds 0",
        "todosync_passes_total{end=\"rate_limited\"} 0",
        "todosync_tasks_created_total 0",
        "todosync_postponed_total 0",
        "todosync_failures_total{what=\"rewrite\"} 0",
        "todosync_hook_deliveries_total{result=\"bad_request\"} 0",
        "todosync_hook_work_total{result=\"dropped\"} 0",
        "todosync_webhook_repairs_total{action=\"enabled\"} 0",
    ] {
        be::sure!(all.iter().any(|sample| sample == line), "{line} missing")?;
    }
    be::sure!(all.iter().all(|sample| sample.starts_with("todosync_")), "a series without the prefix")?;
    be::sure!(!all.iter().any(|sample| sample.contains("_total_total")), "a counter named twice")?;
    Ok(())
}

/// Each method moves exactly its own series, by the amount it says. Mutations: a method moving another series or a
/// label value of another, `pass_ended` ignoring what a pass put off or counting it for a failed pass, the watch's
/// time or connections not set, the nightly round's time not set, a closed set's label value spelt otherwise.
#[test]
fn each_method_moves_exactly_its_series() -> erris::Result<()> {
    be::eq!(moved(|m| m.socket_connected(true))?, lines(&["todosync_socket_connected 1"]))?;
    let at = Timestamp::from_second(1_700_000_000)?;
    be::eq!(
        moved(|m| m.watch_round_ended(3, at))?,
        lines(&["todosync_connections 3", "todosync_watch_last_round_timestamp_seconds 1700000000"])
    )?;
    be::eq!(
        moved(|m| m.nightly_round_ended(at))?,
        lines(&["todosync_nightly_last_round_timestamp_seconds 1700000000"])
    )?;
    let done = PassEnd::Done(Outcome { postponed: 2, created: 5, ..Outcome::default() });
    be::eq!(
        moved(|m| m.pass_ended(done))?,
        lines(&["todosync_postponed_total 2", "todosync_passes_total{end=\"done\"} 1"])
    )?;
    for (end, label) in
        [(PassEnd::RateLimited, "rate_limited"), (PassEnd::DeadToken, "dead_token"), (PassEnd::Failed, "failed")]
    {
        be::eq!(moved(|m| m.pass_ended(end))?, lines(&[&format!("todosync_passes_total{{end=\"{label}\"}} 1")]))?;
    }
    be::eq!(moved(Metrics::task_created)?, lines(&["todosync_tasks_created_total 1"]))?;
    be::eq!(moved(Metrics::task_updated)?, lines(&["todosync_tasks_updated_total 1"]))?;
    be::eq!(moved(Metrics::task_reworded)?, lines(&["todosync_tasks_reworded_total 1"]))?;
    be::eq!(moved(Metrics::todo_updated)?, lines(&["todosync_todos_updated_total 1"]))?;
    for (what, label) in [
        (Failure::TaskCreate, "task_create"),
        (Failure::TaskUpdate, "task_update"),
        (Failure::TodoUpdate, "todo_update"),
        (Failure::Rewrite, "rewrite"),
    ] {
        be::eq!(moved(|m| m.failed(what))?, lines(&[&format!("todosync_failures_total{{what=\"{label}\"}} 1")]))?;
    }
    for (answer, label) in [
        (Delivery::Queued, "queued"),
        (Delivery::Duplicate, "duplicate"),
        (Delivery::Ignored, "ignored"),
        (Delivery::Unauthorized, "unauthorized"),
        (Delivery::BadRequest, "bad_request"),
        (Delivery::Busy, "busy"),
    ] {
        let expected = format!("todosync_hook_deliveries_total{{result=\"{label}\"}} 1");
        be::eq!(moved(|m| m.hook_delivered(answer))?, lines(&[&expected]))?;
    }
    for (worked, label) in [
        (Worked::Pushed, "pushed"),
        (Worked::Nothing, "nothing"),
        (Worked::Dropped, "dropped"),
        (Worked::Failed, "failed"),
    ] {
        let expected = format!("todosync_hook_work_total{{result=\"{label}\"}} 1");
        be::eq!(moved(|m| m.hook_worked(worked))?, lines(&[&expected]))?;
    }
    for (action, label) in [
        (Repair::Created, "created"),
        (Repair::Enabled, "enabled"),
        (Repair::Replaced, "replaced"),
        (Repair::Removed, "removed"),
        (Repair::Failed, "failed"),
    ] {
        let expected = format!("todosync_webhook_repairs_total{{action=\"{label}\"}} 1");
        be::eq!(moved(|m| m.webhook_repaired(action))?, lines(&[&expected]))?;
    }
    Ok(())
}

/// A disabled connection adds the series of its reason, the first time it is met. Mutation: the reason dropped from
/// the label.
#[test]
fn a_disable_is_counted_by_its_reason() -> erris::Result<()> {
    let metrics = Metrics::new();
    metrics.connection_disabled("Slack token no longer works");
    metrics.connection_disabled("Slack token no longer works");
    let all = samples(&metrics)?;
    let line = "todosync_connections_disabled_total{reason=\"Slack token no longer works\"} 2";
    be::sure!(all.iter().any(|sample| sample == line), "{all:?}")?;
    Ok(())
}
