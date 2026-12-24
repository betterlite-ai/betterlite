use std::sync::Arc;

use axum::{body::Body, http::Request};
use betterlite_auth::auth_context_sources::context::context_failure;
use betterlite_auth::auth_model_patterns::pattern::{
    CatalogProviderInference, IdentifiedModel, ProviderInference,
};
use betterlite_models::catalog::ModelCatalog;

use super::AdmissionFacts;
use crate::api::file_content_route::catalog::ConfigCatalog;
use crate::auth::auth_context_sources::model_stage_input;
use crate::auth::auth_identity::StageFailure;
use crate::auth::auth_request_models::resolve;
use crate::auth::entity_model_access::EntityModelRule;
use crate::state::ServerState;
use crate::state::central_auth_checks::CentralPorts;
use crate::state::central_auth_checks::fetches::now;
use crate::state::entity_model_access::content::view::access_view;

#[derive(Debug)]
struct BundledProvider(Arc<ModelCatalog>);

impl ProviderInference for BundledProvider {
    fn identify(&self, model: &str) -> Option<IdentifiedModel> {
        CatalogProviderInference {
            catalog: Some(&self.0),
        }
        .identify(model)
    }
}

// LiteLLM enforces the key's models list before the admission; the registered stage does it once the rule exists
pub(super) fn install_key_model_rule(
    request: &mut Request<Body>,
    state: &Arc<ServerState>,
    ports: &Arc<CentralPorts>,
    facts: &AdmissionFacts<'_>,
) -> Result<(), StageFailure> {
    if request.extensions().get::<Arc<EntityModelRule>>().is_some() {
        return Ok(());
    }
    let model = resolve(&model_stage_input(
        request,
        facts.context.clone(),
        &state.auth_request_models.resolver,
    ))
    .map_err(|error| StageFailure::EntityModelAccess(Box::new(context_failure(&error))))?;
    let view = access_view::<ConfigCatalog>(None, &state.config)
        .map_err(StageFailure::EntityModelAccess)?;
    let provider = BundledProvider(Arc::clone(&state.shared.model_cost.load().catalog));
    request.extensions_mut().insert(Arc::new(EntityModelRule {
        key: Some(facts.token.clone()),
        user: None,
        org: None,
        model,
        view: Some(Arc::new(view)),
        provider: Some(Arc::new(provider)),
        global_model_aliases: state.config.sections.pre_call.model_alias_map.clone(),
        teams: Some(Arc::clone(&ports.team_lookup)),
        projects: Some(Arc::clone(&ports.org)),
        member_checks: Arc::clone(&ports.member_checks),
        now,
    }));
    Ok(())
}
