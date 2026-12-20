use crate::auth_context_sources::context::{ModelContext, get_model_from_request_context};
use crate::auth_pricing::catalog::PricingCatalog;
use crate::auth_pricing::zero_cost::is_model_cost_zero;
use crate::auth_request_models::RequestedModels;
use crate::auth_request_models::catalog::{CatalogError, Collaborators};

#[derive(Debug, thiserror::Error)]
pub enum SkipError {
    #[error(transparent)]
    Model(#[from] CatalogError),
}

// _should_skip_budget_checks: only a named model with a router to price it can skip, and only when it is free
pub fn should_skip_budget_checks(
    context: &ModelContext<'_>,
    collaborators: &Collaborators<'_>,
    router: Option<&dyn PricingCatalog>,
) -> Result<bool, SkipError> {
    let model = get_model_from_request_context(context, collaborators)?;
    if matches!(model, RequestedModels::None) {
        return Ok(false);
    }
    let Some(catalog) = router else {
        return Ok(false);
    };
    Ok(is_model_cost_zero(&model, Some(catalog)))
}
