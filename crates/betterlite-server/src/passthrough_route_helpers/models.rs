use std::collections::BTreeSet;

use betterlite_models::catalog::ModelCatalog;
use betterlite_models::decisions::Json;
use betterlite_models::identity::explicit_prefix::{
    PrefixClassification, PrefixClassificationInput, classify_prefix,
};
use betterlite_models::model_registration::JsonObject;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::model_catalog_lookup::error::LookupError;
use betterlite_router::model_catalog_lookup::lookup::CatalogLookup;

// Router.get_model_list(model_name=group, team_id=None), as the one lookup models_served_by_group makes
pub trait RouterModels {
    fn group_deployments(&self, group: &str) -> Result<Vec<DeploymentSpec>, LookupError>;
}

impl RouterModels for CatalogLookup<'_> {
    fn group_deployments(&self, group: &str) -> Result<Vec<DeploymentSpec>, LookupError> {
        self.get_model_list(Some(group), None)
    }
}

// _deployment_model_name: get_llm_provider over the stored params, whose first result is the model without the provider it resolves
#[must_use]
pub fn deployment_model_name(litellm_params: &JsonObject) -> String {
    let raw_model = model_text(litellm_params);
    let classification = classify_prefix(&PrefixClassificationInput {
        model: raw_model,
        custom_llm_provider: declared_provider(litellm_params),
        configured_model_names: &BTreeSet::new(),
        catalog: &ModelCatalog::default(),
    });
    match classification {
        PrefixClassification::ExplicitProvider { model, .. }
        | PrefixClassification::NonOpenaiAzure { model }
        | PrefixClassification::OpenRouterNative { model }
        | PrefixClassification::OpenRouterNested { model } => model,
        // no mapped provider is get_llm_provider's BadRequestError, and _deployment_model_name answers with the raw model
        PrefixClassification::Unresolved { .. } => raw_model.to_owned(),
    }
}

// _models_served_by_group: the model each deployment of the group resolves to, as a set
pub fn models_served_by_group(
    router: &dyn RouterModels,
    group: &str,
) -> Result<BTreeSet<String>, LookupError> {
    let mut served = BTreeSet::new();
    for deployment in router.group_deployments(group)? {
        served.insert(deployment_model_name(&deployment.litellm_params));
    }
    Ok(served)
}

fn model_text(litellm_params: &JsonObject) -> &str {
    match litellm_params.get("model") {
        Some(Json::Text(model)) => model.as_str(),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => "",
    }
}

fn declared_provider(litellm_params: &JsonObject) -> Option<&str> {
    match litellm_params.get("custom_llm_provider") {
        Some(Json::Text(provider)) => Some(provider.as_str()),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => None,
    }
}
