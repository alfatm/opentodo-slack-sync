//! Unit tests for the webhook deliveries: the signature against OpenTodo's own test vector, the clock, the body.

use crate::hook::{Delivery, Refusal, Signed, read, verify};
use aws_lc_rs::hmac;
use erris::be;
use erris::prelude::*;
use std::fmt::Write as _;

const SECRET: &str = "whsec_opentodo-test-vector-secret-do-not-use";
const TIMESTAMP: &str = "1760060001";
const NOW: i64 = 1_760_060_001;
const BODY: &str = concat!(
    r#"{"version":1,"id":"7d3c1f0e-0000-4000-8000-000000000001","event":"ping","time":1760060001000,"#,
    r#""webhook_id":"0b9a2e4c-0000-4000-8000-000000000002","source":"server","data":{},"changes":{}}"#,
);
const SIGNATURE: &str = "v1=a049099332920d6f2b44a294b46fc5260f87dfc36294f77069b5ab0058589b98";
const TOLERANCE: i64 = 300;

/// `verify` of `body` under `timestamp` and `signature`, with the vector's secret, at `now`.
fn check(timestamp: &str, signature: &str, body: &str, now: i64) -> Result<(), Refusal> {
    verify(SECRET, &Signed { timestamp, signature }, body.as_bytes(), now, TOLERANCE)
}

/// OpenTodo's signature of `body` at `timestamp` with `secret`, written as the header carries it.
fn sign(secret: &str, timestamp: &str, body: &str) -> erris::Result<String> {
    let key = hmac::Key::new(hmac::HMAC_SHA256, secret.as_bytes());
    let tag = hmac::sign(&key, format!("{timestamp}.{body}").as_bytes());
    let mut signature = "v1=".to_owned();
    for byte in tag.as_ref() {
        write!(signature, "{byte:02x}").track()?;
    }
    Ok(signature)
}

/// OpenTodo's reference vector passes, and the test's own signer reproduces it. Mutations: the key without its
/// `whsec_` prefix (or base64-decoded); the message without the `.` or with the timestamp after the body; upper-case
/// hex expected; the `v1=` prefix not stripped.
#[test]
fn the_reference_vector_passes() -> erris::Result<()> {
    be::eq!(sign(SECRET, TIMESTAMP, BODY)?, SIGNATURE)?;
    be::eq!(check(TIMESTAMP, SIGNATURE, BODY, NOW), std::result::Result::Ok(()))?;
    Ok(())
}

/// A changed body, a changed timestamp, a wrong secret, a signature without `v1=`, in upper case, not hex, or cut
/// short are `BadSignature`. Mutations: the body or the timestamp left out of the signed message; any signature taken
/// (the check skipped); the hex read case-insensitively; a missing prefix tolerated; a short tag compared as a prefix.
#[test]
fn a_signature_that_does_not_match_is_bad() -> erris::Result<()> {
    let bad = std::result::Result::Err(Refusal::BadSignature);
    let changed_body = BODY.replace("ping", "pong");
    be::eq!(check(TIMESTAMP, SIGNATURE, &changed_body, NOW), bad)?;
    be::eq!(check("1760060002", SIGNATURE, BODY, NOW), bad)?;
    let foreign = sign("whsec_another-secret", TIMESTAMP, BODY)?;
    be::eq!(check(TIMESTAMP, &foreign, BODY, NOW), bad)?;
    let bare = be::some!(SIGNATURE.strip_prefix("v1="))?;
    be::eq!(check(TIMESTAMP, bare, BODY, NOW), bad)?;
    be::eq!(check(TIMESTAMP, &format!("v0={bare}"), BODY, NOW), bad)?;
    let upper = format!("v1={}", bare.to_uppercase());
    be::eq!(check(TIMESTAMP, &upper, BODY, NOW), bad)?;
    let not_hex = SIGNATURE.replace('a', "g");
    be::eq!(check(TIMESTAMP, &not_hex, BODY, NOW), bad)?;
    let short = be::some!(SIGNATURE.get(..SIGNATURE.len() - 2))?;
    be::eq!(check(TIMESTAMP, short, BODY, NOW), bad)?;
    be::eq!(check(TIMESTAMP, "", BODY, NOW), bad)?;
    Ok(())
}

/// A correct signature 301 s old or 301 s ahead with a tolerance of 300 is `Stale`; 300 s either way passes; a
/// signed timestamp that is not a number is `Stale`. Mutations: the tolerance compared with `>=`; only the past
/// checked (a timestamp from the future then passes); the clock not checked at all.
#[test]
fn a_correct_signature_too_far_from_now_is_stale() -> erris::Result<()> {
    let stale = std::result::Result::Err(Refusal::Stale);
    for (offset, want) in
        [(-301, stale), (301, stale), (-300, std::result::Result::Ok(())), (300, std::result::Result::Ok(()))]
    {
        let timestamp = (NOW + offset).to_string();
        let signature = sign(SECRET, &timestamp, BODY)?;
        be::eq!(check(&timestamp, &signature, BODY, NOW), want, "offset {offset}")?;
    }
    let signature = sign(SECRET, "soon", BODY)?;
    be::eq!(check("soon", &signature, BODY, NOW), stale)?;
    Ok(())
}

/// A forged signature with a stale timestamp is `BadSignature`, not `Stale`: the signature is checked first.
/// Mutation: the clock checked before the signature.
#[test]
fn a_forgery_learns_nothing_from_the_clock() -> erris::Result<()> {
    let timestamp = (NOW - 3600).to_string();
    let forged = sign("whsec_guess", &timestamp, BODY)?;
    be::eq!(check(&timestamp, &forged, BODY, NOW), std::result::Result::Err(Refusal::BadSignature))?;
    Ok(())
}

/// A `task.*` event gives its task id, unknown members passed by; `ping` gives `None` whatever its `data`; a body that
/// is not a JSON object, one without `id` or `event`, and a task event without a task are errors. Mutations: the task
/// id read for every event (or for none); `id` or `event` read from the wrong key; unknown members refused; a task
/// event without a task read as `None` (it would be dropped unnoticed).
#[test]
fn read_takes_the_id_the_event_and_the_task_of_a_task_event() -> erris::Result<()> {
    let updated = r#"{"version":1,"id":"d1","event":"task.updated","time":1,"webhook_id":"w1","source":"api",
        "data":{"task":{"id":"t1","title":"x","created_at":1}},"changes":{"title":{"from":"a","to":"x"}}}"#;
    let want = Delivery { id: "d1".into(), event: "task.updated".into(), task_id: Some("t1".into()) };
    be::eq!(read(updated.as_bytes())?, want)?;

    let ping = Delivery { id: "7d3c1f0e-0000-4000-8000-000000000001".into(), event: "ping".into(), task_id: None };
    be::eq!(read(BODY.as_bytes())?, ping)?;
    let ping_with_task = r#"{"version":1,"id":"d2","event":"ping","data":{"task":{"id":"t1"}}}"#;
    be::eq!(read(ping_with_task.as_bytes())?.task_id, None)?;

    let broken = [
        "",
        "null",
        "[]",
        "\"task.updated\"",
        "{\"version\":1,\"id\":\"d3\"",
        r#"{"version":1,"event":"ping","data":{}}"#,
        r#"{"version":1,"id":"d4","data":{}}"#,
        r#"{"version":1,"id":"d5","event":"task.deleted","data":{}}"#,
    ];
    for body in broken {
        let read = read(body.as_bytes());
        be::sure!(read.is_err(), "{body} was read")?;
    }
    Ok(())
}
