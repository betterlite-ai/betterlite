use std::sync::Arc;

use betterlite_models::decisions::Json;

use super::LiveModelPort;
use crate::pass_through_credentials::ProviderResolver;
use crate::passthrough::websocket::SetupModelRewriter;

pub const PUBLISHER_MODEL_PREFIX: &str = "publishers/google/models/";
pub const PUBLISHERS_SEGMENT: &str = "publishers/";

// a publisher model id never holds a slash, so anything ahead of the last one is addressing, not identity
#[must_use]
pub fn publisher_model_suffix(model: &str) -> String {
    if let Some((_addressing, publisher_path)) = model.split_once(PUBLISHERS_SEGMENT) {
        return format!("{PUBLISHERS_SEGMENT}{publisher_path}");
    }
    let identity = model
        .rsplit_once('/')
        .map_or(model, |(_addressing, last)| last);
    format!("{PUBLISHER_MODEL_PREFIX}{identity}")
}

// LiteLLM's _resolve_alias_to_upstream_model: the first deployment named by the model or its last segment decides
#[must_use]
pub fn alias_to_upstream(
    setup_model: &str,
    models: Option<&dyn LiveModelPort>,
    providers: &ProviderResolver,
) -> String {
    let Some(router) = models else {
        return setup_model.to_owned();
    };
    let last = setup_model
        .rsplit_once('/')
        .map_or(setup_model, |(_addressing, tail)| tail);
    let deployments = router.model_list();
    let matched = deployments
        .iter()
        .find(|deployment| deployment.model_name == setup_model || deployment.model_name == last);
    let Some(Json::Text(upstream)) =
        matched.and_then(|deployment| deployment.litellm_params.get("model"))
    else {
        return setup_model.to_owned();
    };
    let Some(provider) = providers(upstream.as_str(), None) else {
        return upstream.clone();
    };
    upstream
        .strip_prefix(format!("{provider}/").as_str())
        .unwrap_or(upstream)
        .to_owned()
}

// LiteLLM's _build_vertex_live_setup_model_rewriter; the project and location are always set here, so it always exists
#[must_use]
pub fn build_setup_rewriter(
    project: String,
    location: String,
    models: Option<Arc<dyn LiveModelPort>>,
    providers: ProviderResolver,
) -> Arc<SetupModelRewriter> {
    Arc::new(move |setup_model: &str| {
        if setup_model.starts_with("projects/") {
            return setup_model.to_owned();
        }
        let aliased = alias_to_upstream(setup_model, models.as_deref(), &providers);
        let suffix = publisher_model_suffix(&aliased);
        format!("projects/{project}/locations/{location}/{suffix}")
    })
}
