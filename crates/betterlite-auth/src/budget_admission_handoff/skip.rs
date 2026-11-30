use crate::auth_context_sources::context::{ModelContext, get_model_from_request_context};
use crate::auth_pricing::catalog::PricingCatalog;
use crate::auth_pricing::zero_cost::is_model_cost_zero;
use crate::auth_request_models::RequestedModels;
use crate::auth_request_models::catalog::{CatalogError, Collaborators};
use crate::resolved_key::auth::UserAPIKeyAuth;

#[derive(Debug, thiserror::Error)]
pub enum SkipError {
    #[error(transparent)]
    Model(#[from] CatalogError),
}

// user_api_key_auth_obj.team_id: the team _should_skip_budget_checks resolves the model under
#[must_use]
pub fn token_team_id(token: &UserAPIKeyAuth) -> Option<String> {
    token.view.token.team_id.clone()
}

// _should_skip_budget_checks: only a request that names a model, with a router to price it, can skip;
// a free model skips, everything else reserves.
pub fn should_skip_budget_checks(
    context: &ModelContext<'_>,
    collaborators: &Collaborators<'_>,
    router: Option<&dyn PricingCatalog>,
) -> Result<bool, SkipError> {
    let model = get_model_from_request_context(context, collaborators)?;
    if matches!(model, RequestedModels::None) || router.is_none() {
        return Ok(false);
    }
    Ok(is_model_cost_zero(&model, router))
}
