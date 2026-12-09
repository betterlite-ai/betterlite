use crate::jwt_claims::claims::{ClaimError, JwtClaims};
use crate::jwt_claims::identity::IdentityClaims as _;
use crate::jwt_claims::settings::JwtAuthSettings;
use crate::jwt_keys::resolver::keys::is_allowed_domain;

// get_user_info's tuple: the id the token names, the email, and the enforced-domain verdict
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UserInfo {
    pub user_id: Option<String>,
    pub user_email: Option<String>,
    pub valid_user_email: Option<bool>,
}

// get_user_info: the email is read first, the domain verdict exists only under enforcement, and the id falls back to it
pub fn get_user_info(claims: &JwtClaims<'_>) -> Result<UserInfo, ClaimError> {
    let user_email = claims.user_email(None)?;
    let valid_user_email = if enforced_email_domain(claims.settings) {
        Some(user_email.as_deref().is_some_and(|email| {
            is_allowed_domain(claims.settings.user_allowed_email_domain.as_deref(), email)
        }))
    } else {
        None
    };
    let user_id = claims.user_id(user_email.as_deref())?;
    Ok(UserInfo {
        user_id,
        user_email,
        valid_user_email,
    })
}

// is_enforced_email_domain: any configured domain string enforces, the empty one included
#[must_use]
pub const fn enforced_email_domain(settings: &JwtAuthSettings) -> bool {
    settings.user_allowed_email_domain.is_some()
}
