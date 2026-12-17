//! `opentodo-slack-sync`: configuration, the Socket Mode loop of what people ask, the OpenTodo watch, unless
//! `NIGHTLY_SYNC=off` the nightly sync, the invitation loop, the HTTP server of health, metrics and the connect
//! flow, with `HOOKS_URL` the listener of OpenTodo's webhook deliveries and their worker, and with
//! `OPENTODO_ALLOW_AGENT_CHANGES` a start-up task that lets AI assistants change the tasks of people connected
//! before.

mod agents;
mod commands;
mod config;
mod fleet;
mod home;
mod hooks;
mod invite;
mod metrics;
mod nightly;
mod pass;
mod restore;
mod socket;
mod web;

#[cfg(test)]
mod agents_tests;
#[cfg(test)]
mod commands_tests;
#[cfg(test)]
mod config_tests;
#[cfg(test)]
mod fleet_tests;
#[cfg(test)]
mod home_tests;
#[cfg(test)]
mod hooks_tests;
#[cfg(test)]
mod invite_tests;
#[cfg(test)]
mod metrics_tests;
#[cfg(test)]
mod nightly_tests;
#[cfg(test)]
mod restore_tests;
#[cfg(test)]
mod test_rig;
#[cfg(test)]
mod test_support;
#[cfg(test)]
mod web_tests;

use clap::{Parser, Subcommand};
use commands::Commands;
use config::Env;
use erris::prelude::*;
use fleet::{Clock, Fleet};
use invite::Inviter;
use metrics::Metrics;
use std::sync::Arc;
use std::sync::atomic::AtomicI64;
use std::time::Duration;
use store::Store;
use tokio::net::TcpListener;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::{mpsc, watch};

/// How long the work in flight at a stop may take to finish: inside Kubernetes' default grace period of 30 s.
const DRAIN_DEADLINE: Duration = Duration::from_secs(25);

#[derive(Parser)]
#[command(
    version,
    about = "Turns Slack messages into OpenTodo tasks and keeps a person's To-dos and tasks in step on request"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Migrate the database, then serve the connect flow, answer what people ask in Slack and watch OpenTodo until
    /// stopped.
    Run,
    /// Puts people's Slack to-dos back to the snapshot the nightly sync kept for a night: whether each is done, and
    /// its due. Shows what it would change; changes it only with `--apply`.
    Restore {
        /// The night of the snapshot, `YYYY-MM-DD`.
        #[arg(long)]
        night: String,
        /// Only this person's to-dos, by Slack user id; without it, everybody's.
        #[arg(long)]
        slack_user: Option<String>,
        /// Change the to-dos; without it the command only shows.
        #[arg(long)]
        apply: bool,
    },
}

#[tokio::main]
async fn main() -> erris::Result<()> {
    let cli = Cli::parse();
    let env = Env::read()?;
    match cli.command {
        Command::Run => {
            let filter =
                tracing_subscriber::EnvFilter::try_new(&env.log).wrap_report("LOG is not a filter directive")?;
            tracing_subscriber::fmt().json().with_env_filter(filter).init();
            run(&env).await
        }
        // The store is not migrated: a restore reads what the running service wrote and serves nothing.
        Command::Restore { night, slack_user, apply } => {
            restore::start_log(&env.log)?;
            let store = Store::connect(&env.database_url, &env.encryption_key).await?;
            restore::restore(&store, &env.slack.api_url, &night, slack_user.as_deref(), apply, restore::GAP).await?;
            Ok(())
        }
    }
}

async fn run(env: &Env) -> erris::Result<()> {
    let store = Store::connect(&env.database_url, &env.encryption_key).await?;
    store.migrate().await?;
    let public = web::Public::parse(&env.public_url)?;
    let zone = env.zone()?;
    let nightly = env.nightly()?;
    let nightly_zone = zone.clone();
    let invitations = env.invitation_tokens();
    let app = Arc::new(slack::App::new(
        &env.slack.api_url,
        &env.slack.authorize_url,
        &env.slack.client_id,
        &env.slack.client_secret,
        env.bot_token(),
    )?);

    let hooks_url = env.hooks_url();
    let hooks_path = hooks_url.map(hooks::path_of).transpose()?;
    // No watch round finished for three periods is a stall worth a restart; one failed round is the database being
    // away.
    let poll_seconds = env.poll_seconds();
    // The longest one person may hold a round (fleet's timeout) is inside the window, or a single slow person would
    // read as a stall.
    let stale_after = i64::try_from(poll_seconds.saturating_mul(3).saturating_add(240)).unwrap_or(i64::MAX);
    let last_round = Arc::new(AtomicI64::new(0));
    let metrics = Arc::new(Metrics::new());
    let health = web::Health { last_round: Arc::clone(&last_round), stale_after, metrics: Arc::clone(&metrics) };
    let fleet = Arc::new(Fleet::new(
        fleet::Settings {
            slack_api_url: env.slack.api_url.clone(),
            opentodo_url: env.opentodo.url.clone(),
            zone,
            dry_run: env.dry_run,
            cooldown: Duration::from_secs(env.sync_cooldown_seconds),
            continue_after: fleet::CONTINUE_AFTER,
            hooks_url: hooks_url.map(str::to_owned),
            metrics: Arc::clone(&metrics),
        },
        last_round,
        Clock::default(),
    ));
    let (connected, first_passes) = mpsc::unbounded_channel();
    let routes = web::router(
        web::Web::new(
            store.clone(),
            Arc::clone(&app),
            public.clone(),
            env.opentodo.url.clone(),
            env.slack.api_url.clone(),
            connected,
            hooks_url.map(str::to_owned),
            env.opentodo.allow_agent_changes,
            Arc::clone(&fleet),
        ),
        health,
    );
    let listener = TcpListener::bind(&env.listen).await.wrap_report(format_args!("binding {}", env.listen))?;
    let server = tokio::spawn(async move { axum::serve(listener, routes).await });

    let mut terminate = signal(SignalKind::terminate()).wrap_report("listening for SIGTERM")?;
    let mut interrupt = signal(SignalKind::interrupt()).wrap_report("listening for SIGINT")?;
    let (stop, stopped) = watch::channel(false);
    // People connected before the setting was turned on; those connecting from now on are handled as they connect.
    let catching_up = env
        .opentodo
        .allow_agent_changes
        .then(|| tokio::spawn(agents::catch_up(store.clone(), env.opentodo.url.clone(), env.dry_run, stopped.clone())));
    let (queue, deliveries) = mpsc::channel(hooks::QUEUE_CAPACITY);
    let pending = hooks::Pending::default();
    let hooks_server = match &hooks_path {
        Some(path) => {
            let receiver =
                hooks::Receiver::new(store.clone(), queue, pending.clone(), stopped.clone(), Arc::clone(&metrics));
            let listen = &env.hooks.listen;
            let listener = TcpListener::bind(listen).await.wrap_report(format_args!("binding {listen}"))?;
            let routes = hooks::router(path, receiver, hooks::IN_FLIGHT, hooks::REQUEST_TIMEOUT);
            Some(tokio::spawn(async move { axum::serve(listener, routes).await }))
        }
        None => None,
    };

    let working = tokio::spawn(hooks::work(
        Arc::clone(&fleet),
        store.clone(),
        pending,
        deliveries,
        stopped.clone(),
        DRAIN_DEADLINE,
    ));
    let watching = tokio::spawn(fleet::watch(
        Arc::clone(&fleet),
        store.clone(),
        Duration::from_secs(poll_seconds),
        stopped.clone(),
    ));
    let commands = Commands::new(fleet, store.clone(), Arc::clone(&app), &public.origin);
    tokio::spawn(commands.clone().first_passes(first_passes));
    let listening = tokio::spawn(socket::run(
        commands.clone(),
        env.slack.api_url.clone(),
        env.slack.app_token.clone(),
        stopped.clone(),
        metrics,
    ));
    let nightly_mode = match nightly {
        None => "off",
        Some(nightly) if nightly.show => "show",
        Some(_) => "on",
    };
    // Its rounds are the commands' work, which the stop drains; the loop itself only ends.
    let nightly_running =
        nightly.map(|nightly| tokio::spawn(nightly::run(commands.clone(), nightly, nightly_zone, stopped.clone())));
    let invite_seconds = env.invite_seconds.max(60);
    let inviting = match invitations {
        Some((_, admin_token)) => {
            let inviter = Inviter::new(Arc::clone(&app), &env.opentodo.url, admin_token, &public.origin, env.dry_run)?;
            Some(tokio::spawn(invite::run(inviter, store, Duration::from_secs(invite_seconds), stopped)))
        }
        None => None,
    };
    tracing::info!(
        poll_seconds,
        sync_cooldown_seconds = env.sync_cooldown_seconds,
        invitations = inviting.is_some(),
        invite_seconds,
        dry_run = env.dry_run,
        listen = %env.listen,
        hooks = hooks_server.is_some(),
        hooks_listen = %env.hooks.listen,
        agent_changes = env.opentodo.allow_agent_changes,
        nightly = nightly_mode,
        nightly_time = %env.nightly.time,
        "started",
    );
    if env.dry_run {
        tracing::info!(
            "dry run: no person's switch letting AI apps change tasks is turned on, and no webhook is made, \
             repaired or removed; deliveries of the webhooks there are still received",
        );
    }

    tokio::select! {
        _ = terminate.recv() => {},
        _ = interrupt.recv() => {},
    }
    stop.send_replace(true);
    let listened = listening.await;
    if let Some(failure) = listened.err() {
        tracing::warn!(error = %failure, "the Socket Mode loop ended abnormally");
    }
    // What people asked for and the deliveries taken before the stop are finished, within the pod's grace period.
    let (watched, (), worked) = tokio::join!(watching, commands.drain(DRAIN_DEADLINE), working);
    if let Some(failure) = watched.err() {
        tracing::warn!(error = %failure, "the OpenTodo watch ended abnormally");
    }
    if let Some(failure) = worked.err() {
        tracing::warn!(error = %failure, "the worker of the deliveries ended abnormally");
    }
    if let Some(nightly_running) = nightly_running {
        let ended = nightly_running.await;
        if let Some(failure) = ended.err() {
            tracing::warn!(error = %failure, "the nightly sync loop ended abnormally");
        }
    }
    if let Some(inviting) = inviting {
        let invited = inviting.await;
        if let Some(failure) = invited.err() {
            tracing::warn!(error = %failure, "the invitation loop ended abnormally");
        }
    }
    if let Some(catching_up) = catching_up {
        let caught_up = catching_up.await;
        if let Some(failure) = caught_up.err() {
            tracing::warn!(error = %failure, "the start-up task letting AI apps change tasks ended abnormally");
        }
    }
    server.abort();
    if let Some(hooks_server) = hooks_server {
        hooks_server.abort();
    }
    tracing::info!("stopped");
    Ok(())
}
