use crate::auth::auth_identity::{AuthContext, StageInput};
use crate::auth::failures::StageFailure;
use crate::error_body::AuthenticationFailure::Missing;

// the workspace denies multiple_inherent_impl, so the carried-context read lives on this trait
pub(crate) trait CarriedContext {
    fn carried_context(&self) -> Result<AuthContext, StageFailure>;
}

impl CarriedContext for StageInput {
    fn carried_context(&self) -> Result<AuthContext, StageFailure> {
        match self {
            Self::Authenticated(context) => Ok((**context).clone()),
            Self::AuthRequestModels(stage) => Ok(stage.context.clone()),
            Self::EntityModelAccess(stage) => Ok(stage.context.clone()),
            Self::AuthModelGrants(stage) => Ok(stage.context.clone()),
            Self::AuthPricing(stage) => Ok(stage.context.clone()),
            Self::AuthTagBudgets(stage) => Ok(stage.context.clone()),
            Self::AuthKeyBudgets(stage) => Ok(stage.context.clone()),
            Self::AuthModelBudgets(stage) => Ok(stage.context.clone()),
            Self::TeamBudgetAdmission(stage) => Ok(stage.context.clone()),
            Self::AuthTenantBudgets(stage) => Ok(stage.context.clone()),
            Self::AuthOrgLookup(stage) => Ok(stage.context.clone()),
            Self::AuthEndUserIdentity(stage) => Ok(stage.context.clone()),
            Self::AuthEndUsers(stage) => Ok(stage.context.clone()),
            Self::JwtDbTeams(stage) => Ok(stage.context.clone()),
            Self::ModelGrantIntersection(stage) => Ok(stage.context.clone()),
            Self::AuthCommonChecks(stage) => Ok(stage.context.clone()),
            Self::AuthAdmission(stage) => Ok(stage.context.clone()),
            Self::CentralAuthChecks(stage) => Ok(stage.context.clone()),
            Self::KeyContext(stage) => Ok(stage.context.clone()),
            Self::AuthKeyLookup(_)
            | Self::AuthIdentity(_)
            | Self::AuthBackendDispatch(_)
            | Self::AuthCachedSessions(_)
            | Self::JwtKeys(_)
            | Self::JwtTeamSelection(_)
            | Self::AuthContextSources(_)
            | Self::JwtVerification(_)
            | Self::JwtPermissions(_)
            | Self::MasterKey(_)
            | Self::TrustedNetwork(_)
            | Self::AuthRequestPolicy(_)
            | Self::RequestBodySafety(_)
            | Self::AuthVirtualKeyRoutes(_)
            | Self::AuthModelPatterns(_)
            | Self::AuthResourceGrants(_)
            | Self::OrganizationRoutePolicy(_)
            | Self::AuthRoutePolicy(_)
            | Self::AuthPolicySupport(_) => Err(StageFailure::from(Missing)),
        }
    }
}
