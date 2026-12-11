//! The Socket Mode loop: what people do with the app arrives over one connection to Slack and goes to
//! [`Commands`], each item on its own task, so a slow full pass never holds up the connection.
//!
//! A connection that closes, or one that cannot be opened, is opened again after a pause: 1 s, doubling to 30 s,
//! back to 1 s once a connection opens.

use crate::commands::Commands;
use erris::prelude::*;
use std::time::Duration;
use tokio::sync::watch;

const FIRST_PAUSE: Duration = Duration::from_secs(1);
const LONGEST_PAUSE: Duration = Duration::from_secs(30);

/// Connects, hands every incoming item to `commands`, and reconnects, until `stop` turns.
pub async fn run(commands: Commands, api_url: String, app_token: String, mut stop: watch::Receiver<bool>) {
    let mut pause = FIRST_PAUSE;
    let mut running = true;
    while running {
        let connecting = tokio::select! {
            connected = slack::Socket::connect(&api_url, &app_token) => Some(connected),
            _ = stop.changed() => None,
        };
        match connecting {
            None => running = false,
            Some(Ok(socket)) => {
                tracing::info!("Socket Mode connected");
                pause = FIRST_PAUSE;
                running = serve(socket, &commands, &mut stop).await;
            }
            Some(Err(report)) => tracing::warn!(error = ?report, "Socket Mode could not connect"),
        }
        if running {
            tokio::select! {
                () = tokio::time::sleep(pause) => {},
                _ = stop.changed() => running = false,
            }
            pause = pause.saturating_mul(2).min(LONGEST_PAUSE);
        }
    }
}

/// Reads one connection until it ends; `false` when it ended because `stop` turned.
async fn serve(mut socket: slack::Socket, commands: &Commands, stop: &mut watch::Receiver<bool>) -> bool {
    let mut open = true;
    let mut running = true;
    while open {
        tokio::select! {
            next = socket.next() => match next {
                Ok(Some(incoming)) => {
                    tracing::debug!(?incoming, "received");
                    let commands = commands.clone();
                    tokio::spawn(async move { commands.handle(incoming).await });
                }
                Ok(None) => {
                    tracing::info!("Socket Mode closed; reconnecting");
                    open = false;
                }
                Err(report) => {
                    tracing::warn!(error = ?report, "Socket Mode failed; reconnecting");
                    open = false;
                }
            },
            _ = stop.changed() => {
                open = false;
                running = false;
            }
        }
    }
    running
}
