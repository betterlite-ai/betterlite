mod tests;

use std::sync::{Arc, Weak};

use betterlite_auth::auth_admission::destinations::safe_headers;
use betterlite_auth::auth_backend_dispatch::ports::{AuthError, MappingOutcome, RequestContext};
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::jwt_keys::agent::NoRegisteredAgents;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_management::jwt_auth::identity::{ObjectReaders, resolve_claim_identity};
use betterlite_server_mcp::mcp::credential_write::{
    AuthRequest, AuthorizedJwt, JwtAdmission, JwtFault, JwtIdentity, JwtKeyMapping,
};
use secrecy::SecretString;

use crate::state::ServerState;
use crate::state::jwt_auth::authenticator;

// LiteLLM logs only the class of what stopped the JWT, so a fault keeps that name and no detail
const EXCEPTION: &str = "Exception";

// _resolve_jwt_auth over the proxy's own JWT stage: its verifier, its virtual key mapping and authorize_jwt
#[derive(Clone)]
pub struct ServerJwt {
    // weak, since the MCP state lives inside the server state it reads
    pub state: Weak<ServerState>,
    // enable_jwt_auth is True, premium_user is True and prisma_client is set, read once
    pub enabled: bool,
    pub mapping: bool,
}

impl ServerJwt {
    // the JWT stage installs its ports on first use, as user_api_key_auth's builder does
    async fn installed(&self) -> Result<Arc<ServerState>, JwtFault> {
        let state = self.state.upgrade().ok_or_else(|| JwtFault::Validation {
            kind: EXCEPTION.to_owned(),
        })?;
        state
            .jwt_auth
            .install(&state)
            .await
            .map_err(|failure| fault(&failure))?;
        Ok(state)
    }
}

impl JwtAdmission for ServerJwt {
    fn enabled(&self) -> bool {
        self.enabled
    }

    fn mapping_configured(&self) -> bool {
        self.mapping
    }

    // custom_validate cannot be set here: the config load refuses one until B054 adds its loader
    async fn map_to_key(&self, token: &SecretString) -> Result<JwtKeyMapping, JwtFault> {
        let state = self.installed().await?;
        let ports = state.auth_backend_dispatch.ports();
        let (Some(verification), Some(mapping)) = (ports.verification, ports.mapping) else {
            return Err(JwtFault::Validation {
                kind: EXCEPTION.to_owned(),
            });
        };
        let claims = verification
            .verify(token)
            .await
            .map_err(|failure| fault(&failure))?;
        let outcome = mapping
            .resolve(&claims)
            .await
            .map_err(|error| backend_fault(&error))?;
        Ok(match outcome {
            MappingOutcome::Mapped(key) => JwtKeyMapping::Mapped(key),
            // a pending auto-register is not None, so the credential path refuses it and registers nothing
            MappingOutcome::Pending(_) => JwtKeyMapping::Rejected,
            MappingOutcome::NoMapping => JwtKeyMapping::NotMapped,
        })
    }

    // JWTAuthManager.resolve_identity: authenticate_jwt, then _resolve_claim_identity over get_objects' readers
    async fn resolve_identity(&self, token: &SecretString) -> Result<JwtIdentity, JwtFault> {
        let state = self.installed().await?;
        let settings = &state.jwt_permissions.settings;
        let verified = authenticator(&state, settings)
            .map_err(|failure| fault(&failure))?
            .authenticate(token)
            .await
            .map_err(|failure| fault(&failure))?;
        let services = state
            .jwt_provisioning
            .services()
            .ok_or_else(|| JwtFault::Validation {
                kind: EXCEPTION.to_owned(),
            })?;
        let readers = ObjectReaders {
            orgs: Arc::clone(&services.orgs),
            identity: Arc::clone(&services.identity),
            end_users: Arc::clone(&services.end_users),
        };
        // the proxy binds no agent registry to the JWT handler, as the builder's own stage reads it
        let identity =
            resolve_claim_identity(&verified.view(), settings, &readers, &NoRegisteredAgents)
                .await
                .map_err(|failure| fault(&failure))?;
        Ok(JwtIdentity {
            user_id: identity.user_id,
            user_object: identity.user_object,
        })
    }

    // authorize_jwt with empty request data, then user_api_key_auth_from_result
    async fn authorize(
        &self,
        token: &SecretString,
        request: AuthRequest<'_>,
    ) -> Result<AuthorizedJwt, JwtFault> {
        let state = self.installed().await?;
        let Some(backend) = state.auth_backend_dispatch.ports().backend else {
            return Err(JwtFault::Validation {
                kind: EXCEPTION.to_owned(),
            });
        };
        let headers = safe_headers(Some(request.headers));
        let method = request.method.as_str().to_uppercase();
        let empty = JsonObject::new();
        let context = RequestContext {
            route: request.write_route.unwrap_or_default(),
            method: Some(method.as_str()),
            headers: &headers,
            query: &empty,
            body: &empty,
        };
        let authenticated = backend
            .jwt(token.clone(), context)
            .await
            .map_err(|error| backend_fault(&error))?;
        Ok(AuthorizedJwt {
            user_object: authenticated.user_object,
            key: authenticated.token,
        })
    }
}

fn backend_fault(error: &AuthError) -> JwtFault {
    match error {
        AuthError::Failure(failure) => fault(failure),
        // raise_identity_failure raises an HTTPException
        AuthError::Identity(_) => JwtFault::Validation {
            kind: "HTTPException".to_owned(),
        },
    }
}

// type(exc).__name__ of the exception LiteLLM's except arm caught
fn fault(failure: &AuthFailure) -> JwtFault {
    let kind = match failure {
        AuthFailure::Http { .. } | AuthFailure::ModelAccessDenied { .. } => "HTTPException",
        AuthFailure::Proxy { .. } => "ProxyException",
        AuthFailure::BudgetExceeded { .. } => "BudgetExceededError",
        AuthFailure::Database(_) | AuthFailure::Other { .. } => EXCEPTION,
    };
    JwtFault::Validation {
        kind: kind.to_owned(),
    }
}
