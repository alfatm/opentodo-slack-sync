//! The invitation loop: people with an OpenTodo account and no connection get one Slack message from the bot with a
//! link to the connect page.
//!
//! - A person is handled once: invited, or remembered as unknown to Slack. A connected person, a disabled
//!   connection included, is never invited.
//! - Slack refusing the lookup or the message (`ok: false`, any code) handles the person too, with a warning naming
//!   the code: asked the same way, Slack answers the same, and 20 such people would otherwise hold the round's every
//!   place forever. Only a failure that may pass (no answer, an HTTP 5xx, a rate limit) records nothing, so they are
//!   tried again next round; the others still run.
//! - At most 20 people a round, oldest account first, so a first start does not flood Slack's rate limits.

use crate::web::BASE;
use erris::prelude::*;
use std::sync::Arc;
use std::time::Duration;
use store::Store;
use tokio::sync::watch;
use tokio::time::MissedTickBehavior;

/// People handled in one round at most.
const ROUND_LIMIT: usize = 20;
pub const MESSAGE: &str = "Ваши To-dos из Slack могут появляться задачами в OpenTodo и закрываться с обеих сторон. \
                           Подключение — два нажатия.";
pub const BUTTON: &str = "Подключить";

/// The bot's side of the invitations.
pub struct Inviter {
    app: Arc<slack::App>,
    /// A client under an administrator's token, to list the accounts.
    admin: opentodo::Client,
    /// The connect page people open from the message.
    connect_url: String,
    dry_run: bool,
}

impl Inviter {
    /// `app` must carry the bot token; `origin` is the public origin the connect page is served under.
    pub fn new(
        app: Arc<slack::App>,
        opentodo_url: &str,
        admin_token: &str,
        origin: &str,
        dry_run: bool,
    ) -> erris::Result<Self> {
        let admin = opentodo::Client::new(opentodo_url, admin_token)?;
        Ok(Self { app, admin, connect_url: format!("{origin}{BASE}/connect"), dry_run })
    }

    /// One round. With a dry run it logs whom it would invite and sends and records nothing.
    pub async fn round(&self, store: &Store) {
        let found = self.candidates(store).await;
        let candidates = match found {
            Ok(candidates) => candidates,
            Err(report) => {
                tracing::warn!(error = ?report, "the invitation round could not list whom to invite");
                return;
            }
        };
        for user in &candidates {
            self.invite(store, user).await;
        }
    }

    /// Active accounts neither connected nor handled before, oldest first, at most [`ROUND_LIMIT`].
    async fn candidates(&self, store: &Store) -> erris::Result<Vec<opentodo::User>> {
        let users = self.admin.list_users().await.wrap_report("listing the OpenTodo accounts")?;
        let connected = store.connected_opentodo_users().await?;
        let invited = store.invited_opentodo_users().await?;
        Ok(users
            .into_iter()
            .filter(|user| user.active && !connected.contains(&user.id) && !invited.contains(&user.id))
            .take(ROUND_LIMIT)
            .collect())
    }

    async fn invite(&self, store: &Store, user: &opentodo::User) {
        let opentodo_user = &user.id;
        let looked_up = self.app.user_by_email(&user.email).await;
        let slack_user = match looked_up {
            Ok(slack_user) => slack_user,
            Err(report) => {
                let refused = slack::refused(&report).filter(|code| about_the_person(code));
                match refused {
                    Some(code) => self.record_refused(store, opentodo_user, None, &code, &report).await,
                    None => {
                        tracing::warn!(
                            %opentodo_user,
                            error = ?report,
                            "finding an account in Slack failed; trying again",
                        );
                    }
                }
                return;
            }
        };
        if self.dry_run {
            match &slack_user {
                Some(slack_user) => tracing::info!(%opentodo_user, %slack_user, "dry run: would invite"),
                None => tracing::info!(%opentodo_user, "dry run: Slack knows nobody by this account's email"),
            }
            return;
        }
        let Some(slack_user) = slack_user else {
            let recorded = store.record_invite(opentodo_user, None).await;
            match recorded {
                Ok(()) => tracing::info!(%opentodo_user, "Slack knows nobody by this account's email; not asked again"),
                Err(report) => {
                    tracing::warn!(%opentodo_user, error = ?report, "recording an account unknown to Slack failed")
                }
            }
            return;
        };
        let sent = self.app.send_invite(&slack_user, MESSAGE, BUTTON, &self.connect_url).await;
        if let Err(report) = sent {
            let refused = slack::refused(&report).filter(|code| about_the_person(code));
            match refused {
                Some(code) => self.record_refused(store, opentodo_user, Some(&slack_user), &code, &report).await,
                None => {
                    tracing::warn!(
                        %opentodo_user,
                        %slack_user,
                        error = ?report,
                        "sending an invitation failed; trying again",
                    );
                }
            }
            return;
        }
        let recorded = store.record_invite(opentodo_user, Some(&slack_user)).await;
        match recorded {
            Ok(()) => tracing::info!(%opentodo_user, %slack_user, "invited"),
            Err(report) => {
                tracing::warn!(
                    %opentodo_user,
                    %slack_user,
                    error = ?report,
                    "invited, but the invitation could not be recorded: it may be sent again",
                );
            }
        }
    }

    /// Slack refused the lookup or the message with `code`: the person is handled, so the round's places go to
    /// others. A dry run records nothing.
    async fn record_refused(
        &self,
        store: &Store,
        opentodo_user: &str,
        slack_user: Option<&str>,
        code: &str,
        report: &erris::Report,
    ) {
        if self.dry_run {
            tracing::info!(%opentodo_user, ?slack_user, code, "dry run: Slack refused; would not ask again");
            return;
        }
        let recorded = store.record_invite(opentodo_user, slack_user).await;
        match recorded {
            Ok(()) => {
                tracing::warn!(
                    %opentodo_user,
                    ?slack_user,
                    code,
                    error = ?report,
                    "Slack refused the invitation; not asked again",
                );
            }
            Err(failure) => {
                tracing::warn!(
                    %opentodo_user,
                    ?slack_user,
                    code,
                    error = ?report,
                    recording = ?failure,
                    "Slack refused the invitation, and that could not be recorded; trying again",
                );
            }
        }
    }
}

/// Rounds every `period` until `stop` turns, the first at once.
pub async fn run(inviter: Inviter, store: Store, period: Duration, mut stop: watch::Receiver<bool>) {
    let mut ticker = tokio::time::interval(period);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut running = true;
    while running {
        tokio::select! {
            _ = ticker.tick() => inviter.round(&store).await,
            _ = stop.changed() => running = false,
        }
    }
}

/// Whether Slack's refusal is about this one person. A refusal of the bot itself (its token revoked, a scope
/// missing) would otherwise mark everybody as handled, twenty a round, and nobody would ever be invited.
fn about_the_person(code: &str) -> bool {
    !matches!(
        code,
        "invalid_auth" | "not_authed" | "token_revoked" | "token_expired" | "account_inactive" | "missing_scope"
    )
}
