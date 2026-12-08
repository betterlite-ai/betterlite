use crate::auth_errors::conversion::AuthFailure;
use crate::resolved_key::auth::{ApiKeySecret, UserAPIKeyAuth};

use super::claims::VerifiedClaims;
use super::errors;
use super::ports::{
    AGENTS_MISSING, AccountLookup, AccountQuery, MAPPING_MISSING, MappingOutcome, Ports,
};

pub const MANAGED_AGENT_MAPPING: &str =
    "Managed agents require direct JWT authentication without virtual-key mapping";

// _resolve_jwt_to_virtual_key never runs for a managed agent: the JWT has to authenticate directly.
pub async fn resolve(
    claims: &VerifiedClaims,
    ports: &Ports,
) -> Result<MappingOutcome, AuthFailure> {
    let Some(agents) = ports.agents.as_deref() else {
        return Err(errors::missing(AGENTS_MISSING));
    };
    if agents
        .resolve(claims)
        .await
        .map_err(errors::denied)?
        .is_some()
    {
        return Err(AuthFailure::Http {
            detail: MANAGED_AGENT_MAPPING.to_owned(),
            param: None,
            status_code: 403,
            invalid_virtual_key: false,
        });
    }
    let Some(mapping) = ports.mapping.as_deref() else {
        return Err(errors::missing(MAPPING_MISSING));
    };
    mapping.resolve(claims).await.map_err(errors::denied)
}

// api_key = valid_token.token or "" and valid_token.jwt_claims = jwt_claims, then the caller falls through.
#[must_use]
pub fn apply(mut token: UserAPIKeyAuth, claims: &VerifiedClaims) -> UserAPIKeyAuth {
    token.extra.api_key = mapped_api_key(&token);
    token.extra.jwt_claims = Some(claims.payload());
    token
}

fn mapped_api_key(token: &UserAPIKeyAuth) -> ApiKeySecret {
    ApiKeySecret(token.view.token.token.clone())
}

const BACKFILL_SKIPPED: &str = "JWT mapped-key user_email backfill skipped";

// The mapped key can miss the user's email; one lookup fills it, and every failure only drops the backfill.
pub async fn backfill_email(
    mut token: UserAPIKeyAuth,
    claims: &VerifiedClaims,
    users: Option<&dyn AccountLookup>,
) -> UserAPIKeyAuth {
    let Some(key_user_id) = token.view.token.user_id.clone() else {
        return token;
    };
    if token.extra.user_email.is_some() {
        return token;
    }
    let Some(claim_email) = claims.user_email() else {
        return token;
    };
    if claims.user_id().as_deref() != Some(key_user_id.as_str()) {
        return token;
    }
    let Some(users) = users else {
        return token;
    };
    let query = AccountQuery {
        user_id: &key_user_id,
        user_email: &claim_email,
    };
    match users.find(query).await {
        Ok(Some(email)) => token.extra.user_email = email.0,
        Ok(None) => {}
        Err(error) => tracing::debug!("{BACKFILL_SKIPPED}: {error}"),
    }
    token
}
