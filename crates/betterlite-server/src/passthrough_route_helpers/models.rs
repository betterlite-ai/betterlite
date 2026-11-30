use std::collections::BTreeSet;

use betterlite_models::catalog::ModelCatalog;
use betterlite_models::decisions::Json;
use betterlite_models::lookup::resolve::split_model;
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

// _deployment_model_name: get_llm_provider over the stored params, which drops the provider prefix it names
pub fn deployment_model_name(litellm_params: &JsonObject) -> String {
    let catalog = ModelCatalog::default();
    let model = model_text(litellm_params);
    // a declared provider is prepended when the model does not already name it, as get_llm_provider does
    let canonical = match declared_provider(litellm_params) {
        Some(provider) if model.split('/').next() != Some(provider) => {
            format!("{provider}/{model}")
        }
        Some(_) | None => model.to_owned(),
    };
    let split = split_model(&catalog, &canonical);
    // no provider is get_llm_provider's BadRequestError, and _deployment_model_name answers with the raw model
    match split.provider {
        Some(_) => split.model,
        None => model.to_owned(),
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
