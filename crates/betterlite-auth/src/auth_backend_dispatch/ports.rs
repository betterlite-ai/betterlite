use std::sync::Arc;

use async_trait::async_trait;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_models::model_registration::JsonObject;
use indexmap::IndexMap;
use secrecy::SecretString;

use super::claims::VerifiedClaims;
use super::settings::DispatchSettings;
use crate::agent_identity::error::AgentIdentityError;
use crate::agent_policy::ManagedAgentContext;
use crate::auth_errors::conversion::AuthFailure;
use crate::auth_prefetch::rows::CachedProject;
use crate::resolved_key::auth::UserAPIKeyAuth;

// The JWT ports keep the failure their implementation raised. An auth failure, expired_key
// included, reaches the response untouched; an agent identity failure converts through B8646.
#[derive(Debug, Clone, Eq, PartialEq, thiserror::Error)]
pub enum AuthError {
    #[error(transparent)]
    Failure(#[from] Box<AuthFailure>),
    #[error(transparent)]
    Identity(#[from] AgentIdentityError),
}

pub type ManagedAgent = ManagedAgentContext;

// record_authentication returns no row of its own; its success is the evidence that the write happened.
#[derive(Debug, Clone, Copy, Default, Eq, PartialEq)]
pub struct IdentityEvidence;

#[derive(Debug, Clone, Default, Eq, PartialEq)]
pub struct AccountEmail(pub Option<String>);

#[derive(Debug, Clone, Eq, PartialEq, thiserror::Error)]
#[error("{message}")]
pub struct LookupFailure {
    pub message: String,
}

// The request facts the standard JWT builder reads: body, route, safe headers and request method.
#[derive(Clone, Copy)]
pub struct RequestContext<'request> {
    pub route: &'request str,
    pub method: Option<&'request str>,
    pub headers: &'request IndexMap<String, String>,
    pub query: &'request JsonObject,
    pub body: &'request JsonObject,
}

#[derive(Debug, Clone)]
pub struct AuthenticatedKey {
    pub token: UserAPIKeyAuth,
    pub user_object: Option<LiteLLMUserTable>,
    pub is_proxy_admin: bool,
}

#[async_trait]
pub trait AuthBackend: Send + Sync {
    async fn jwt(
        &self,
        token: SecretString,
        request: RequestContext<'_>,
    ) -> Result<AuthenticatedKey, AuthError>;
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct PendingAutoRegister {
    pub claim_field: String,
    pub claim_value: String,
    pub cache_key: String,
    pub jwt_issuer: Option<String>,
}

#[derive(Clone)]
pub enum MappingOutcome {
    Mapped(Box<UserAPIKeyAuth>),
    Pending(Box<PendingAutoRegister>),
    NoMapping,
}

// The validated identity B766's auto-registration writes the new key for.
pub struct RegistrationIdentity<'identity> {
    pub team_id: Option<&'identity str>,
    pub user_id: Option<&'identity str>,
    pub org_id: Option<&'identity str>,
    pub end_user_id: Option<&'identity str>,
    pub agent_id: Option<&'identity str>,
}

// B053 installs B766's claim-to-key lookup and its after-policy registration behind this one port.
#[async_trait]
pub trait JwtKeyMapping: Send + Sync {
    async fn resolve(&self, claims: &VerifiedClaims) -> Result<MappingOutcome, AuthError>;

    async fn remember_proxy_admin(
        &self,
        cache_key: &str,
        value: &str,
        ttl: f64,
    ) -> Result<(), AuthError>;

    async fn register_after_policy(
        &self,
        pending: &PendingAutoRegister,
        identity: RegistrationIdentity<'_>,
    ) -> Result<Option<UserAPIKeyAuth>, AuthError>;
}

#[async_trait]
pub trait AgentIdentity: Send + Sync {
    async fn resolve(&self, claims: &VerifiedClaims) -> Result<Option<ManagedAgent>, AuthError>;

    async fn record(&self, agent: &ManagedAgent) -> Result<IdentityEvidence, AuthError>;
}

#[async_trait]
pub trait ClaimsVerification: Send + Sync {
    async fn verify(&self, token: &SecretString) -> Result<VerifiedClaims, AuthFailure>;
}

pub struct AccountQuery<'query> {
    pub user_id: &'query str,
    pub user_email: &'query str,
}

#[async_trait]
pub trait AccountLookup: Send + Sync {
    async fn find(&self, query: AccountQuery<'_>) -> Result<Option<AccountEmail>, LookupFailure>;
}

#[async_trait]
pub trait ProjectLookup: Send + Sync {
    async fn find(&self, project_id: &str) -> Result<Option<CachedProject>, AuthFailure>;
}

#[derive(Clone, Copy)]
pub struct ModelRequest<'request> {
    pub request: &'request RequestContext<'request>,
    pub team_id: Option<&'request str>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ModelFacts {
    pub label: String,
    pub budget_names: Vec<String>,
    pub zero_cost: bool,
}

#[async_trait]
pub trait ModelResolver: Send + Sync {
    async fn resolve(&self, request: ModelRequest<'_>) -> Result<ModelFacts, AuthFailure>;
}

#[async_trait]
pub trait UserBudgets: Send + Sync {
    async fn check(&self, token: &UserAPIKeyAuth, models: &[String]) -> Result<(), AuthFailure>;
}

pub const BACKEND_MISSING: &str =
    "general_settings.enable_jwt_auth is set but no JWT AuthBackend implementation was installed";
pub const AGENTS_MISSING: &str = "litellm_jwtauth virtual key mapping is configured but no agent identity implementation was installed";
pub const MAPPING_MISSING: &str = "litellm_jwtauth virtual key mapping is configured but no JWT key mapping implementation was installed";
pub const VERIFICATION_MISSING: &str = "litellm_jwtauth virtual key mapping is configured but no JWT claims verification was installed";
pub const MODELS_MISSING: &str = "the JWT auth path needs a model resolver but none was installed";
pub const BUDGETS_MISSING: &str =
    "the JWT auth path needs a user budget implementation but none was installed";
pub const PROJECTS_MISSING: &str =
    "the JWT auth path needs a project lookup but none was installed";

// Which configured port the composition failed to install; each is a startup error, never a success stub.
#[derive(Debug, Clone, Copy, Eq, PartialEq, thiserror::Error)]
pub enum PortsError {
    #[error("{}", BACKEND_MISSING)]
    Backend,
    #[error("{}", AGENTS_MISSING)]
    Agents,
    #[error("{}", MAPPING_MISSING)]
    Mapping,
    #[error("{}", VERIFICATION_MISSING)]
    Verification,
}

// The installed implementations and the typed dependencies the standard JWT path reads.
#[derive(Clone, Default)]
pub struct Ports {
    pub backend: Option<Arc<dyn AuthBackend>>,
    pub mapping: Option<Arc<dyn JwtKeyMapping>>,
    pub agents: Option<Arc<dyn AgentIdentity>>,
    pub verification: Option<Arc<dyn ClaimsVerification>>,
    pub users: Option<Arc<dyn AccountLookup>>,
    pub projects: Option<Arc<dyn ProjectLookup>>,
    pub models: Option<Arc<dyn ModelResolver>>,
    pub budgets: Option<Arc<dyn UserBudgets>>,
}

impl Ports {
    // A configured validator or mapping without its implementation refuses to start.
    pub fn require(&self, settings: &DispatchSettings) -> Result<(), PortsError> {
        if settings.flags.enable_jwt_auth.0 && self.backend.is_none() {
            return Err(PortsError::Backend);
        }
        if settings.mapping_configured {
            if self.agents.is_none() {
                return Err(PortsError::Agents);
            }
            if self.mapping.is_none() {
                return Err(PortsError::Mapping);
            }
            if self.verification.is_none() {
                return Err(PortsError::Verification);
            }
        }
        Ok(())
    }
}
