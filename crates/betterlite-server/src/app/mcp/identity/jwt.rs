mod tests;
use super::Gateway;
use crate::app::agents::auth_ports::jwt_agents::RegistryJwtAgents;
use crate::state::ServerState;
use betterlite_auth::auth_backend_dispatch::claims::VerifiedClaims;
use betterlite_auth::auth_backend_dispatch::ports::{AuthError, MappingOutcome, RequestContext};
use betterlite_auth::auth_errors::conversion::{AuthFailure, as_proxy_exception};
use betterlite_auth::jwt_claims::claims::JwtClaims;
use betterlite_config::sections::auth_backend_dispatch::AuthSwitch;
use betterlite_http::proxy::outbound::text_headers;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_management::jwt_auth::{
    identity::{ObjectReaders, resolve_claim_identity},
    settings::ClaimSettings,
    verification::{Authenticator as _, JwtAuthentication},
};
use betterlite_server_mcp::mcp::credential_write::{
    AuthRequest, AuthorizedJwt, JwtAdmission, JwtFault, JwtIdentity, JwtKeyMapping,
};
use secrecy::SecretString;
use std::sync::Arc;
#[derive(Clone)]
pub struct Jwt {
    pub(super) gateway: Gateway,
    pub(super) configured: AuthSwitch,
    pub(super) premium: bool,
    pub(super) database: bool,
    pub(super) mapping: AuthSwitch,
}
impl Jwt {
    async fn verify(
        state: &ServerState,
        token: &SecretString,
        claims: ClaimSettings,
    ) -> Result<VerifiedClaims, JwtFault> {
        let settings = &state.jwt_permissions.settings;
        let authentication = JwtAuthentication {
            verifier: required(state.jwt_verification.verifier.clone(), "verifier")?,
            source: required(state.jwt_keys.resolver.clone(), "key resolver")?,
            settings: claims,
            oidc_userinfo_enabled: settings.userinfo.oidc_userinfo_enabled,
        };
        let result = authentication.authenticate(token).await;
        result.map_err(|error| validation(&error))
    }

    async fn installed(&self) -> Result<Arc<ServerState>, JwtFault> {
        let state = required(self.gateway.server(), "authentication")?;
        if !self.enabled() || state.jwt_permissions.settings.custom_validate.is_some() {
            return Err(JwtFault::Validation {
                kind: "JWT authentication disabled".to_owned(),
            });
        }
        let setup = state.jwt_auth.install(&state).await;
        setup.map_err(|error| validation(&error))?;
        Ok(state)
    }
}
impl JwtAdmission for Jwt {
    fn enabled(&self) -> bool {
        self.configured.0 && self.premium && self.database
    }
    fn mapping_configured(&self) -> bool {
        self.mapping.0
    }
    async fn map_to_key(&self, token: &SecretString) -> Result<JwtKeyMapping, JwtFault> {
        let state = self.installed().await?;
        let ports = state.auth_backend_dispatch.ports();
        let verification = required(ports.verification, "verification")?;
        let claims = verification.verify(token).await;
        let verified = claims.map_err(|error| validation(&error))?;
        let mapping = required(ports.mapping, "key mapping")?;
        Ok(match mapping.resolve(&verified).await {
            Ok(MappingOutcome::Mapped(key)) => JwtKeyMapping::Mapped(key),
            Ok(MappingOutcome::NoMapping) => JwtKeyMapping::NotMapped,
            Ok(MappingOutcome::Pending(_)) | Err(_) => JwtKeyMapping::Rejected,
        })
    }
    async fn resolve_identity(&self, token: &SecretString) -> Result<JwtIdentity, JwtFault> {
        let state = self.installed().await?;
        let settings = &state.jwt_permissions.settings;
        let claims = ClaimSettings::from_config(settings);
        let verified = Self::verify(&state, token, claims.clone()).await?;
        let view = JwtClaims {
            claims: verified.as_ref().clone(),
            settings: &claims.auth,
            trusted_issuers: &claims.trusted_issuers,
        };
        let services = required(state.jwt_provisioning.services(), "identity")?;
        let readers = ObjectReaders {
            orgs: Arc::clone(&services.orgs),
            identity: Arc::clone(&services.identity),
            end_users: Arc::clone(&services.end_users),
        };
        let agents = RegistryJwtAgents {
            registry: Arc::clone(&state.shared.agents.registry),
        };
        let resolved = resolve_claim_identity(&view, settings, &readers, &agents)
            .await
            .map_err(|error| validation(&error))?;
        Ok(JwtIdentity {
            user_id: resolved.user_id,
            user_object: resolved.user_object,
        })
    }
    async fn authorize(
        &self,
        token: &SecretString,
        request: AuthRequest<'_>,
    ) -> Result<AuthorizedJwt, JwtFault> {
        let state = self.installed().await?;
        let ports = state.auth_backend_dispatch.ports();
        let backend = required(ports.backend, "authorization")?;
        let headers = text_headers(request.headers);
        let empty = JsonObject::new();
        let context = RequestContext {
            route: required(request.write_route, "write route")?,
            method: Some(request.method.as_str()),
            headers: &headers,
            body: &empty,
            query: &empty,
        };
        let result = backend.jwt(token.clone(), context).await;
        let authorized = result.map_err(|error| match error {
            AuthError::Failure(failure) => validation(&failure),
            AuthError::Identity(identity) => JwtFault::Validation {
                kind: format!("agent identity ({})", identity.status),
            },
        })?;
        Ok(AuthorizedJwt {
            key: authorized.token,
            user_object: authorized.user_object,
        })
    }
}

// The bridge logs this field, so keep the failure category and code without the token details.
fn validation(failure: &AuthFailure) -> JwtFault {
    let client = as_proxy_exception(failure);
    let exception = client.exception();
    JwtFault::Validation {
        kind: format!("{} ({})", exception.error_type, exception.code),
    }
}

fn required<Value>(value: Option<Value>, name: &str) -> Result<Value, JwtFault> {
    value.ok_or_else(|| JwtFault::Validation {
        kind: format!("JWT {name} unavailable"),
    })
}
