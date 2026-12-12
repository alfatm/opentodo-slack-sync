//! Tests of the settings read from a fixed set of variables.

use crate::config::Env;
use envstruct::prelude::*;
use erris::be;
use erris::prelude::*;

/// The variables without which no configuration is read, plus `extra`.
fn env(extra: &[(&str, &str)]) -> erris::Result<Env> {
    let required = [
        ("DATABASE_URL", "postgres://x"),
        ("ENCRYPTION_KEY", "key"),
        ("PUBLIC_URL", "https://todo.example.com"),
        ("SLACK_CLIENT_ID", "cid"),
        ("SLACK_CLIENT_SECRET", "secret"),
        ("SLACK_APP_TOKEN", "xapp"),
        ("OPENTODO_URL", "http://opentodo"),
    ];
    Ok(Env::from_vars(required.into_iter().chain(extra.iter().copied()))?)
}

/// The watch looks every 60 s without `HOOKS_URL` and every 900 s with it, an explicit `OPENTODO_POLL_SECONDS` wins
/// either way and is at least 10, an empty `HOOKS_URL` is none, and the hooks listener defaults to port 8081.
/// Mutations: one default for both, the default winning over an explicit value, an empty address read as set, the
/// floor dropped.
#[test]
fn the_poll_period_follows_the_webhooks() -> erris::Result<()> {
    let hooks = ("HOOKS_URL", "https://todo.example.com/api/slack-sync/hooks/opentodo");
    be::eq!(env(&[])?.poll_seconds(), 60)?;
    be::eq!(env(&[("HOOKS_URL", "")])?.poll_seconds(), 60)?;
    be::none!(env(&[("HOOKS_URL", "")])?.hooks_url())?;
    be::eq!(env(&[hooks])?.poll_seconds(), 900)?;
    be::eq!(env(&[hooks, ("OPENTODO_POLL_SECONDS", "120")])?.poll_seconds(), 120)?;
    be::eq!(env(&[("OPENTODO_POLL_SECONDS", "120")])?.poll_seconds(), 120)?;
    be::eq!(env(&[("OPENTODO_POLL_SECONDS", "3")])?.poll_seconds(), 10)?;
    be::eq!(env(&[])?.hooks.listen, "0.0.0.0:8081")?;
    Ok(())
}

/// AI assistants are let change people's tasks only when `OPENTODO_ALLOW_AGENT_CHANGES` says so. Mutations: the
/// default `true`; the setting read under another name.
#[test]
fn agent_changes_are_off_unless_asked() -> erris::Result<()> {
    be::sure!(!env(&[])?.opentodo.allow_agent_changes, "on by default")?;
    be::sure!(env(&[("OPENTODO_ALLOW_AGENT_CHANGES", "true")])?.opentodo.allow_agent_changes, "not read")?;
    Ok(())
}
