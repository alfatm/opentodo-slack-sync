//! The Socket Mode loop: what people do with the app arrives over one connection to Slack and goes to
//! [`Commands`], each item on its own task, so a slow full pass never holds up the connection.
//!
//! A connection Slack closed, as it does from time to time, or one that went silent is opened again at once. One
//! that failed, or that could not be opened, is opened again after a pause: 1 s, doubling to 30 s, back to 1 s once
//! a connection opens.

use crate::commands::Commands;
use crate::metrics::Metrics;
use erris::prelude::*;
use slack::Incoming;
use std::collections::BTreeMap;
use std::sync::Arc;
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

/// Connects, hands every incoming item to `commands`, and reconnects, until `stop` turns. Whether a connection is
/// open goes to `metrics`.
pub async fn run(
    commands: Commands,
    api_url: String,
    app_token: String,
    mut stop: watch::Receiver<bool>,
    metrics: Arc<Metrics>,
) {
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
                metrics.socket_connected(true);
                pause = FIRST_PAUSE;
                let ended = serve(socket, &commands, &mut stop).await;
                metrics.socket_connected(false);
                ended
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
        let next = tokio::select! {
            next = socket.next() => Some(next),
            _ = stop.changed() => None,
        };
        ended = match next {
            None => Some(Ended::Stopped),
            Some(Ok(Some(incoming))) => {
                tracing::debug!(?incoming, "received");
                let handed = dispatch(incoming, commands, &mut socket).await;
                match handed {
                    Ok(()) => None,
                    Err(report) => {
                        tracing::warn!(error = ?report, "Socket Mode failed; reconnecting");
                        Some(Ended::Failed)
                    }
                }
            }
            Some(Ok(None)) => {
                tracing::info!("Socket Mode closed; reconnecting");
                Some(Ended::Closed)
            }
            Some(Err(report)) => {
                tracing::warn!(error = ?report, "Socket Mode failed; reconnecting");
                Some(Ended::Failed)
            }
        };
    }
    ended.unwrap_or(Ended::Stopped)
}

/// What answers a submitted window: the Socket Mode connection, or a stand-in in tests.
pub(crate) trait AnswerView {
    /// Acknowledges the envelope `envelope_id` with `errors` by input `block_id`; an error is the connection failing.
    async fn answer_view(&mut self, envelope_id: &str, errors: &BTreeMap<String, String>) -> erris::Result<()>;
}

impl AnswerView for slack::Socket {
    async fn answer_view(&mut self, envelope_id: &str, errors: &BTreeMap<String, String>) -> erris::Result<()> {
        slack::Socket::answer_view(self, envelope_id, errors).await
    }
}

/// Hands `incoming` to `commands` on a task of its own. A submitted window is first answered through `socket`, within
/// Slack's three seconds, with [`Commands::view_errors`]; one answered with errors stores nothing and goes no further.
/// An error is the answer failing to go out, and the item is then dropped: Slack shows the person the window failed.
pub(crate) async fn dispatch(
    incoming: Incoming,
    commands: &Commands,
    socket: &mut impl AnswerView,
) -> erris::Result<()> {
    if let Incoming::ViewSubmitted { callback_id, values, envelope_id, .. } = &incoming {
        let errors = Commands::view_errors(callback_id, values);
        socket.answer_view(envelope_id, &errors).await?;
        if !errors.is_empty() {
            return Ok(());
        }
    }
    commands.start(incoming);
    Ok(())
}
