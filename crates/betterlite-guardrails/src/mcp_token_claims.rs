use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_prompts::arguments::json::Object;
use reqwest::StatusCode;
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;
use thiserror::Error;

pub mod apply_claim_operations;
pub mod build_channel_token_claims;
pub mod build_claims;
pub mod build_debug_header;
pub mod build_scope;
pub mod passthrough_optional_claims;
pub mod resolve_end_user_identity;
pub mod validate_required_claims;

pub type Claims = Object;

#[derive(Debug)]
pub struct AuthFields {
    pub user_id: Option<String>,
    pub user_email: Option<String>,
    pub end_user_id: Option<String>,
    pub team_id: Option<String>,
    pub org_id: Option<String>,
    pub token: Option<SecretString>,
    pub api_key: Option<SecretString>,
}

#[derive(Deserialize)]
struct Identity {
    user_id: Option<String>,
    user_email: Option<String>,
    end_user_id: Option<String>,
    team_id: Option<String>,
    org_id: Option<String>,
    token: Option<SecretString>,
    api_key: Option<SecretString>,
    jwt_claims: Option<Claims>,
}

// The key's fields are crate-private in betterlite-auth, so they are read through its serialized form.
pub fn auth_identity(
    auth: &UserAPIKeyAuth,
) -> Result<(AuthFields, Option<Claims>), serde_json::Error> {
    let encoded = SecretString::from(serde_json::to_string(auth)?);
    let identity: Identity = serde_json::from_str(encoded.expose_secret())?;
    let fields = AuthFields {
        user_id: identity.user_id,
        user_email: identity.user_email,
        end_user_id: identity.end_user_id,
        team_id: identity.team_id,
        org_id: identity.org_id,
        token: identity.token,
        api_key: identity.api_key,
    };
    Ok((fields, identity.jwt_claims))
}

#[derive(Debug)]
pub struct ClaimSettings {
    pub issuer: String,
    pub audience: String,
    pub ttl_seconds: i64,
    pub allowed_scopes: Option<Vec<String>>,
    pub add_claims: Object,
    pub set_claims: Object,
    pub remove_claims: Vec<String>,
    pub required_claims: Vec<String>,
    pub optional_claims: Vec<String>,
    pub end_user_claim_sources: Vec<String>,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ClaimError {
    #[error(
        "the incoming token is missing required claims: {missing:?}; configure the IdP to include these claims"
    )]
    MissingRequiredClaims { missing: Vec<String> },
    #[error("the configured token lifetime overflows the JWT timestamp range")]
    TimestampOverflow,
}

impl ClaimError {
    #[must_use]
    pub const fn status_code(&self) -> StatusCode {
        match self {
            Self::MissingRequiredClaims { .. } => StatusCode::FORBIDDEN,
            Self::TimestampOverflow => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }
}
