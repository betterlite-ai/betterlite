use betterlite_auth::auth_identity::errors::AuthError;
pub(crate) use betterlite_server_base::auth_context::AuthContext;
use secrecy::SecretString;

use self::AuthBackend::MasterKey;
pub(crate) use self::stage_dispatch::{dispatch, resolver_for, resolver_stage_input};
use crate::auth::auth_admission::rule::AuthAdmissionStageInput;
use crate::auth::auth_common_checks::rule::CommonChecksStageInput;
use crate::auth::auth_end_users::EndUserStageInput;
use crate::auth::auth_key_budgets::KeyBudgetStageInput;
use crate::auth::auth_key_lookup::KeyLookupStageInput;
use crate::auth::auth_model_budgets::ModelBudgetStageInput;
use crate::auth::auth_model_grants::AgentModelGrantsStageInput;
use crate::auth::auth_model_patterns::ModelPatternStageInput;
use crate::auth::auth_org_lookup::OrgStageInput;
use crate::auth::auth_policy_support::AuthPolicySupportStageInput;
use crate::auth::auth_pricing::PricingStageInput;
use crate::auth::auth_request_models::RequestModelStageInput;
use crate::auth::auth_request_policy::AuthRequestPolicyStageInput;
use crate::auth::auth_resource_grants::ResourceGrantStageInput;
use crate::auth::auth_route_policy::RoutePolicyStageInput;
use crate::auth::auth_tag_budgets::TagBudgetStageInput;
use crate::auth::auth_tenant_budgets::TenantBudgetStageInput;
use crate::auth::central_auth_checks::rule::CentralAuthChecksStageInput;
use crate::auth::end_user_identity::EndUserIdentityStageInput;
use crate::auth::entity_model_access::EntityModelStageInput;
pub(crate) use crate::auth::failures::StageFailure;
use crate::auth::identity_store::IdentityStageInput;
use crate::auth::jwt_db_teams::JwtDbTeamsStageInput;
use crate::auth::jwt_keys::JwtKeyStageInput;
use crate::auth::jwt_permissions;
use crate::auth::jwt_team_selection::JwtTeamSelectionStageInput;
use crate::auth::jwt_verification::JwtVerificationStageInput;
use crate::auth::key_context::KeyContextStageInput;
use crate::auth::model_grant_intersection::GrantStageInput;
use crate::auth::organization_route_policy::OrganizationPolicyStageInput;
use crate::auth::request_body_safety::RequestBodySafetyStageInput;
use crate::auth::team_budget_admission::TeamBudgetStageInput;
use crate::auth::trusted_network::TrustedNetworkStageInput;
use crate::auth::virtual_key_routes::VirtualKeyRouteStageInput;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AuthBackend {
    AuthKeyLookup,
    JwtKeys,
    JwtVerification,
    JwtTeamSelection,
    JwtDbTeams,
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

// B052 owns the stage order; the JWT fetch runs before the master-key comparison, as in LiteLLM.
pub(crate) const INSTALLED_STAGES: &[AuthBackend] = &[
    AuthBackend::JwtKeys,
    AuthBackend::JwtVerification,
    AuthBackend::JwtTeamSelection,
    AuthBackend::JwtDbTeams,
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

mod stage_dispatch;
mod tests;
