use async_trait::async_trait;
use betterlite_auth::agent_identity::error::AgentIdentityError;
use betterlite_auth::agent_store::AgentIdentityStore;
use betterlite_auth::agent_store::authentication::record_authentication;
use betterlite_auth::agent_store::resolve::resolve_verified_claims;
use betterlite_auth::auth_backend_dispatch::claims::VerifiedClaims;
use betterlite_auth::auth_backend_dispatch::errors;
use betterlite_auth::auth_backend_dispatch::ports::{
    AgentIdentity, AuthError, IdentityEvidence, ManagedAgent,
};
use betterlite_auth::identity::{AgentIdentityFailure, FailureCode};
use betterlite_db::identity_rows::Payload;

// B875's managed agent lookup and authentication record over the shared identity store
pub struct StoreAgentIdentity {
    // AgentServices.store: None without a database, else read through the auth cache
    pub store: Option<AgentIdentityStore>,
}

#[async_trait]
impl AgentIdentity for StoreAgentIdentity {
    async fn resolve(&self, claims: &VerifiedClaims) -> Result<Option<ManagedAgent>, AuthError> {
        // resolve_managed_agent answers None without a database client, before it reads the claims
        let Some(store) = self.store.as_ref() else {
            return Ok(None);
        };
        let payload = serde_json::from_value::<Payload>(claims.as_ref().json.clone())
            .map_err(|error| AuthError::Failure(errors::missing(&error.to_string())))?;
        resolve_verified_claims(store, &payload)
            .await
            .map_err(|failure| AuthError::Identity(AgentIdentityError::from(failure)))
    }

    async fn record(&self, agent: &ManagedAgent) -> Result<IdentityEvidence, AuthError> {
        let Some(store) = self.store.as_ref() else {
            // raise_identity_failure answers a policy_unavailable failure with 503
            let failure = AgentIdentityFailure {
                code: FailureCode::PolicyUnavailable,
                message: String::from("Agent policy could not be loaded"),
            };
            return Err(AuthError::Identity(AgentIdentityError::from(failure)));
        };
        // LiteLLM builds the record store without user_api_key_cache, so no cached binding revision is read
        let uncached = AgentIdentityStore {
            cache: None,
            ..store.clone()
        };
        record_authentication(&uncached, agent)
            .await
            .map_err(|failure| AuthError::Identity(AgentIdentityError::from(failure)))?;
        Ok(IdentityEvidence)
    }
}
