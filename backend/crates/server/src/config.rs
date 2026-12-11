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
    /// fewer than 10 counts as 10.
    #[env(default = 60)]
    pub poll_seconds: u64,
}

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
