//! The one place the environment is read. Every variable is listed in the README's table.

use envstruct::prelude::*;
use erris::prelude::*;
use jiff::civil;
use jiff::tz::TimeZone;

/// No `Debug`: it holds the database address, the sealing key, the Slack app's secret and the tokens.
#[derive(EnvStruct)]
pub struct Env {
    /// PostgreSQL, where the connections are kept.
    pub database_url: String,
    /// 32 random bytes in standard base64: the key the tokens are sealed with in the database.
    pub encryption_key: String,
    /// The origin people open, e.g. `https://todo.example.com`: the connect page is served under it, and a request
    /// that finishes a connection must come from it.
    pub public_url: String,
    pub slack: SlackEnv,
    pub opentodo: OpenTodoEnv,
    pub hooks: HooksEnv,
    pub nightly: NightlyEnv,
    /// The IANA zone a Slack due time is written in on a task, and a date-only task due is read in.
    #[env(default = "UTC")]
    pub timezone: String,
    /// The wall time, `HH:MM`, a date-only task due stands for in Slack.
    #[env(default = "09:00")]
    pub default_due_time: String,
    /// The shortest time, in seconds, between the starts of two full passes of one person: a full pass lists the
    /// person's Slack to-dos, and Slack counts that listing against the whole app.
    #[env(default = 30)]
    pub sync_cooldown_seconds: u64,
    /// Seconds between two invitation rounds; fewer than 60 counts as 60.
    #[env(default = 300)]
    pub invite_seconds: u64,
    /// With `true` a pass, the OpenTodo watch and the commands log what they would send or create and send and create
    /// nothing (the person is still answered, told it was a dry run), and an invitation round sends and records
    /// nothing.
    #[env(default = false)]
    pub dry_run: bool,
    /// Address the HTTP server binds to.
    #[env(default = "0.0.0.0:8080")]
    pub listen: String,
    /// A `tracing` filter directive.
    #[env(default = "info")]
    pub log: String,
}

#[derive(EnvStruct)]
pub struct SlackEnv {
    /// The Slack app's client id and secret, for the OAuth exchange.
    pub client_id: String,
    pub client_secret: String,
    /// The app's bot token (`xoxb-…`): the direct message that answers the global shortcut, and, with
    /// `OPENTODO_ADMIN_TOKEN`, the invitations.
    pub bot_token: Option<String>,
    /// The app-level token (`xapp-…`) Socket Mode connects with: what people do with the app arrives over it.
    pub app_token: String,
    #[env(default = "https://slack.com/api")]
    pub api_url: String,
    #[env(default = "https://slack.com/oauth/v2/authorize")]
    pub authorize_url: String,
}

#[derive(EnvStruct)]
pub struct OpenTodoEnv {
    /// The address this service reaches OpenTodo at, e.g. `http://opentodo:8080`; may differ from `PUBLIC_URL`.
    pub url: String,
    /// A token of an OpenTodo administrator: the invitation round lists the accounts with it.
    pub admin_token: Option<String>,
    /// Seconds between two rounds of the OpenTodo watch, which carries what people do to their tasks over to Slack;
    /// unset, [`Env::poll_seconds`] picks it.
    pub poll_seconds: Option<u64>,
    /// With `true` the service turns on each connected person's own "Let AI apps and agents change my tasks", once
    /// per connection: when they connect, and at start for those connected before. A person who switches it off
    /// afterwards keeps it off until they connect again.
    #[env(default = false)]
    pub allow_agent_changes: bool,
}

#[derive(EnvStruct)]
pub struct HooksEnv {
    /// The address OpenTodo delivers each person's webhook to, e.g.
    /// `https://todo.example.com/api/slack-sync/hooks/opentodo`; unset or empty, no webhooks.
    pub url: Option<String>,
    /// Address the listener of the webhook deliveries binds to; it serves the path of `HOOKS_URL` and nothing else.
    #[env(default = "0.0.0.0:8081")]
    pub listen: String,
}

#[derive(EnvStruct)]
pub struct NightlyEnv {
    /// `on`: once a night every connected person gets a full pass, paced inside Slack's limit, a snapshot of their
    /// to-dos kept first; `show`: the same, logging what it would send and sending nothing; `off`: none.
    #[env(default = "show")]
    pub sync: String,
    /// The wall time, `HH:MM` in `TIMEZONE`, the nightly sync starts at.
    #[env(default = "03:00")]
    pub time: String,
}

/// The nightly sync as the environment asks for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Nightly {
    pub time: civil::Time,
    /// Only show what a pass would send.
    pub show: bool,
}

/// The watch's period when OpenTodo's webhooks carry the changes and it is only the safety net.
const POLL_SECONDS_WITH_HOOKS: u64 = 900;
/// The watch's period when it alone carries the changes.
const POLL_SECONDS_WITHOUT_HOOKS: u64 = 60;
/// The shortest period of the watch.
const MIN_POLL_SECONDS: u64 = 10;

/// The settings of a pass that are checked once, at boot, so a typo stops the start instead of every pass.
#[derive(Clone)]
pub struct Zone {
    pub tz: TimeZone,
    pub name: String,
    pub default_time: civil::Time,
}

impl Env {
    pub fn read() -> erris::Result<Self> {
        Self::new().wrap_report("reading the configuration from the environment")
    }

    pub fn zone(&self) -> erris::Result<Zone> {
        let tz =
            TimeZone::get(&self.timezone).wrap_report(format_args!("TIMEZONE {:?} is not a zone", self.timezone))?;
        let default_time = civil::Time::strptime("%H:%M", &self.default_due_time)
            .wrap_report(format_args!("DEFAULT_DUE_TIME {:?} is not HH:MM", self.default_due_time))?;
        // The zone's own spelling: jiff reads `europe/berlin`, OpenTodo may not.
        let name = tz.iana_name().unwrap_or(&self.timezone).to_owned();
        Ok(Zone { tz, name, default_time })
    }

    /// The nightly sync as the environment asks for it; `None` when it is off. Checked at boot, so a typo stops the
    /// start rather than a night: `NIGHTLY_TIME` is checked even when the sync is off.
    ///
    /// # Errors
    /// `NIGHTLY_TIME` is not `HH:MM`, or `NIGHTLY_SYNC` is none of `on`, `show` and `off`; the error names the
    /// variable and its value.
    pub fn nightly(&self) -> erris::Result<Option<Nightly>> {
        let NightlyEnv { sync, time } = &self.nightly;
        let time =
            civil::Time::strptime("%H:%M", time).wrap_report(format_args!("NIGHTLY_TIME {time:?} is not HH:MM"))?;
        match sync.as_str() {
            "on" => Ok(Some(Nightly { time, show: false })),
            "show" => Ok(Some(Nightly { time, show: true })),
            "off" => Ok(None),
            other => Err(erris::report!("NIGHTLY_SYNC {other:?} is none of on, show and off")),
        }
    }

    /// `HOOKS_URL` when it is set and not empty: OpenTodo's webhooks are kept and received only then.
    pub fn hooks_url(&self) -> Option<&str> {
        self.hooks.url.as_deref().filter(|url| !url.is_empty())
    }

    /// Seconds between two rounds of the watch: `OPENTODO_POLL_SECONDS`, at least 10; unset, 900 with webhooks (the
    /// watch is then only the safety net) and 60 without.
    pub fn poll_seconds(&self) -> u64 {
        let fallback = if self.hooks_url().is_some() { POLL_SECONDS_WITH_HOOKS } else { POLL_SECONDS_WITHOUT_HOOKS };
        self.opentodo.poll_seconds.unwrap_or(fallback).max(MIN_POLL_SECONDS)
    }

    /// The bot token when it is set and not empty.
    pub fn bot_token(&self) -> Option<&str> {
        self.slack.bot_token.as_deref().filter(|token| !token.is_empty())
    }

    /// The bot token and the admin token when both are set and not empty: the invitations run only then.
    pub fn invitation_tokens(&self) -> Option<(&str, &str)> {
        let bot = self.bot_token()?;
        let admin = self.opentodo.admin_token.as_deref().filter(|token| !token.is_empty())?;
        Some((bot, admin))
    }
}
