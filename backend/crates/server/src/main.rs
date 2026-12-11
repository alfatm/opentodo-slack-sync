//! `opentodo-slack-sync`: configuration, the sync and invitation loops, and the HTTP server of health and the connect
//! flow.

mod config;
mod fleet;
mod invite;
mod pass;
mod web;

#[cfg(test)]
mod fleet_tests;
#[cfg(test)]
mod invite_tests;
#[cfg(test)]
mod test_support;
#[cfg(test)]
mod web_tests;

use clap::{Parser, Subcommand};
use config::Env;
use erris::prelude::*;
use fleet::Fleet;
use invite::Inviter;
use std::sync::Arc;
use std::sync::atomic::AtomicI64;
use std::time::Duration;
use store::Store;
use tokio::net::TcpListener;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::watch;

#[derive(Parser)]
#[command(version, about = "Keeps each connected person's Slack To-dos and their OpenTodo tasks in step")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Migrate the database, then serve the connect flow and sync every connection on a timer until stopped.
    Run,
}

#[tokio::main]
async fn main() -> erris::Result<()> {
    let cli = Cli::parse();
    let env = Env::read()?;
    let filter = tracing_subscriber::EnvFilter::try_new(&env.log).wrap_report("LOG is not a filter directive")?;
    tracing_subscriber::fmt().json().with_env_filter(filter).init();
    match cli.command {
        Command::Run => run(&env).await,
    }
}

async fn run(env: &Env) -> erris::Result<()> {
    let store = Store::connect(&env.database_url, &env.encryption_key).await?;
    store.migrate().await?;
    let public = web::Public::parse(&env.public_url)?;
    let zone = env.zone()?;
    let invitations = env.invitation_tokens();
    let app = Arc::new(slack::App::new(
        &env.slack.api_url,
        &env.slack.authorize_url,
        &env.slack.client_id,
        &env.slack.client_secret,
        invitations.map(|(bot, _)| bot),
    )?);

    // No pass finished for three periods is a stall worth a restart; one failed round is the database being away.
    let poll_seconds = env.poll_seconds.max(5);
    // The longest one pass may take (fleet's timeout) is inside the window, or a single slow person would read as a
    // stall.
    let stale_after = i64::try_from(poll_seconds.saturating_mul(3).saturating_add(240)).unwrap_or(i64::MAX);
    let last_round = Arc::new(AtomicI64::new(0));
    let health = web::Health { last_round: Arc::clone(&last_round), stale_after };
    let routes = web::router(
        web::Web::new(
            store.clone(),
            Arc::clone(&app),
            public.clone(),
            env.opentodo.url.clone(),
            env.slack.api_url.clone(),
        ),
        health,
    );
    let listener = TcpListener::bind(&env.listen).await.wrap_report(format_args!("binding {}", env.listen))?;
    let server = tokio::spawn(async move { axum::serve(listener, routes).await });

    let mut terminate = signal(SignalKind::terminate()).wrap_report("listening for SIGTERM")?;
    let mut interrupt = signal(SignalKind::interrupt()).wrap_report("listening for SIGINT")?;
    let (stop, stopped) = watch::channel(false);

    let fleet = Fleet::new(
        fleet::Settings {
            slack_api_url: env.slack.api_url.clone(),
            opentodo_url: env.opentodo.url.clone(),
            project: env.opentodo.project.clone(),
            field: env.opentodo.field.clone(),
            zone,
            dry_run: env.dry_run,
        },
        last_round,
    );
    let syncing = tokio::spawn(fleet::run(fleet, store.clone(), Duration::from_secs(poll_seconds), stopped.clone()));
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
        invitations = inviting.is_some(),
        invite_seconds,
        dry_run = env.dry_run,
        listen = %env.listen,
        "started",
    );

    tokio::select! {
        _ = terminate.recv() => {},
        _ = interrupt.recv() => {},
    }
    stop.send_replace(true);
    let synced = syncing.await;
    if let Some(failure) = synced.err() {
        tracing::warn!(error = %failure, "the sync loop ended abnormally");
    }
    if let Some(inviting) = inviting {
        let invited = inviting.await;
        if let Some(failure) = invited.err() {
            tracing::warn!(error = %failure, "the invitation loop ended abnormally");
        }
    }
    server.abort();
    tracing::info!("stopped");
    Ok(())
}
