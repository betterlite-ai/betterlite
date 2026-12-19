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
#[must_use]
// ast-grep-ignore: no-one-line-functions - B4679 requires separate public checks for HTTP and proxy errors.
pub const fn is_auth_admission_status(status: u16) -> bool {
    status == 401
}
#[must_use]
// ast-grep-ignore: no-one-line-functions - B4679 requires separate public checks for HTTP and proxy errors.
pub fn is_auth_admission_code(code: Option<&str>) -> bool {
    code.is_some_and(|text| text.trim().parse::<u16>() == Ok(401))
}
