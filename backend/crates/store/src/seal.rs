//! Sealing of the tokens the store keeps: AES-256-GCM under the service's key.

use aws_lc_rs::aead::{AES_256_GCM, Aad, NONCE_LEN, Nonce, RandomizedNonceKey};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use erris::prelude::*;

/// Bytes of the service's key.
const KEY_LEN: usize = 32;

/// The service's key. A sealed value is `nonce || ciphertext and tag`, with a fresh random nonce each time, so two
/// seals of one token differ and a reader of the table cannot tell which rows share a token.
pub(crate) struct Sealer {
    key: RandomizedNonceKey,
}

impl Sealer {
    /// `key_base64` is 32 random bytes in standard base64. The error names `ENCRYPTION_KEY`, never the value, nor
    /// the decoder's complaint, which quotes the offending character.
    pub(crate) fn from_base64(key_base64: &str) -> erris::Result<Self> {
        let bytes = STANDARD
            .decode(key_base64)
            .ok()
            .ok_or_report("ENCRYPTION_KEY is not standard base64 (32 random bytes are expected)")?;
        if bytes.len() != KEY_LEN {
            return Err(erris::report!("ENCRYPTION_KEY holds {} bytes; 32 random bytes are expected", bytes.len()));
        }
        let key = RandomizedNonceKey::new(&AES_256_GCM, &bytes).wrap_report("ENCRYPTION_KEY cannot be used")?;
        Ok(Self { key })
    }

    /// Seals `plain` bound to `aad`: the value opens only under the same associated data.
    pub(crate) fn seal(&self, aad: &[u8], plain: &str) -> erris::Result<Vec<u8>> {
        let mut in_out = plain.as_bytes().to_vec();
        let nonce = self.key.seal_in_place_append_tag(Aad::from(aad), &mut in_out).wrap_report("sealing a token")?;
        let mut sealed = Vec::with_capacity(NONCE_LEN + in_out.len());
        sealed.extend_from_slice(nonce.as_ref());
        sealed.extend_from_slice(&in_out);
        Ok(sealed)
    }

    /// Opens a value sealed under `aad`. A value too short to hold a nonce, sealed under other associated data or
    /// another key, or altered by a single bit, is an error; the error carries none of its bytes.
    pub(crate) fn open(&self, aad: &[u8], sealed: &[u8]) -> erris::Result<String> {
        let (nonce, ciphertext) =
            sealed.split_at_checked(NONCE_LEN).ok_or_report("the sealed value is shorter than its nonce")?;
        let nonce = Nonce::try_assume_unique_for_key(nonce).wrap_report("reading the nonce of a sealed value")?;
        let mut in_out = ciphertext.to_vec();
        let plain = self
            .key
            .open_in_place(nonce, Aad::from(aad), &mut in_out)
            .wrap_report("the sealed value does not open under ENCRYPTION_KEY for this place")?;
        String::from_utf8(plain.to_vec()).ok().ok_or_report("the opened value is not UTF-8")
    }
}

/// The associated data of a value sealed into `column` (`table.column`) of the row owned by `owner`: a ciphertext
/// copied to another column or row does not open there.
pub(crate) fn aad(column: &str, owner: &str) -> Vec<u8> {
    format!("{column}:{owner}").into_bytes()
}
