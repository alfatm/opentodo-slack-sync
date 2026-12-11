//! The Socket Mode loop: what people do with the app arrives over one connection to Slack and goes to
//! [`Commands`], each item on its own task, so a slow full pass never holds up the connection.
//!
//! A connection Slack closed, as it does from time to time, or one that went silent is opened again at once. One
//! that failed, or that could not be opened, is opened again after a pause: 1 s, doubling to 30 s, back to 1 s once
//! a connection opens.

use crate::commands::Commands;
use erris::prelude::*;
use std::time::Duration;
use tokio::sync::watch;

/// The breath between a connection Slack closed and the next one.
const CLOSED_PAUSE: Duration = Duration::from_millis(250);
const FIRST_PAUSE: Duration = Duration::from_secs(1);
const LONGEST_PAUSE: Duration = Duration::from_secs(30);

/// How one connection, or the attempt to open one, ended.
enum Ended {
    /// `stop` turned.
    Stopped,
    /// Slack closed it cleanly, or it went silent.
    Closed,
    /// It failed, or could not be opened.
    Failed,
}

/// Connects, hands every incoming item to `commands`, and reconnects, until `stop` turns.
pub async fn run(commands: Commands, api_url: String, app_token: String, mut stop: watch::Receiver<bool>) {
    let mut pause = FIRST_PAUSE;
    let mut running = true;
    while running {
        let connecting = tokio::select! {
            connected = slack::Socket::connect(&api_url, &app_token) => Some(connected),
            _ = stop.changed() => None,
        };
        let ended = match connecting {
            None => Ended::Stopped,
            Some(Ok(socket)) => {
                tracing::info!("Socket Mode connected");
                pause = FIRST_PAUSE;
                serve(socket, &commands, &mut stop).await
            }
            Some(Err(report)) => {
                tracing::warn!(error = ?report, "Socket Mode could not connect");
                Ended::Failed
            }
        };
        match ended {
            Ended::Stopped => running = false,
            // Slack closes a connection to hand over a fresh one, so the next is opened at once; the short breath
            // only keeps a server that closes every connection from being dialled in a tight circle.
            Ended::Closed => {
                tokio::select! {
                    () = tokio::time::sleep(CLOSED_PAUSE) => {},
                    _ = stop.changed() => running = false,
                }
            }
            Ended::Failed => {
                tokio::select! {
                    () = tokio::time::sleep(pause) => {},
                    _ = stop.changed() => running = false,
                }
                pause = pause.saturating_mul(2).min(LONGEST_PAUSE);
            }
        }
    }
}

/// Reads one connection until it ends.
async fn serve(mut socket: slack::Socket, commands: &Commands, stop: &mut watch::Receiver<bool>) -> Ended {
    let mut ended = None;
    while ended.is_none() {
        tokio::select! {
            next = socket.next() => match next {
                Ok(Some(incoming)) => {
                    tracing::debug!(?incoming, "received");
                    commands.start(incoming);
                }
                Ok(None) => {
                    tracing::info!("Socket Mode closed; reconnecting");
                    ended = Some(Ended::Closed);
                }
                Err(report) => {
                    tracing::warn!(error = ?report, "Socket Mode failed; reconnecting");
                    ended = Some(Ended::Failed);
                }
            },
            _ = stop.changed() => ended = Some(Ended::Stopped),
        }
    }
    ended.unwrap_or(Ended::Stopped)
}
