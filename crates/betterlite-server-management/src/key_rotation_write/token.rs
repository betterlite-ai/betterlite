use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use betterlite_config::sections::key_access::Settings as KeyAccessSettings;
use secrecy::{ExposeSecret as _, SecretString};

use crate::key_access::custom_key::check_custom_key_allowed;
use crate::key_access::error::KeyAccessError;
use betterlite_server_base::key_fields::regenerate::RegenerateKeyRequest;

use super::error::TokenError;

pub const KEY_PREFIX: &str = "sk-";

// secrets.token_bytes as the generator reads it, so a test or the oracle can pin the bytes
pub trait RandomSource: Send + Sync {
    fn fill(&self, bytes: &mut [u8]) -> Result<(), getrandom::Error>;
}

pub struct SystemRandom;

impl RandomSource for SystemRandom {
    fn fill(&self, bytes: &mut [u8]) -> Result<(), getrandom::Error> {
        getrandom::fill(bytes)
    }
}

// _check_custom_key_allowed reduced to what get_new_token observes: a refusal before the format checks
pub trait CustomKeyPolicy: Send + Sync {
    fn check(&self, new_key: Option<&SecretString>) -> Result<(), TokenError>;
}

impl CustomKeyPolicy for KeyAccessSettings {
    fn check(&self, new_key: Option<&SecretString>) -> Result<(), TokenError> {
        match check_custom_key_allowed(new_key, self) {
            Ok(()) => Ok(()),
            Err(KeyAccessError::CustomKeyDisabled) => Err(TokenError::CustomKeyDisabled),
            Err(error) => Err(TokenError::Policy(Box::new(error))),
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct KeyLengths {
    pub minimum_custom_key_length: i64,
    pub generated_key_length: i64,
}

// get_new_token: B771's policy first, then the sk- prefix and length, or sk- plus token_urlsafe bytes
pub fn get_new_token(
    data: Option<&RegenerateKeyRequest>,
    policy: &dyn CustomKeyPolicy,
    lengths: &KeyLengths,
    randomness: &dyn RandomSource,
) -> Result<SecretString, TokenError> {
    let new_key =
        data.and_then(|request| request.regenerate.new_key.as_ref().and_then(Option::as_ref));
    let Some(custom) = new_key else {
        return Ok(SecretString::from(generate_token(
            lengths.generated_key_length,
            randomness,
        )?));
    };
    policy.check(Some(custom))?;
    let text = custom.expose_secret();
    if !text.starts_with(KEY_PREFIX) {
        return Err(TokenError::MissingPrefix);
    }
    let characters = i64::try_from(text.chars().count()).unwrap_or(i64::MAX);
    if characters < lengths.minimum_custom_key_length {
        return Err(TokenError::TooShort {
            minimum: lengths.minimum_custom_key_length,
        });
    }
    Ok(custom.clone())
}
fn generate_token(length: i64, randomness: &dyn RandomSource) -> Result<String, TokenError> {
    let count =
        usize::try_from(length).map_err(|_source| TokenError::GeneratedLength { length })?;
    let mut bytes = vec![0_u8; count];
    randomness.fill(&mut bytes).map_err(TokenError::Random)?;
    let encoded = URL_SAFE_NO_PAD.encode(bytes);
    Ok(format!("{KEY_PREFIX}{encoded}"))
}
