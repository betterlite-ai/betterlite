#![cfg(test)]

use std::sync::Arc;

use betterlite_db::stored_cipher::DbCipher;
use betterlite_mcp::oauth_state::SealCipher as _;
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_secrets::secret_codec::{Algorithm, CipherSettings, OsNonces};
use secrecy::SecretString;

use super::StoredSealCipher;

const STATE: &str = r#"{"code_challenge":"abc","original_state":"xyz"}"#;

pub(crate) fn sealing(signing_key: Option<&str>) -> StoredSealCipher {
    StoredSealCipher {
        cipher: Arc::new(DbCipher {
            settings: CipherSettings {
                signing_key: signing_key.map(SecretString::from),
                algorithm: Algorithm::XSalsa20Poly1305,
            },
            nonces: OsNonces,
            diagnostics: TracingDiagnostics,
        }),
    }
}

#[test]
fn seal_cipher_round_trips_a_value() {
    let cipher = sealing(Some("salt"));
    let sealed = cipher.encrypt(STATE);
    assert!(!sealed.is_empty());
    assert!(!sealed.contains("original_state"));
    assert_eq!(
        cipher.decrypt(&sealed, "oauth_state").as_deref(),
        Some(STATE)
    );
}

#[test]
fn seal_cipher_returns_none_for_a_tampered_value() {
    let cipher = sealing(Some("salt"));
    let mut bytes = cipher.encrypt(STATE).into_bytes();
    bytes[10] = if bytes[10] == b'A' { b'B' } else { b'A' };
    let tampered = String::from_utf8(bytes).unwrap();
    assert_eq!(cipher.decrypt(&tampered, "oauth_state"), None);
}

#[test]
fn seal_cipher_returns_none_under_another_salt_key() {
    let sealed = sealing(Some("salt")).encrypt(STATE);
    assert_eq!(sealing(Some("other")).decrypt(&sealed, "oauth_state"), None);
}

#[test]
fn seal_cipher_without_a_salt_key_seals_nothing_it_can_open() {
    let cipher = sealing(None);
    let sealed = cipher.encrypt(STATE);
    assert_eq!(sealed, "");
    assert_eq!(cipher.decrypt(&sealed, "oauth_state"), None);
    let foreign = sealing(Some("salt")).encrypt(STATE);
    assert_eq!(cipher.decrypt(&foreign, "oauth_state"), None);
}
