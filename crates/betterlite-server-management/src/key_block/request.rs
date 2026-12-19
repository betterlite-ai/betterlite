use betterlite_models::key_digest::is_valid_sha256_hash;
use secrecy::SecretString;
use serde::Deserialize;

// _types.py BlockKeyRequest: the single required key, and FastAPI ignores any extra field
#[derive(Debug, Clone, Deserialize)]
pub struct BlockKeyRequest {
    pub key: SecretString,
}

// utils.py is_valid_api_key: an sk- key or a 64-character hex digest, 3 to 100 characters total
#[must_use]
pub fn is_valid_api_key(key: &str) -> bool {
    if !(3..=100).contains(&key.len()) {
        return false;
    }
    if let Some(rest) = key.strip_prefix("sk-") {
        return !rest.is_empty()
            && rest
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-');
    }
    is_valid_sha256_hash(key)
}
