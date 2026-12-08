use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::http::Request;
use betterlite_auth::auth_identity::errors::AuthError;
use betterlite_auth::auth_request_models::catalog::RequestModelResolver;
use betterlite_auth::central_auth_checks::exemptions::Exemption;
pub(crate) use betterlite_server_base::auth_context::AuthContext;
use secrecy::SecretString;

use self::AuthBackend::MasterKey;
use self::credential_stages::{CredentialInput, CredentialStage};
pub(crate) use self::stage_dispatch::{dispatch, prefetch_stage};
use crate::auth::auth_admission;
use crate::auth::auth_admission::rule::AuthAdmissionStageInput;
use crate::auth::auth_common_checks;
use crate::auth::auth_common_checks::rule::CommonChecksStageInput;
use crate::auth::auth_context_sources;
use crate::auth::auth_end_users::EndUserStageInput;
use crate::auth::auth_headers;
use crate::auth::auth_key_budgets::{self, KeyBudgetStageInput};
use crate::auth::auth_key_lookup::KeyLookupStageInput;
use crate::auth::auth_key_lookup::key_headers::extract_key;
use crate::auth::auth_model_budgets::{self, ModelBudgetStageInput};
use crate::auth::auth_model_grants::{self, AgentModelGrantsStageInput};
use crate::auth::auth_model_patterns::ModelPatternStageInput;
use crate::auth::auth_org_lookup::{self, OrgStageInput};
use crate::auth::auth_policy_support::{self, AuthPolicySupportStageInput};
use crate::auth::auth_pricing::{self, PricingStageInput};
use crate::auth::auth_request_models::RequestModelStageInput;
use crate::auth::auth_request_policy::AuthRequestPolicyStageInput;
use crate::auth::auth_request_policy::stage_input as request_policy_stage_input;
use crate::auth::auth_resource_grants::ResourceGrantStageInput;
use crate::auth::auth_resource_grants::stage_input as resource_grant_stage_input;
use crate::auth::auth_route_policy::RoutePolicyStageInput;
use crate::auth::auth_route_policy::stage_input as route_policy_stage_input;
use crate::auth::auth_tag_budgets::{self, TagBudgetStageInput};
use crate::auth::auth_tenant_budgets::{self, TenantBudgetStageInput};
use crate::auth::central_auth_checks;
use crate::auth::central_auth_checks::rule::CentralAuthChecksStageInput;
use crate::auth::end_user_identity::stage_input as end_user_identity_stage;
use crate::auth::end_user_identity::{self, EndUserIdentityStageInput};
use crate::auth::entity_model_access::{self, EntityModelStageInput};
pub(crate) use crate::auth::failures::StageFailure;
use crate::auth::identity_store::IdentityStageInput;
use crate::auth::jwt_db_teams::{self, JwtDbTeamsStageInput};
use crate::auth::jwt_keys::{self, JwtKeyStageInput};
use crate::auth::jwt_permissions;
use crate::auth::jwt_team_selection::{self, JwtTeamSelectionStageInput};
use crate::auth::jwt_verification::{self, JwtVerificationStageInput};
use crate::auth::key_context::{self, KeyContextStageInput};
use crate::auth::model_grant_intersection::{self, GrantStageInput};
use crate::auth::organization_route_policy::OrganizationPolicyStageInput;
use crate::auth::organization_route_policy::stage_input as org_route_stage_input;
use crate::auth::request_body_safety::RequestBodySafetyStageInput;
use crate::auth::request_body_safety::stage_input as body_safety_stage_input;
use crate::auth::resolver_stage_input;
use crate::auth::team_budget_admission::{self, TeamBudgetStageInput};
use crate::auth::trusted_network::{self, TrustedNetworkStageInput};
use crate::auth::virtual_key_routes::VirtualKeyRouteStageInput;
use crate::auth::virtual_key_routes::stage_input as virtual_key_route_stage_input;
use crate::error_body::AuthenticationFailure;
#[derive(Clone)]
pub(crate) struct PipelineCredential(pub(crate) Exemption);
#[derive(Clone, Debug)]
pub struct CarriedStageInput {
    pub context: AuthContext,
}
pub(crate) fn carried_stage_input(
    authenticated: Option<&AuthContext>,
) -> Result<CarriedStageInput, StageFailure> {
    let context = authenticated
        .cloned()
        .ok_or(AuthenticationFailure::Missing)?;
    Ok(CarriedStageInput { context })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AuthBackend {
    AuthKeyLookup,
    JwtKeys,
    JwtVerification,
    JwtTeamSelection,
    JwtDbTeams,
    Credential(CredentialStage),
    MasterKey,
    AuthHeaders,
    TrustedNetwork,
    AuthRequestPolicy,
    RequestBodySafety,
    JwtPermissions,
    AuthVirtualKeyRoutes,
    AuthRequestModels,
    AuthModelPatterns,
    AuthModelGrants,
    EntityModelAccess,
    AuthResourceGrants,
    AuthPricing,
    AuthTagBudgets,
    AuthKeyBudgets,
    AuthModelBudgets,
    TeamBudgetAdmission,
    AuthTenantBudgets,
    OrganizationRoutePolicy,
    AuthRoutePolicy,
    AuthOrgLookup,
    AuthEndUserIdentity,
    AuthEndUsers,
    AuthPolicySupport,
    ModelGrantIntersection,
    AuthContextSources,
    AuthCommonChecks,
    AuthAdmission,
    CentralAuthChecks,
    KeyContext,
}

// B052 owns the stage order; the JWT fetch runs before the master-key comparison, as in LiteLLM. The credential stages between the JWT lookup and the identity lookup each live in their own module.
pub(crate) const INSTALLED_STAGES: &[AuthBackend] = &[
    AuthBackend::JwtKeys,
    AuthBackend::JwtVerification,
    AuthBackend::JwtTeamSelection,
    AuthBackend::JwtDbTeams,
    AuthBackend::Credential(CredentialStage::BackendDispatch),
    AuthBackend::Credential(CredentialStage::CachedSessions),
    AuthBackend::Credential(CredentialStage::JwtKeyResolution),
    AuthBackend::Credential(CredentialStage::JwtProvisioning),
    AuthBackend::Credential(CredentialStage::JwtTeamAuthorization),
    AuthBackend::AuthKeyLookup,
    MasterKey,
    AuthBackend::TrustedNetwork,
    AuthBackend::AuthHeaders,
    AuthBackend::AuthRequestPolicy,
    AuthBackend::RequestBodySafety,
    AuthBackend::JwtPermissions,
    AuthBackend::AuthVirtualKeyRoutes,
    AuthBackend::AuthRequestModels,
    AuthBackend::AuthModelPatterns,
    AuthBackend::AuthModelGrants,
    AuthBackend::EntityModelAccess,
    AuthBackend::AuthResourceGrants,
    AuthBackend::AuthPricing,
    AuthBackend::AuthTagBudgets,
    AuthBackend::AuthKeyBudgets,
    AuthBackend::TeamBudgetAdmission,
    AuthBackend::OrganizationRoutePolicy,
    AuthBackend::AuthTenantBudgets,
    AuthBackend::AuthOrgLookup,
    AuthBackend::AuthEndUserIdentity,
    AuthBackend::AuthEndUsers,
    AuthBackend::AuthPolicySupport,
    AuthBackend::AuthContextSources,
    AuthBackend::ModelGrantIntersection,
    AuthBackend::AuthRoutePolicy,
    AuthBackend::AuthModelBudgets,
    AuthBackend::AuthCommonChecks,
    AuthBackend::AuthAdmission,
    AuthBackend::CentralAuthChecks,
    AuthBackend::KeyContext,
];

#[derive(Clone, Debug)]
pub enum StageInput {
    AuthKeyLookup(Box<KeyLookupStageInput>),
    AuthIdentity(Box<IdentityStageInput>),
    Authenticated(Box<AuthContext>),
    Credential(CredentialInput),
    JwtKeys(Box<JwtKeyStageInput>),
    JwtVerification(Box<JwtVerificationStageInput>),
    JwtTeamSelection(Box<JwtTeamSelectionStageInput>),
    JwtDbTeams(Box<JwtDbTeamsStageInput>),
    MasterKey(Option<SecretString>),
    TrustedNetwork(Box<TrustedNetworkStageInput>),
    AuthRequestPolicy(Box<AuthRequestPolicyStageInput>),
    RequestBodySafety(Box<RequestBodySafetyStageInput>),
    JwtPermissions(Box<jwt_permissions::JwtPermissionStageInput>),
    AuthVirtualKeyRoutes(Box<VirtualKeyRouteStageInput>),
    AuthRequestModels(Box<RequestModelStageInput>),
    AuthModelPatterns(Box<ModelPatternStageInput>),
    AuthModelGrants(Box<AgentModelGrantsStageInput>),
    EntityModelAccess(Box<EntityModelStageInput>),
    AuthResourceGrants(Box<ResourceGrantStageInput>),
    AuthPricing(Box<PricingStageInput>),
    AuthTagBudgets(Box<TagBudgetStageInput>),
    AuthKeyBudgets(Box<KeyBudgetStageInput>),
    AuthModelBudgets(Box<ModelBudgetStageInput>),
    TeamBudgetAdmission(Box<TeamBudgetStageInput>),
    AuthTenantBudgets(Box<TenantBudgetStageInput>),
    OrganizationRoutePolicy(Box<OrganizationPolicyStageInput>),
    AuthRoutePolicy(Box<RoutePolicyStageInput>),
    AuthOrgLookup(Box<OrgStageInput>),
    AuthEndUserIdentity(Box<EndUserIdentityStageInput>),
    AuthEndUsers(Box<EndUserStageInput>),
    AuthPolicySupport(Box<AuthPolicySupportStageInput>),
    ModelGrantIntersection(Box<GrantStageInput>),
    AuthContextSources(Box<RequestModelStageInput>),
    AuthCommonChecks(Box<CommonChecksStageInput>),
    AuthAdmission(Box<AuthAdmissionStageInput>),
    CentralAuthChecks(Box<CentralAuthChecksStageInput>),
    KeyContext(Box<KeyContextStageInput>),
}

#[rustfmt::skip] // the model stages share one arm, kept on one line to stay within clippy's line limit
pub(crate) fn stage_input(
    backend: AuthBackend,
    request: &Request<Body>,
    authenticated: Option<&AuthContext>,
    resolver: &Arc<RequestModelResolver>,
    body: Option<&Bytes>,
) -> Result<StageInput, StageFailure> {
    match backend {
        AuthBackend::AuthKeyLookup => Ok(auth_context_sources::key_lookup_stage_input(request)),
        AuthBackend::Credential(stage) => credential_stages::stage_input(stage, request, authenticated, body),
        MasterKey => Ok(authenticated.map_or_else(|| StageInput::MasterKey(extract_key(request.headers())), |context| StageInput::Authenticated(Box::new(context.clone())))),
        AuthBackend::AuthHeaders => auth_headers::stage_input(request, authenticated),
        AuthBackend::JwtKeys => Ok(jwt_keys::stage_input_for(request.headers(), request.extensions())),
        AuthBackend::JwtVerification => Ok(jwt_verification::stage_input_for(request.headers(), request.extensions())),
        AuthBackend::JwtTeamSelection => jwt_team_selection::stage_input(request, authenticated),
        AuthBackend::JwtDbTeams => jwt_db_teams::stage_input(request, authenticated),
        AuthBackend::TrustedNetwork => trusted_network::stage_input(request, authenticated),
        AuthBackend::AuthRequestPolicy => request_policy_stage_input(request, authenticated, body),
        AuthBackend::RequestBodySafety => body_safety_stage_input(request, authenticated, body),
        AuthBackend::JwtPermissions => jwt_permissions::stage_input(request, authenticated, body),
        AuthBackend::AuthVirtualKeyRoutes => virtual_key_route_stage_input(request, authenticated),
        AuthBackend::AuthRequestModels | AuthBackend::AuthModelPatterns => resolver_stage_input(backend, request, authenticated, resolver),
        AuthBackend::AuthContextSources => auth_context_sources::stage_input(request, authenticated, resolver, body),
        AuthBackend::AuthModelGrants => auth_model_grants::stage_input(request, authenticated),
        AuthBackend::EntityModelAccess => entity_model_access::stage_input(request, authenticated),
        AuthBackend::AuthResourceGrants => resource_grant_stage_input(request, authenticated),
        AuthBackend::AuthPricing => auth_pricing::stage_input(request, authenticated, body),
        AuthBackend::AuthTagBudgets => auth_tag_budgets::stage_input(request, authenticated),
        AuthBackend::AuthKeyBudgets => auth_key_budgets::stage_input(request, authenticated),
        AuthBackend::AuthModelBudgets => auth_model_budgets::stage(request, authenticated, body),
        AuthBackend::TeamBudgetAdmission => team_budget_admission::stage_input(request, authenticated),
        AuthBackend::AuthTenantBudgets => auth_tenant_budgets::stage(request, authenticated, body),
        AuthBackend::OrganizationRoutePolicy => org_route_stage_input(request, authenticated, body),
        AuthBackend::AuthRoutePolicy => route_policy_stage_input(request, authenticated, body),
        AuthBackend::AuthOrgLookup => auth_org_lookup::stage_input(request, authenticated),
        AuthBackend::AuthEndUserIdentity => end_user_identity_stage(request, authenticated, body),
        AuthBackend::AuthEndUsers => end_user_identity::budget_stage(request, authenticated, body),
        AuthBackend::AuthPolicySupport => auth_policy_support::stage(request, authenticated, body),
        AuthBackend::ModelGrantIntersection => model_grant_intersection::stage_input(request, authenticated),
        AuthBackend::AuthCommonChecks => auth_common_checks::stage_input(request, authenticated, body),
        AuthBackend::AuthAdmission => auth_admission::stage_input(request, authenticated, body),
        AuthBackend::CentralAuthChecks => central_auth_checks::stage_input(request, authenticated, body),
        AuthBackend::KeyContext => key_context::stage_input(request, authenticated, body),
    }
}

#[derive(Clone, Debug)]
pub struct RequestScope {
    pub route: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AdmissionLease;

pub trait BudgetAdmission {
    fn admit(
        &self,
        context: &AuthContext,
        scope: &RequestScope,
    ) -> Result<AdmissionLease, AuthError>;
}

pub mod credential_stages;
mod stage_dispatch;
mod tests;
