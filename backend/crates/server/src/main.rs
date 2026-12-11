//! `opentodo-slack-sync`: configuration, the polling loop and the health endpoint.

mod config;
mod pass;

use axum::Router;
use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::get;
use clap::{Parser, Subcommand};
use config::Env;
use erris::prelude::*;
use jiff::Timestamp;
use model::{TodoStatus, TodoUpdate};
use pass::Sides;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::signal::unix::{SignalKind, signal};
use tokio::time::MissedTickBehavior;

#[derive(Parser)]
#[command(version, about = "Keeps one person's Slack To-dos and their OpenTodo tasks in step")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Sync on a timer until stopped.
    Run,
    /// One pass, then exit; with DRY_RUN=true it only logs what it would send.
    Once,
    /// Check the Slack token against the live API: list the to-dos, and with --write create one and complete it.
    Probe {
        #[arg(long)]
        write: bool,
    },
}

#[tokio::main]
async fn main() -> erris::Result<()> {
    let cli = Cli::parse();
    let env = Env::read()?;
    let filter = tracing_subscriber::EnvFilter::try_new(&env.log).wrap_report("LOG is not a filter directive")?;
    tracing_subscriber::fmt().json().with_env_filter(filter).init();

    let slack = slack::Client::new(&env.slack.api_url, &env.slack.token)?;
    match cli.command {
        Command::Probe { write } => probe(&slack, write).await,
        Command::Once => {
            let outcome = sides(&env, slack)?.pass().await?;
            tracing::info!(?outcome, dry_run = env.dry_run, "pass done");
            Ok(())
        }
        Command::Run => run(&env, sides(&env, slack)?).await,
    }
}

fn sides(env: &Env, slack: slack::Client) -> erris::Result<Sides> {
    Ok(Sides {
        slack,
        opentodo: opentodo::Client::new(&env.opentodo.url, &env.opentodo.token)?,
        project_name: env.opentodo.project.clone(),
        field_name: env.opentodo.field.clone(),
        zone: env.zone()?,
        dry_run: env.dry_run,
        names: tokio::sync::Mutex::default(),
    })
}

/// Unix seconds of the last pass that read both sides; `0` before the first.
type LastGood = Arc<AtomicI64>;

async fn run(env: &Env, sides: Sides) -> erris::Result<()> {
    let last_good: LastGood = Arc::new(AtomicI64::new(0));
    let listener = TcpListener::bind(&env.listen).await.wrap_report(format_args!("binding {}", env.listen))?;
    // Three missed passes is a stall worth a restart; a single failed one is Slack or OpenTodo being away.
    let poll_seconds = env.poll_seconds.max(5);
    let stale_after = i64::try_from(poll_seconds.saturating_mul(3).saturating_add(60)).unwrap_or(i64::MAX);
    let health = Router::new()
        .route("/healthz", get(|| async { StatusCode::OK }))
        .route("/readyz", get(ready))
        .with_state((Arc::clone(&last_good), stale_after));
    let server = tokio::spawn(async move { axum::serve(listener, health).await });

    let mut terminate = signal(SignalKind::terminate()).wrap_report("listening for SIGTERM")?;
    let mut interrupt = signal(SignalKind::interrupt()).wrap_report("listening for SIGINT")?;
    let mut ticker = tokio::time::interval(Duration::from_secs(poll_seconds));
    // A pass longer than the period is followed by a full period, never by a burst of late ticks.
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
    tracing::info!(poll_seconds, dry_run = env.dry_run, listen = %env.listen, "started");

    let mut running = true;
    while running {
        tokio::select! {
            _ = ticker.tick() => {
                let passed = sides.pass().await;
                match passed {
                    Ok(outcome) => {
                        last_good.store(Timestamp::now().as_second(), Ordering::Relaxed);
                        if outcome == (pass::Outcome { skipped: outcome.skipped, ..pass::Outcome::default() }) {
                            tracing::debug!(?outcome, "pass done, nothing to send");
                        } else {
                            tracing::info!(?outcome, "pass done");
                        }
                    },
                    Err(report) => tracing::warn!(error = ?report, "pass failed, nothing was sent"),
                }
            },
            _ = terminate.recv() => running = false,
            _ = interrupt.recv() => running = false,
        }
    }
    server.abort();
    tracing::info!("stopped");
    Ok(())
}

/// 200 while passes keep reading both sides; 503 before the first one and once none has for three periods and a
/// minute.
async fn ready(State((last_good, stale_after)): State<(LastGood, i64)>) -> StatusCode {
    let age = Timestamp::now().as_second().saturating_sub(last_good.load(Ordering::Relaxed));
    if age <= stale_after { StatusCode::OK } else { StatusCode::SERVICE_UNAVAILABLE }
}

async fn probe(slack: &slack::Client, write: bool) -> erris::Result<()> {
    let todos = slack.list_all().await.wrap_report("todos.list")?;
    let pending = todos.iter().filter(|todo| todo.status == TodoStatus::Pending).count();
    let completed = todos.iter().filter(|todo| todo.status == TodoStatus::Completed).count();
    tracing::info!(total = todos.len(), pending, completed, "todos.list works");
    for todo in todos.iter().filter(|todo| todo.status != TodoStatus::Completed).take(5) {
        tracing::info!(title = %todo.title, status = ?todo.status, source = ?todo.source, due = ?todo.date_due, "a to-do");
    }
    if write {
        let made = slack.create("opentodo-slack-sync probe", None).await.wrap_report("todos.create")?;
        tracing::info!(id = %made.id, "todos.create works");
        let update = TodoUpdate { status: Some(TodoStatus::Completed), date_due: None };
        let done = slack.update(&made.id, &update).await.wrap_report("todos.update")?;
        tracing::info!(status = ?done.status, "todos.update works; the probe to-do is completed");
    }
    Ok(())
}
