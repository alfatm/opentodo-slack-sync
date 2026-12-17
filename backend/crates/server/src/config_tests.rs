//! Tests of the settings read from a fixed set of variables.

use crate::config::{Env, Nightly};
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

/// `NIGHTLY_SYNC` is `show` and `NIGHTLY_TIME` `03:00` when unset; `on` sends, `show` only shows, `off` is none. A
/// word other than those three, and a time that is not `HH:MM`, stop the start with an error naming the variable
/// and the value, the time also when the sync is off. Mutations: the default `on`, a wrong word read as `off`, the
/// time not checked when off.
#[test]
fn the_nightly_sync_is_read_and_checked() -> erris::Result<()> {
    let three = jiff::civil::time(3, 0, 0, 0);
    be::eq!(env(&[])?.nightly()?, Some(Nightly { time: three, show: true }))?;
    be::eq!(env(&[("NIGHTLY_SYNC", "show")])?.nightly()?, Some(Nightly { time: three, show: true }))?;
    let on = env(&[("NIGHTLY_SYNC", "on"), ("NIGHTLY_TIME", "23:45")])?.nightly()?;
    be::eq!(on, Some(Nightly { time: jiff::civil::time(23, 45, 0, 0), show: false }))?;
    be::none!(env(&[("NIGHTLY_SYNC", "off")])?.nightly()?)?;

    let word = env(&[("NIGHTLY_SYNC", "yes")])?.nightly();
    let word = be::err!(word)?.to_string();
    be::sure!(word.contains("NIGHTLY_SYNC") && word.contains("yes"), "{word}")?;
    for sync in ["on", "show", "off"] {
        let time = env(&[("NIGHTLY_SYNC", sync), ("NIGHTLY_TIME", "3am")])?.nightly();
        let time = be::err!(time)?.to_string();
        be::sure!(time.contains("NIGHTLY_TIME") && time.contains("3am"), "{sync}: {time}")?;
    }
    Ok(())
}
