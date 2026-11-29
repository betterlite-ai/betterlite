use betterlite_auth::auth_identity::errors::AuthError;
use betterlite_auth::auth_identity::records::Principal;
use secrecy::SecretString;

use self::{
    AuthBackend::MasterKey, StageInput::AuthIdentity, StageInput::AuthKeyLookup,
    StageInput::Authenticated,
};
use crate::auth::auth_end_users::EndUserStageInput;
use crate::auth::auth_key_budgets::KeyBudgetStageInput;
use crate::auth::auth_key_lookup;
use crate::auth::auth_key_lookup::KeyLookupStageInput;
use crate::auth::auth_model_budgets::ModelBudgetStageInput;
use crate::auth::auth_model_grants::AgentModelGrantsStageInput;
use crate::auth::auth_model_patterns::{ModelPatternStageInput, run_stage};
use crate::auth::auth_org_lookup::OrgStageInput;
use crate::auth::auth_policy_support::{self, AuthPolicySupportStageInput};
use crate::auth::auth_pricing::PricingStageInput;
use crate::auth::auth_request_models::RequestModelStageInput;
use crate::auth::auth_request_policy::{self, AuthRequestPolicyStageInput};
use crate::auth::auth_resource_grants::{self, ResourceGrantStageInput};
use crate::auth::auth_route_policy::{self, RoutePolicyStageInput};
use crate::auth::auth_tag_budgets::TagBudgetStageInput;
use crate::auth::auth_tenant_budgets::TenantBudgetStageInput;
use crate::auth::carried_context::CarriedContext as _;
use crate::auth::end_user_identity::{self, EndUserIdentityStageInput};
use crate::auth::entity_model_access::EntityModelStageInput;
pub(crate) use crate::auth::failures::StageFailure;
use crate::auth::identity_store::IdentityStageInput;
use crate::auth::jwt_db_teams::JwtDbTeamsStageInput;
use crate::auth::jwt_keys::{self, JwtKeyStageInput};
use crate::auth::jwt_permissions;
use crate::auth::jwt_team_selection::{self, JwtTeamSelectionStageInput};
use crate::auth::jwt_verification::{self, JwtVerificationStageInput};
use crate::auth::master_key_stage;
use crate::auth::model_grant_intersection::{self, GrantStageInput};
use crate::auth::organization_route_policy::{self, OrganizationPolicyStageInput};
use crate::auth::request_body_safety::{self, RequestBodySafetyStageInput};
use crate::auth::team_budget_admission::TeamBudgetStageInput;
use crate::auth::trusted_network::{self, TrustedNetworkStageInput};
use crate::auth::virtual_key_routes::{self, VirtualKeyRouteStageInput};
use crate::auth::{
    auth_key_budgets, auth_model_budgets, auth_tag_budgets, auth_tenant_budgets,
    team_budget_admission,
};
use crate::error_body::AuthenticationFailure::Missing;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AuthBackend {
    AuthKeyLookup,
    JwtKeys,
    JwtVerification,
    JwtTeamSelection,
    JwtDbTeams,
    MasterKey,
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
    AuthBackend::ModelGrantIntersection,
    AuthBackend::AuthRoutePolicy,
    AuthBackend::AuthModelBudgets,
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
}

#[derive(Clone, Debug)]
pub struct AuthContext {
    pub principal: Principal,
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

impl StageInput {
    // the prefetch reads the cache, database and router, so the caller awaits it on the owned input
    pub(crate) async fn prefetch_model_grants(
        stage: Box<GrantStageInput>,
    ) -> Result<Self, StageFailure> {
        model_grant_intersection::prefetch(&stage)
            .await
            .map_err(StageFailure::ModelGrants)?;
        Ok(Self::ModelGrantIntersection(stage))
    }

    #[rustfmt::skip] // the budget stages read their limits before dispatch; the closing match names every variant so a new stage cannot pass through
    pub(crate) async fn prefetch_budget(self) -> Result<Self, StageFailure> {
        if let Self::AuthTagBudgets(stage) = self { return auth_tag_budgets::prefetched(stage).await; }
        if let Self::AuthKeyBudgets(stage) = self { return auth_key_budgets::prefetched(stage).await; }
        if let Self::AuthModelBudgets(stage) = self { return auth_model_budgets::prefetched(stage).await; }
        if let Self::TeamBudgetAdmission(stage) = self { return team_budget_admission::prefetched(stage).await; }
        if let Self::AuthTenantBudgets(stage) = self { return auth_tenant_budgets::prefetched(stage).await; }
        match self {
            budget @ (Self::AuthTagBudgets(_) | Self::AuthKeyBudgets(_) | Self::AuthModelBudgets(_) | Self::TeamBudgetAdmission(_) | Self::AuthTenantBudgets(_)) => Ok(budget),
            other @ (Self::AuthKeyLookup(_) | Self::AuthIdentity(_) | Self::Authenticated(_) | Self::JwtKeys(_) | Self::JwtVerification(_) | Self::JwtTeamSelection(_) | Self::JwtDbTeams(_) | Self::MasterKey(_)
            | Self::TrustedNetwork(_) | Self::AuthRequestPolicy(_) | Self::RequestBodySafety(_) | Self::JwtPermissions(_) | Self::AuthVirtualKeyRoutes(_)
            | Self::AuthRequestModels(_) | Self::AuthModelPatterns(_) | Self::AuthModelGrants(_) | Self::EntityModelAccess(_)
            | Self::AuthResourceGrants(_) | Self::AuthPricing(_) | Self::OrganizationRoutePolicy(_) | Self::AuthRoutePolicy(_)
            | Self::AuthOrgLookup(_) | Self::AuthEndUserIdentity(_) | Self::AuthEndUsers(_) | Self::AuthPolicySupport(_)
            | Self::ModelGrantIntersection(_)) => Ok(other),
        }
    }

    // the identity stage's id validation is async, so the caller awaits it on the owned input
    pub(crate) async fn prefetch_end_user_identity(
        mut stage: Box<EndUserIdentityStageInput>,
    ) -> Result<Self, StageFailure> {
        end_user_identity::prefetch(&mut stage)
            .await
            .map_err(StageFailure::EndUserIdentity)?;
        Ok(Self::AuthEndUserIdentity(stage))
    }

    const fn backend(&self) -> AuthBackend {
        match self {
            Self::AuthKeyLookup(_) | Self::AuthIdentity(_) | Self::Authenticated(_) => {
                AuthBackend::AuthKeyLookup
            }
            Self::JwtKeys(_) => AuthBackend::JwtKeys,
            Self::JwtVerification(_) => AuthBackend::JwtVerification,
            Self::JwtTeamSelection(_) => AuthBackend::JwtTeamSelection,
            Self::JwtDbTeams(_) => AuthBackend::JwtDbTeams,
            Self::MasterKey(_) => MasterKey,
            Self::TrustedNetwork(_) => AuthBackend::TrustedNetwork,
            Self::AuthRequestPolicy(_) => AuthBackend::AuthRequestPolicy,
            Self::RequestBodySafety(_) => AuthBackend::RequestBodySafety,
            Self::JwtPermissions(_) => AuthBackend::JwtPermissions,
            Self::AuthVirtualKeyRoutes(_) => AuthBackend::AuthVirtualKeyRoutes,
            Self::AuthRequestModels(_) => AuthBackend::AuthRequestModels,
            Self::AuthModelPatterns(_) => AuthBackend::AuthModelPatterns,
            Self::EntityModelAccess(_) => AuthBackend::EntityModelAccess,
            Self::AuthModelGrants(_) => AuthBackend::AuthModelGrants,
            Self::AuthResourceGrants(_) => AuthBackend::AuthResourceGrants,
            Self::AuthPricing(_) => AuthBackend::AuthPricing,
            Self::AuthTagBudgets(_) => AuthBackend::AuthTagBudgets,
            Self::AuthKeyBudgets(_) => AuthBackend::AuthKeyBudgets,
            Self::AuthModelBudgets(_) => AuthBackend::AuthModelBudgets,
            Self::TeamBudgetAdmission(_) => AuthBackend::TeamBudgetAdmission,
            Self::AuthTenantBudgets(_) => AuthBackend::AuthTenantBudgets,
            Self::OrganizationRoutePolicy(_) => AuthBackend::OrganizationRoutePolicy,
            Self::AuthRoutePolicy(_) => AuthBackend::AuthRoutePolicy,
            Self::AuthOrgLookup(_) => AuthBackend::AuthOrgLookup,
            Self::AuthEndUserIdentity(_) => AuthBackend::AuthEndUserIdentity,
            Self::AuthEndUsers(_) => AuthBackend::AuthEndUsers,
            Self::AuthPolicySupport(_) => AuthBackend::AuthPolicySupport,
            Self::ModelGrantIntersection(_) => AuthBackend::ModelGrantIntersection,
        }
    }
}

// the master key stage forwards the identity key lookup already read; no other stage runs another stage's input
fn require_backend(backend: AuthBackend, input: &StageInput) -> Result<&StageInput, StageFailure> {
    let key_pass_through = backend == MasterKey && matches!(input, Authenticated(_));
    if backend == input.backend() || key_pass_through {
        return Ok(input);
    }
    Err(StageFailure::from(Missing))
}

pub(crate) fn dispatch(
    backend: AuthBackend,
    input: &StageInput,
    master_key: &SecretString,
) -> Result<AuthContext, StageFailure> {
    match require_backend(backend, input)? {
        AuthKeyLookup(_) | AuthIdentity(_) => Err(StageFailure::from(Missing)),
        StageInput::JwtKeys(_) => jwt_keys::run_stage(input),
        StageInput::JwtVerification(_) => jwt_verification::run_stage(input),
        StageInput::JwtTeamSelection(stage) => jwt_team_selection::run_stage(stage),
        StageInput::JwtDbTeams(stage) => Ok(stage.context.clone()),
        StageInput::MasterKey(_) => master_key_stage(input, master_key).map_err(StageFailure::from),
        StageInput::TrustedNetwork(stage) => trusted_network::run_stage(stage),
        StageInput::AuthRequestPolicy(stage) => auth_request_policy::run_stage(stage),
        StageInput::RequestBodySafety(stage) => request_body_safety::run_stage(stage),
        StageInput::JwtPermissions(stage) => jwt_permissions::run_stage(stage),
        StageInput::AuthVirtualKeyRoutes(stage) => virtual_key_routes::run_stage(stage),
        StageInput::AuthModelPatterns(stage) => run_stage(stage).map_err(StageFailure::from),
        StageInput::AuthResourceGrants(stage) => auth_resource_grants::run_stage(stage),
        StageInput::OrganizationRoutePolicy(stage) => organization_route_policy::run_stage(stage),
        StageInput::AuthRoutePolicy(stage) => auth_route_policy::run_stage(stage),
        StageInput::AuthPolicySupport(stage) => auth_policy_support::run_stage(stage),
        carried @ (Authenticated(_)
        | StageInput::AuthRequestModels(_)
        | StageInput::EntityModelAccess(_)
        | StageInput::AuthModelGrants(_)
        | StageInput::AuthPricing(_)
        | StageInput::AuthTagBudgets(_)
        | StageInput::AuthKeyBudgets(_)
        | StageInput::AuthModelBudgets(_)
        | StageInput::TeamBudgetAdmission(_)
        | StageInput::AuthTenantBudgets(_)
        | StageInput::AuthOrgLookup(_)
        | StageInput::AuthEndUserIdentity(_)
        | StageInput::AuthEndUsers(_)
        | StageInput::ModelGrantIntersection(_)) => carried.carried_context(),
    }
}

// ast-grep-ignore: no-one-line-functions - B10171 cannot change auth.rs, whose master stage takes Option
pub(crate) fn master_key_context(
    presented: Option<&SecretString>,
    master_key: &SecretString,
) -> Option<AuthContext> {
    auth_key_lookup::master_key_context(presented, master_key).unwrap_or_default()
}

mod tests;
