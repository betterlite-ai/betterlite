use betterlite_auth::admitted_key::key_identity;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_mcp::envelope::{EnvelopeIdentity, models::SubjectType};
use betterlite_models::key_digest::hashing::hash_token;
mod tests;

#[must_use]
// ast-grep-ignore: no-long-names
pub fn explicit_credential_matches_envelope(
    key: &UserAPIKeyAuth,
    presented_token: &str,
    identity: &EnvelopeIdentity,
) -> bool {
    let stored = key_identity(key);
    match identity.subject_type {
        SubjectType::KeyHash => {
            identity.subject == hash_token(presented_token)
                || stored.token_hash == Some(identity.subject.as_str())
        }
        SubjectType::UserId => stored.user_id == Some(identity.subject.as_str()),
    }
}
#[derive(Clone, Copy, Debug)]
pub enum AdmissionErrorCode<'code> {
    HttpStatus(u16),
    ProxyCode(Option<&'code str>),
}
#[must_use]
pub fn is_auth_admission_error(error: AdmissionErrorCode<'_>) -> bool {
    match error {
        AdmissionErrorCode::HttpStatus(status) => status == 401,
        AdmissionErrorCode::ProxyCode(code) => {
            code.is_some_and(|text| text.trim().parse::<u16>() == Ok(401))
        }
    }
}
