mod tests;
use super::Gateway;
use crate::app::agents::auth_ports::jwt_agents::RegistryJwtAgents;
use crate::state::ServerState;
use betterlite_auth::auth_backend_dispatch::claims::VerifiedClaims;
use betterlite_auth::auth_backend_dispatch::ports::{MappingOutcome, RequestContext};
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
        let invalid = || JwtFault::Validation {
            kind: "JWT verification failed".to_owned(),
        };
        let verifier = state
            .jwt_verification
            .verifier
            .clone()
            .ok_or_else(invalid)?;
        let authentication = JwtAuthentication {
            verifier,
            source: state.jwt_keys.resolver.clone().ok_or_else(invalid)?,
            settings: claims,
            oidc_userinfo_enabled: settings.userinfo.oidc_userinfo_enabled,
        };
        authentication
            .authenticate(token)
            .await
            .map_err(|_| invalid())
    }

    async fn installed(&self) -> Result<Arc<ServerState>, JwtFault> {
        let unavailable = || JwtFault::Validation {
            kind: "JWT authentication unavailable".to_owned(),
        };
        let state = self.gateway.server().ok_or_else(unavailable)?;
        if !self.enabled() || state.jwt_permissions.settings.custom_validate.is_some() {
            return Err(JwtFault::Validation {
                kind: "JWT authentication disabled".to_owned(),
            });
        }
        state
            .jwt_auth
            .install(&state)
            .await
            .map_err(|_| unavailable())?;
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
        let rejected = || JwtFault::Validation {
            kind: "JWT key mapping failed".to_owned(),
        };
        let verification = ports.verification.ok_or_else(rejected)?;
        let verified = verification.verify(token).await.map_err(|_| rejected())?;
        let mapping = ports.mapping.ok_or_else(rejected)?;
        Ok(match mapping.resolve(&verified).await {
            Ok(MappingOutcome::Mapped(key)) => JwtKeyMapping::Mapped(key),
            Ok(MappingOutcome::NoMapping) => JwtKeyMapping::NotMapped,
            Ok(MappingOutcome::Pending(_)) | Err(_) => JwtKeyMapping::Rejected,
        })
    }
    async fn resolve_identity(&self, token: &SecretString) -> Result<JwtIdentity, JwtFault> {
        let state = self.installed().await?;
        let invalid = || JwtFault::Validation {
            kind: "JWT identity unavailable".to_owned(),
        };
        let settings = &state.jwt_permissions.settings;
        let claims = ClaimSettings::from_config(settings);
        let verified = Self::verify(&state, token, claims.clone()).await?;
        let view = JwtClaims {
            claims: verified.as_ref().clone(),
            settings: &claims.auth,
            trusted_issuers: &claims.trusted_issuers,
        };
        let services = state.jwt_provisioning.services().ok_or_else(invalid)?;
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
            .map_err(|_| invalid())?;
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
        let denied = || JwtFault::Validation {
            kind: "JWT authorization failed".to_owned(),
        };
        let ports = state.auth_backend_dispatch.ports();
        let backend = ports.backend.ok_or_else(denied)?;
        let headers = text_headers(request.headers);
        let empty = JsonObject::new();
        let context = RequestContext {
            route: request.write_route.ok_or_else(denied)?,
            method: Some(request.method.as_str()),
            headers: &headers,
            body: &empty,
            query: &empty,
        };
        let authorized = backend
            .jwt(token.clone(), context)
            .await
            .map_err(|_| denied())?;
        Ok(AuthorizedJwt {
            key: authorized.token,
            user_object: authorized.user_object,
        })
    }
}
