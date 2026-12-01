use std::future::{Future, ready};
use std::pin::Pin;
use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::http::Request;
use betterlite_auth::auth_request_models::catalog::RequestModelResolver;
use secrecy::SecretString;

use super::AuthBackend::{MasterKey, TeamBudgetAdmission};
use super::StageInput::{AuthIdentity, AuthKeyLookup, Authenticated};
use super::{AuthBackend, AuthContext, StageFailure, StageInput};
use crate::auth::auth_admission;
use crate::auth::auth_common_checks;
use crate::auth::auth_context_sources;
use crate::auth::auth_headers;
use crate::auth::auth_key_lookup;
use crate::auth::auth_model_grants;
use crate::auth::auth_model_patterns::run_stage;
use crate::auth::auth_org_lookup;
use crate::auth::auth_policy_support;
use crate::auth::auth_pricing;
use crate::auth::auth_request_policy;
use crate::auth::auth_request_policy::stage_input as request_policy_stage_input;
use crate::auth::auth_resource_grants;
use crate::auth::auth_resource_grants::stage_input as resource_grant_stage_input;
use crate::auth::auth_route_policy;
use crate::auth::auth_route_policy::stage_input as route_policy_stage_input;
use crate::auth::carried_context::CarriedContext as _;
use crate::auth::central_auth_checks;
use crate::auth::end_user_identity::stage_input as end_user_identity_stage;
use crate::auth::end_user_identity::{self, EndUserIdentityStageInput};
use crate::auth::entity_model_access;
use crate::auth::identity_store;
use crate::auth::jwt_db_teams;
use crate::auth::jwt_keys;
use crate::auth::jwt_permissions;
use crate::auth::jwt_team_selection;
use crate::auth::jwt_verification;
use crate::auth::key_context;
use crate::auth::master_key_stage;
use crate::auth::model_grant_intersection::{self, GrantStageInput};
use crate::auth::organization_route_policy;
use crate::auth::organization_route_policy::stage_input as org_route_stage_input;
use crate::auth::request_body_safety;
use crate::auth::request_body_safety::stage_input as body_safety_stage_input;
use crate::auth::resolver_stage_input;
use crate::auth::trusted_network;
use crate::auth::virtual_key_routes;
use crate::auth::virtual_key_routes::stage_input as virtual_key_route_stage_input;
use crate::auth::{
    auth_key_budgets, auth_model_budgets, auth_tag_budgets, auth_tenant_budgets,
    team_budget_admission,
};
use crate::error_body::AuthenticationFailure::Missing;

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
            | Self::AuthRequestModels(_) | Self::AuthModelPatterns(_) | Self::AuthContextSources(_) | Self::AuthModelGrants(_) | Self::EntityModelAccess(_)
            | Self::AuthResourceGrants(_) | Self::AuthPricing(_) | Self::OrganizationRoutePolicy(_) | Self::AuthRoutePolicy(_)
            | Self::AuthOrgLookup(_) | Self::AuthEndUserIdentity(_) | Self::AuthEndUsers(_) | Self::AuthPolicySupport(_)
            | Self::ModelGrantIntersection(_) | Self::AuthCommonChecks(_) | Self::AuthAdmission(_) | Self::CentralAuthChecks(_)
            | Self::KeyContext(_)) => Ok(other),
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
            Self::AuthContextSources(_) => AuthBackend::AuthContextSources,
            Self::AuthCommonChecks(_) => AuthBackend::AuthCommonChecks,
            Self::AuthAdmission(_) => AuthBackend::AuthAdmission,
            Self::CentralAuthChecks(_) => AuthBackend::CentralAuthChecks,
            Self::KeyContext(_) => AuthBackend::KeyContext,
        }
    }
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
        AuthBackend::MasterKey => Ok(auth_key_lookup::master_stage_input(request, authenticated)),
        AuthBackend::AuthHeaders => auth_headers::stage_input(request, authenticated),
        AuthBackend::JwtKeys => Ok(jwt_keys::stage_input(request)),
        AuthBackend::JwtVerification => Ok(jwt_verification::stage_input(request)),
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
        TeamBudgetAdmission => team_budget_admission::stage_input(request, authenticated),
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

// the stage prefetch a stage module returns, erased so the one match below stays one arm per stage
type StagePrefetch = Pin<Box<dyn Future<Output = Result<StageInput, StageFailure>> + Send>>;

// stage_input cannot await while holding the request borrow (Request<Body> is Send but not Sync), so the caller awaits the stage prefetch on the owned input
#[rustfmt::skip] // every arm stays one line to keep the match within clippy's line limit
pub(crate) fn prefetch_stage(input: StageInput) -> StagePrefetch {
    match input {
        StageInput::AuthKeyLookup(stage) => Box::pin(auth_key_lookup::prefetch(*stage)),
        StageInput::AuthIdentity(stage) => Box::pin(identity_store::prefetch(*stage)),
        StageInput::JwtKeys(stage) => Box::pin(jwt_keys::prefetched(*stage)),
        StageInput::JwtVerification(stage) => Box::pin(jwt_verification::prefetched(*stage)),
        StageInput::JwtTeamSelection(stage) => Box::pin(jwt_team_selection::prefetched(stage)),
        StageInput::JwtDbTeams(stage) => Box::pin(jwt_db_teams::prefetched(stage)),
        StageInput::AuthOrgLookup(stage) => Box::pin(auth_org_lookup::prefetched(stage)),
        StageInput::AuthEndUserIdentity(stage) => Box::pin(StageInput::prefetch_end_user_identity(stage)),
        StageInput::AuthEndUsers(stage) => Box::pin(end_user_identity::prefetch_budget(stage)),
        StageInput::ModelGrantIntersection(stage) => Box::pin(StageInput::prefetch_model_grants(stage)),
        StageInput::AuthModelGrants(stage) => Box::pin(auth_model_grants::prefetched(stage)),
        StageInput::EntityModelAccess(stage) => Box::pin(entity_model_access::prefetched(stage)),
        StageInput::AuthPricing(stage) => Box::pin(auth_pricing::prefetched(stage)),
        StageInput::AuthCommonChecks(stage) => Box::pin(auth_common_checks::prefetched(stage)),
        StageInput::AuthAdmission(stage) => Box::pin(auth_admission::prefetched(stage)),
        StageInput::CentralAuthChecks(stage) => Box::pin(central_auth_checks::prefetched(stage)),
        StageInput::KeyContext(stage) => Box::pin(key_context::prefetched(stage)),
        budget @ (StageInput::AuthTagBudgets(_)
        | StageInput::AuthKeyBudgets(_)
        | StageInput::AuthModelBudgets(_)
        | StageInput::TeamBudgetAdmission(_)
        | StageInput::AuthTenantBudgets(_)) => Box::pin(budget.prefetch_budget()),
        other @ (StageInput::Authenticated(_)
        | StageInput::MasterKey(_)
        | StageInput::TrustedNetwork(_)
        | StageInput::AuthRequestPolicy(_)
        | StageInput::RequestBodySafety(_)
        | StageInput::JwtPermissions(_)
        | StageInput::AuthVirtualKeyRoutes(_)
        | StageInput::AuthRequestModels(_)
        | StageInput::AuthModelPatterns(_)
        | StageInput::AuthContextSources(_)
        | StageInput::AuthResourceGrants(_)
        | StageInput::OrganizationRoutePolicy(_)
        | StageInput::AuthPolicySupport(_)
        | StageInput::AuthRoutePolicy(_)) => Box::pin(ready(Ok(other))),
    }
}

// the master key stage forwards the identity key lookup already read, and the auth headers stage performs its check while its input is built; no other stage runs another stage's input
fn require_backend(backend: AuthBackend, input: &StageInput) -> Result<&StageInput, StageFailure> {
    let key_pass_through = backend == MasterKey && matches!(input, Authenticated(_));
    let headers_pass_through =
        backend == AuthBackend::AuthHeaders && matches!(input, Authenticated(_));
    if backend == input.backend() || key_pass_through || headers_pass_through {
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
        StageInput::MasterKey(presented) => Ok(master_key_stage(presented.as_ref(), master_key)?),
        StageInput::TrustedNetwork(stage) => trusted_network::run_stage(stage),
        StageInput::AuthRequestPolicy(stage) => auth_request_policy::run_stage(stage),
        StageInput::RequestBodySafety(stage) => request_body_safety::run_stage(stage),
        StageInput::JwtPermissions(stage) => jwt_permissions::run_stage(stage),
        StageInput::AuthVirtualKeyRoutes(stage) => virtual_key_routes::run_stage(stage),
        StageInput::AuthModelPatterns(stage) => run_stage(stage).map_err(StageFailure::from),
        StageInput::AuthContextSources(stage) => auth_context_sources::run_stage(stage),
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
        | StageInput::ModelGrantIntersection(_)
        | StageInput::AuthCommonChecks(_)
        | StageInput::AuthAdmission(_)
        | StageInput::CentralAuthChecks(_)
        | StageInput::KeyContext(_)) => carried.carried_context(),
    }
}
