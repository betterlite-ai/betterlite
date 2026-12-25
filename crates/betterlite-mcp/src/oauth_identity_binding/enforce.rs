use std::sync::Arc;

use betterlite_db::mcp_stored_contracts::JsonValue;
use betterlite_db::oauth_token_resolution::{EnforceRequest, OauthBindingPort};
use chrono::{DateTime, Utc};
use subtle::ConstantTimeEq as _;

use super::id_token::verify_id_token;
use super::jwks::IssuerJwks;
use super::principal::{caller_principal, principals_match, upstream_principal};
use super::proof::{binding_proof, credential_binding_matches};
use super::refresh::{NO_USER_MESSAGE, evaluate_refresh_ownership};
use super::{
    ActiveUserEmail, BindingDenied, BindingRequest, BindingValidator, EnforceCall, JsonFields,
    JsonGet, MCPOAuthIdentityBinding, MCPServer, RefreshCheck, RefreshOwnership, Rejection,
    RejectionCode, UserCredentialStore, caller_field_name,
};
use crate::server_record::binding::BindingMode;
use secrecy::{ExposeSecret as _, SecretString};

mod tests;

// LiteLLM's enforce_oauth_identity_binding and credential_binding_matches, over the caller's stores.
pub struct IdentityBinder<
    J: JsonGet,
    U: ActiveUserEmail,
    S: UserCredentialStore,
    K: ?Sized + Fn() -> DateTime<Utc> + Send + Sync = dyn Fn() -> DateTime<Utc> + Send + Sync,
> {
    jwks: IssuerJwks<J>,
    users: U,
    store: S,
    clock: Arc<K>,
}

impl<J, U, S, K> IdentityBinder<J, U, S, K>
where
    J: JsonGet,
    U: ActiveUserEmail,
    S: UserCredentialStore,
    K: ?Sized + Fn() -> DateTime<Utc> + Send + Sync,
{
    #[must_use]
    pub const fn new(jwks: IssuerJwks<J>, users: U, store: S, clock: Arc<K>) -> Self {
        Self {
            jwks,
            users,
            store,
            clock,
        }
    }

    // The gate a token path calls before it returns, stores or caches the token: proof in enforce, a warning in audit.
    pub async fn enforce_oauth_identity_binding(
        &self,
        call: &EnforceCall<'_>,
    ) -> Result<Option<String>, BindingDenied> {
        let Some(binding) = call.server.fields.oauth_identity_binding.as_ref() else {
            return Ok(None);
        };
        if !matches!(binding.mode, BindingMode::Audit | BindingMode::Enforce) {
            return Ok(None);
        }
        match self.evaluate(binding, call).await {
            Ok(proof) => Ok((binding.mode == BindingMode::Enforce).then_some(proof)),
            Err(rejection) if binding.mode == BindingMode::Audit => {
                log_audit(call, &rejection);
                Ok(None)
            }
            Err(rejection) => Err(BindingDenied {
                code: rejection.code,
                description: rejection.description,
                server_id: call.server.fields.server_id.clone(),
            }),
        }
    }

    // The Protocol entry both traits share: the same call with no authorization_code nonce.
    async fn enforce_without_nonce(
        &self,
        request: &BindingRequest<'_>,
    ) -> Result<Option<String>, BindingDenied> {
        let call = EnforceCall {
            server: request.server,
            id_token: request.id_token,
            litellm_user_id: request.litellm_user_id,
            grant_type: request.grant_type,
            refresh_ownership: request.refresh_ownership,
            expected_nonce: None,
        };
        self.enforce_oauth_identity_binding(&call).await
    }

    // LiteLLM's _evaluate_binding: an id_token proves ownership, else a refresh_token grant proves itself from the store.
    async fn evaluate(
        &self,
        binding: &MCPOAuthIdentityBinding,
        call: &EnforceCall<'_>,
    ) -> Result<String, Rejection> {
        if let Some(id_token) = call
            .id_token
            .filter(|token| !token.expose_secret().is_empty())
        {
            return self
                .evaluate_id_token(binding, call, id_token.expose_secret())
                .await;
        }
        if call.grant_type != "refresh_token" {
            return Err(Rejection::binding_failed(
                "the upstream token response carries no id_token to bind the credential to a principal"
                    .to_owned(),
            ));
        }
        let check = RefreshCheck {
            binding,
            user_id: call.litellm_user_id,
            server_id: call.server.fields.server_id.as_str(),
            ownership: call.refresh_ownership,
        };
        evaluate_refresh_ownership(&self.store, &self.users, &check).await
    }

    async fn evaluate_id_token(
        &self,
        binding: &MCPOAuthIdentityBinding,
        call: &EnforceCall<'_>,
        id_token: &str,
    ) -> Result<String, Rejection> {
        let Some(user_id) = call.litellm_user_id.filter(|user_id| !user_id.is_empty()) else {
            return Err(Rejection::binding_failed(NO_USER_MESSAGE.to_owned()));
        };
        let keys = self.jwks.issuer_keys(binding).await.map_err(|error| {
            Rejection::binding_failed(format!("could not fetch the issuer's JWKS: {error}"))
        })?;
        let claims = verify_id_token(id_token, &keys, binding, (self.clock)())?;
        check_nonce(binding, call.grant_type, call.expected_nonce, &claims)?;
        let upstream = upstream_principal(&claims, binding)?;
        let Some(caller) = caller_principal(&self.users, binding, user_id).await else {
            return Err(missing_caller(binding));
        };
        if caller.is_empty() {
            return Err(missing_caller(binding));
        }
        if !principals_match(&upstream, &caller, binding) {
            return Err(Rejection {
                code: RejectionCode::PrincipalMismatch,
                description: "The browser account does not match the selected credential owner."
                    .to_owned(),
            });
        }
        Ok(binding_proof(
            binding,
            user_id,
            call.server.fields.server_id.as_str(),
            &caller,
        ))
    }
}

// LiteLLM's nonce gate: authorization_code only, and in audit only when a nonce was recorded.
fn check_nonce(
    binding: &MCPOAuthIdentityBinding,
    grant_type: &str,
    expected_nonce: Option<&str>,
    claims: &JsonFields,
) -> Result<(), Rejection> {
    if grant_type != "authorization_code"
        || (binding.mode != BindingMode::Enforce && expected_nonce.is_none())
    {
        return Ok(());
    }
    let expected = expected_nonce.filter(|nonce| !nonce.is_empty());
    let presented = match claims.get("nonce") {
        Some(JsonValue::String(nonce)) => Some(nonce.as_str()),
        Some(
            JsonValue::Null
            | JsonValue::Bool(_)
            | JsonValue::Number(_)
            | JsonValue::Array(_)
            | JsonValue::Object(_),
        )
        | None => None,
    };
    let matched = match (presented, expected) {
        (Some(token_nonce), Some(required)) => {
            bool::from(token_nonce.as_bytes().ct_eq(required.as_bytes()))
        }
        (Some(_), None) | (None, Some(_) | None) => false,
    };
    if matched {
        return Ok(());
    }
    Err(Rejection::binding_failed(
        "id_token nonce does not match the authenticated authorization transaction".to_owned(),
    ))
}

fn missing_caller(binding: &MCPOAuthIdentityBinding) -> Rejection {
    Rejection::binding_failed(format!(
        "the LiteLLM user has no '{}' to compare the upstream principal against",
        caller_field_name(binding.caller_field)
    ))
}

// LiteLLM's audit-mode line, a warning that names the server, the user, the grant and the rejection.
fn log_audit(call: &EnforceCall<'_>, rejection: &Rejection) {
    let server_id = call.server.fields.server_id.as_str();
    let user = call.litellm_user_id.unwrap_or("None");
    let grant_type = call.grant_type;
    let code = rejection.code.as_str();
    let description = rejection.description.as_str();
    tracing::warn!(
        "oauth_identity_binding audit: server={server_id} user={user} grant={grant_type} rejected={code} ({description})"
    );
}

impl<J, U, S, K> BindingValidator for IdentityBinder<J, U, S, K>
where
    J: JsonGet,
    U: ActiveUserEmail,
    S: UserCredentialStore,
    K: ?Sized + Fn() -> DateTime<Utc> + Send + Sync,
{
    async fn validate(
        &self,
        request: &BindingRequest<'_>,
    ) -> Result<Option<String>, BindingDenied> {
        self.enforce_without_nonce(request).await
    }
}

impl<J, U, S, K> OauthBindingPort for IdentityBinder<J, U, S, K>
where
    J: JsonGet,
    U: ActiveUserEmail,
    S: UserCredentialStore,
    K: ?Sized + Fn() -> DateTime<Utc> + Send + Sync,
{
    type Server = MCPServer;
    type Ownership = RefreshOwnership;
    type Denied = BindingDenied;

    async fn enforce(
        &self,
        request: &EnforceRequest<'_, MCPServer, RefreshOwnership>,
    ) -> Result<Option<String>, BindingDenied> {
        let id_token =
            request
                .token_response
                .get("id_token")
                .and_then(|candidate| match candidate {
                    JsonValue::String(token_text) if !token_text.is_empty() => {
                        Some(SecretString::from(token_text.as_str()))
                    }
                    JsonValue::Null
                    | JsonValue::Bool(_)
                    | JsonValue::Number(_)
                    | JsonValue::String(_)
                    | JsonValue::Array(_)
                    | JsonValue::Object(_) => None,
                });
        let binding_request = BindingRequest {
            server: request.server,
            id_token: id_token.as_ref(),
            litellm_user_id: request.user_id,
            grant_type: request.grant_type,
            refresh_ownership: request.ownership,
        };
        self.enforce_without_nonce(&binding_request).await
    }

    async fn proof_matches(
        &self,
        server: &MCPServer,
        user_id: &str,
        stored_proof: Option<&str>,
    ) -> bool {
        let Some(binding) = server.fields.oauth_identity_binding.as_ref() else {
            return false;
        };
        credential_binding_matches(
            &self.users,
            binding,
            user_id,
            server.fields.server_id.as_str(),
            stored_proof,
        )
        .await
    }
}
