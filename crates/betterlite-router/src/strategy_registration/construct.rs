use std::sync::Arc;

use betterlite_config::sections::semantic_router as semantic_section;
use indexmap::IndexMap;
use tokio_util::task::TaskTracker;

use super::Ports;
use super::declarations::{CatalogFacts, MarkerDeployment, QualityDeclaration};
use super::error::RegistrationError;
use super::registry::SemanticEntry;
use crate::adaptive_classification::config::AdaptiveRouterConfig;
use crate::adaptive_selection::AdaptiveSelection;
use crate::quality_router::QualityRouter;
use crate::semantic_router::service::{AutoRouter, AutoRouterSettings, RouteEmbedder};

// init_auto_router_deployment checks the three keys in this order before AutoRouter reads its routes
pub(super) fn semantic<E>(
    ports: &Ports<E>,
    declared: &semantic_section::Deployment,
) -> Result<SemanticEntry<E>, RegistrationError>
where
    E: RouteEmbedder + 'static,
{
    if declared.config_path.is_none() && declared.config_json.is_none() {
        return Err(RegistrationError::MissingRouteConfig);
    }
    let Some(default_model) = declared.default_model.clone() else {
        return Err(RegistrationError::MissingRouteDefault);
    };
    let Some(embedding_model) = declared.embedding_model.clone() else {
        return Err(RegistrationError::MissingEmbeddingModel);
    };
    let tasks = TaskTracker::new();
    let settings = AutoRouterSettings {
        config_path: declared.config_path.clone(),
        config_json: declared.config_json.clone(),
        default_model,
        embedding_model,
        max_input_chars: declared.max_input_chars,
    };
    let router = AutoRouter::new(settings, Arc::clone(&ports.embedder), tasks.clone())?;
    Ok(SemanticEntry { router, tasks })
}

// init_quality_router_deployment: the deployment's default model, else the config's, else an error
pub(super) fn quality(
    model_name: &str,
    declared: &QualityDeclaration,
    facts: &CatalogFacts,
) -> Result<QualityRouter, RegistrationError> {
    let configured = declared.config.as_ref();
    let default_model = declared
        .default_model
        .as_deref()
        .or_else(|| configured.and_then(|config| config.default_model.as_deref()))
        .ok_or(RegistrationError::MissingQualityDefault)?;
    QualityRouter::new(model_name, configured, Some(default_model), &facts.quality)
        .map_err(RegistrationError::from)
}

// init_adaptive_router_deployment: priors and prices from the first deployment of each available model
pub(super) fn adaptive<E>(
    ports: &Ports<E>,
    deployment: &MarkerDeployment,
    declared_config: Option<&AdaptiveRouterConfig>,
    facts: &CatalogFacts,
) -> Result<AdaptiveSelection, RegistrationError>
where
    E: RouteEmbedder + 'static,
{
    let config = declared_config.ok_or(RegistrationError::MissingAdaptiveConfig)?;
    let mut preferences = IndexMap::new();
    let mut costs = IndexMap::new();
    for name in &config.available_models {
        let Some(first) = facts.models.iter().find(|fact| fact.model_name == *name) else {
            continue;
        };
        if let Some(declared) = &first.preferences {
            preferences.insert(name.clone(), declared.clone());
        }
        // model_info is where LiteLLM usually prices a model, and litellm_params wins when both are set
        if let Some(cost) = first.params_cost.or(first.info_cost) {
            costs.insert(name.clone(), cost);
        }
    }
    let router_name = deployment.key.model_name.clone();
    let models = config.available_models.len();
    let selection =
        AdaptiveSelection::new(router_name, config, &preferences, &costs, (ports.sampler)())?;
    tracing::info!(
        "AdaptiveRouter[{}] initialized with {models} models",
        deployment.key.model_name
    );
    Ok(selection)
}
