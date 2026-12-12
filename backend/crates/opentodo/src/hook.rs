//! The webhook deliveries OpenTodo sends: whether one is OpenTodo's and fresh ([`verify`]), and what it says
//! ([`read`]). Pure: no network and no clock; the caller passes the time.

use aws_lc_rs::hmac;
use erris::prelude::*;
use serde::Deserialize;

/// The prefix of the one signature scheme OpenTodo sends.
const SCHEME: &str = "v1=";
/// The length of an HMAC-SHA256 tag in bytes.
const TAG_LEN: usize = 32;

/// The headers of one delivery, as text exactly as received.
pub struct Signed<'a> {
    pub timestamp: &'a str,
    pub signature: &'a str,
}

/// Why a delivery is not taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// The signature is not OpenTodo's over this timestamp and body with this secret, or is not in the `v1=` shape.
    BadSignature,
    /// Signed by OpenTodo, but its timestamp is too far from now, or not a number of seconds.
    Stale,
}

/// Checks OpenTodo's signature of `body`: `signature` is `v1=` and the lower-case hex of HMAC-SHA256 keyed with the
/// whole `secret` (its `whsec_` prefix included) over `"{timestamp}.{body}"`, compared in constant time.
///
/// `timestamp` is unix seconds; one more than `tolerance_secs` away from `now_secs` in either direction is
/// [`Refusal::Stale`]. The time is checked only after the signature, so a forged request learns nothing from the
/// clock.
pub fn verify(
    secret: &str,
    signed: &Signed<'_>,
    body: &[u8],
    now_secs: i64,
    tolerance_secs: i64,
) -> Result<(), Refusal> {
    let Signed { timestamp, signature } = signed;
    let tag = signature.strip_prefix(SCHEME).and_then(lower_hex);
    let Some(tag) = tag else {
        return std::result::Result::Err(Refusal::BadSignature);
    };
    let mut message = Vec::with_capacity(timestamp.len() + 1 + body.len());
    message.extend_from_slice(timestamp.as_bytes());
    message.push(b'.');
    message.extend_from_slice(body);
    let key = hmac::Key::new(hmac::HMAC_SHA256, secret.as_bytes());
    let checked = hmac::verify(&key, &message, &tag);
    if checked.is_err() {
        return std::result::Result::Err(Refusal::BadSignature);
    }
    let sent = timestamp.parse::<i64>().ok();
    let Some(sent) = sent else {
        return std::result::Result::Err(Refusal::Stale);
    };
    if sent.abs_diff(now_secs) > tolerance_secs.max(0).unsigned_abs() {
        return std::result::Result::Err(Refusal::Stale);
    }
    std::result::Result::Ok(())
}

/// The bytes of `text` written as lower-case hex, two digits a byte; `None` for anything else, upper case included,
/// and for a length other than one HMAC-SHA256 tag.
fn lower_hex(text: &str) -> Option<Vec<u8>> {
    if text.len() != TAG_LEN * 2 {
        return None;
    }
    let (pairs, _) = text.as_bytes().as_chunks::<2>();
    pairs.iter().map(|[high, low]| Some(lower_hex_digit(*high)? << 4 | lower_hex_digit(*low)?)).collect()
}

fn lower_hex_digit(digit: u8) -> Option<u8> {
    match digit {
        b'0'..=b'9' => Some(digit - b'0'),
        b'a'..=b'f' => Some(digit - b'a' + 10),
        _ => None,
    }
}

/// What a delivery says, as far as this service reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Delivery {
    /// Unique per delivery; a retry carries the same id.
    pub id: String,
    pub event: String,
    /// The task a `task.*` event is about; `None` for any other event (`ping`, …).
    pub task_id: Option<String>,
}

/// A delivery's body, of which only these members are read.
#[derive(Deserialize)]
struct DeliveryWire {
    id: String,
    event: String,
    data: Option<DataWire>,
}

#[derive(Deserialize)]
struct DataWire {
    task: Option<TaskRef>,
}

#[derive(Deserialize)]
struct TaskRef {
    id: String,
}

/// Reads a delivery's body (`{"version":1,"id":…,"event":…,"data":{"task":{"id":…}}}`); unknown members are ignored.
/// A body that is not such an object, and a `task.*` event that names no task, are errors.
pub fn read(body: &[u8]) -> erris::Result<Delivery> {
    let wire: DeliveryWire = serde_json::from_slice(body).wrap_report("reading an OpenTodo webhook delivery")?;
    let DeliveryWire { id, event, data } = wire;
    if !event.starts_with("task.") {
        return Ok(Delivery { id, event, task_id: None });
    }
    let task_id = data.and_then(|data| data.task).map(|task| task.id);
    let Some(task_id) = task_id else {
        return Err(erris::report!("OpenTodo webhook delivery {id:?} of event {event:?} names no task"));
    };
    Ok(Delivery { id, event, task_id: Some(task_id) })
}
