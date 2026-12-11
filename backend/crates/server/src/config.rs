//! The one place the environment is read. Every variable is listed in the README's table.

use envstruct::prelude::*;
use erris::prelude::*;
use jiff::civil;
use jiff::tz::TimeZone;

/// No `Debug`: it holds both tokens.
#[derive(EnvStruct)]
pub struct Env {
    pub slack: SlackEnv,
    pub opentodo: OpenTodoEnv,
    /// The IANA zone a Slack due time is written in on a task, and a date-only task due is read in.
    #[env(default = "UTC")]
    pub timezone: String,
    /// The wall time, `HH:MM`, a date-only task due stands for in Slack.
    #[env(default = "09:00")]
    pub default_due_time: String,
    /// Seconds between two passes; fewer than 5 counts as 5.
    #[env(default = 60)]
    pub poll_seconds: u64,
    /// With `true` a pass logs what it would send and sends nothing.
    #[env(default = false)]
    pub dry_run: bool,
    /// Address the health endpoint binds to.
    #[env(default = "0.0.0.0:8080")]
    pub listen: String,
    /// A `tracing` filter directive.
    #[env(default = "info")]
    pub log: String,
}

#[derive(EnvStruct)]
pub struct SlackEnv {
    /// A user token (`xoxp-…`) with `todos:read` and `todos:write`.
    pub token: String,
    #[env(default = "https://slack.com/api")]
    pub api_url: String,
}

#[derive(EnvStruct)]
pub struct OpenTodoEnv {
    /// The server's address, e.g. `https://todo.example.com`.
    pub url: String,
    /// An API token of the account whose to-dos these are.
    pub token: String,
    /// The project new tasks are created in; created when missing.
    #[env(default = "Slack")]
    pub project: String,
    /// The global text field that remembers what Slack last said; created when missing.
    #[env(default = "Slack sync")]
    pub field: String,
}

/// The settings of a pass that are checked once, at boot, so a typo stops the start instead of every pass.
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
}
