//! Tests of the sealing of tokens and of the key's refusal; none needs a database.

use crate::Store;
use crate::seal::{Sealer, aad};
use aws_lc_rs::rand;
use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE};
use erris::be;
use erris::prelude::*;

const TOKEN: &str = "xoxp-1-secret-test-token";

/// A fresh service key in standard base64, `len` random bytes long.
fn key_of(len: usize) -> erris::Result<String> {
    let mut bytes = vec![0_u8; len];
    rand::fill(&mut bytes)?;
    Ok(STANDARD.encode(bytes))
}

/// A sealed token opens back to itself under the same associated data. Mutations: the nonce or the tag left out of
/// the stored value, the ciphertext opened at the wrong offset.
#[test]
fn a_sealed_token_opens_to_itself() -> erris::Result<()> {
    let sealer = Sealer::from_base64(&key_of(32)?)?;
    let owner = aad("connection.slack_token", "U1");
    let sealed = sealer.seal(&owner, TOKEN)?;
    be::eq!(sealer.open(&owner, &sealed)?, TOKEN)?;
    be::eq!(sealer.open(&owner, &sealer.seal(&owner, "")?)?, "")?;
    Ok(())
}

/// A ciphertext does not open under another column, another row owner or another key, nor with any single byte
/// flipped (nonce, ciphertext or tag); a value shorter than a nonce is an error, not a panic. Mutations: the
/// associated data ignored (`Aad::empty()`), the owner or the column left out of it, the nonce not read from the
/// stored value.
#[test]
fn a_ciphertext_opens_nowhere_else_and_not_when_altered() -> erris::Result<()> {
    let sealer = Sealer::from_base64(&key_of(32)?)?;
    let owner = aad("connection.slack_token", "U1");
    let sealed = sealer.seal(&owner, TOKEN)?;
    let _refused = be::err!(sealer.open(&aad("connection.slack_token", "U2"), &sealed))?;
    let _refused = be::err!(sealer.open(&aad("connection.opentodo_token", "U1"), &sealed))?;
    let _refused = be::err!(Sealer::from_base64(&key_of(32)?)?.open(&owner, &sealed))?;
    for at in 0..sealed.len() {
        let mut altered = sealed.clone();
        let byte = altered.get_mut(at).ok_or_report("a byte inside the sealed value")?;
        *byte ^= 0x01;
        let _refused = be::err!(sealer.open(&owner, &altered), "flipping byte {at} still opened")?;
    }
    let _refused = be::err!(sealer.open(&owner, &[0_u8; 5]))?;
    Ok(())
}

/// Two seals of one token differ, so the table does not show which rows share a token. Mutation: a fixed or reused
/// nonce.
#[test]
fn two_seals_of_one_token_differ() -> erris::Result<()> {
    let sealer = Sealer::from_base64(&key_of(32)?)?;
    let owner = aad("connection.slack_token", "U1");
    be::ne!(sealer.seal(&owner, TOKEN)?, sealer.seal(&owner, TOKEN)?)?;
    Ok(())
}

/// A key that is not standard base64 or not 32 bytes is refused before the database is reached, and the error
/// names `ENCRYPTION_KEY` but carries neither the key nor the decoder's complaint. Mutations: the length check
/// dropped, the URL-safe alphabet or surrounding whitespace accepted, the value or the decoder's error formatted
/// into the message.
#[tokio::test]
async fn a_malformed_key_is_refused_without_showing_it() -> erris::Result<()> {
    let keys = [
        "not-base64-secret-key-material!!".to_owned(),
        // 32 bytes in the URL-safe alphabet: `-` and `_` where standard base64 has `+` and `/`.
        URL_SAFE.encode([0xfb_u8; 32]),
        format!("{}\n", key_of(32)?),
        key_of(16)?,
        key_of(31)?,
        key_of(33)?,
        String::new(),
    ];
    for key in &keys {
        // An unreachable database: only the key's check can answer first.
        let refused =
            be::err!(Store::connect("postgres://nobody@127.0.0.1:1/none", key).await, "a malformed key was taken")?;
        for text in [refused.to_string(), format!("{refused:?}")] {
            be::contains!(text, "ENCRYPTION_KEY")?;
            let shown = key.trim();
            if !shown.is_empty() {
                be::sure!(!text.contains(shown), "the error shows the key: {text}")?;
            }
            be::sure!(!text.contains("Invalid"), "the error carries the decoder's complaint: {text}")?;
        }
    }
    Ok(())
}
