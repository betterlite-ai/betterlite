use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use betterlite_logging::datadog_llm_obs::values::as_text;
use betterlite_logging::latency_alerts::api_base::ApiBaseResolver;
use betterlite_models::api_base_lookup::{
    ApiBaseContext, ApiBaseError, ApiBaseHooks, ApiBaseParams, LoginFreeProvider, get_api_base,
};
use betterlite_models::catalog::{BundledCatalog, ModelCatalog};
use betterlite_models::decisions::Json;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::ResolutionContext;
use betterlite_vertex::model_urls::base_url::get_vertex_base_url;
use indexmap::IndexMap;
use secrecy::SecretString;

// litellm.get_api_base for the hanging alert's api_base line, over the model catalog betterlite ships
pub(crate) struct RuntimeApiBase {
    catalog: Arc<ModelCatalog>,
    registry: JSONProviderRegistry,
}

impl RuntimeApiBase {
    #[must_use]
    pub(crate) fn bundled() -> Self {
        let mut bundled = BundledCatalog::default();
        let catalog = bundled.get();
        Self {
            catalog,
            registry: JSONProviderRegistry::load(),
        }
    }
}

impl ApiBaseResolver for RuntimeApiBase {
    fn resolve(
        &self,
        model: &str,
        params: &IndexMap<String, Json>,
    ) -> Result<Option<String>, ApiBaseError> {
        let model_alias_map = BTreeMap::new();
        let known_model_names = BTreeSet::new();
        let custom_providers = BTreeSet::new();
        let environment = BTreeMap::new();
        let resolution = ResolutionContext {
            catalog: self.catalog.as_ref(),
            known_model_names: &known_model_names,
            custom_providers: &custom_providers,
            environment: &environment,
            registry: self.registry.clone(),
            policies: ProviderPolicies::default(),
            globals: GlobalCredentials::default(),
        };
        let hooks = VertexHooks;
        let context = ApiBaseContext {
            model_alias_map: &model_alias_map,
            hooks: &hooks,
            resolution: &resolution,
        };
        get_api_base(model, &api_base_params(params), &context)
    }
}

// litellm's get_api_base reads the deployment's litellm_params; stream stays false for a plain dict
fn api_base_params(params: &IndexMap<String, Json>) -> ApiBaseParams {
    ApiBaseParams {
        api_base: params.get("api_base").and_then(as_text).map(str::to_owned),
        base_url: params.get("base_url").and_then(as_text).map(str::to_owned),
        custom_llm_provider: params
            .get("custom_llm_provider")
            .and_then(as_text)
            .map(str::to_owned),
        api_key: params
            .get("api_key")
            .and_then(as_text)
            .map(SecretString::from),
        vertex_location: params
            .get("vertex_location")
            .and_then(as_text)
            .map(str::to_owned),
        vertex_project: params
            .get("vertex_project")
            .and_then(as_text)
            .map(str::to_owned),
        stream: false,
    }
}

struct VertexHooks;

impl ApiBaseHooks for VertexHooks {
    // litellm reads the login-free base from the provider's auth file, which is not a runtime input
    fn login_free_api_base(&self, _provider: LoginFreeProvider) -> Option<String> {
        None
    }

    fn vertex_claude_url(
        &self,
        location: &str,
        project: &str,
        model: &str,
        stream: bool,
    ) -> Result<String, ApiBaseError> {
        let base = get_vertex_base_url(Some(location)).map_err(|error| {
            ApiBaseError::InvalidVertexLocation {
                message: error.to_string(),
            }
        })?;
        let action = if stream {
            "streamRawPredict"
        } else {
            "rawPredict"
        };
        Ok(format!(
            "{base}/v1/projects/{project}/locations/{location}/publishers/anthropic/models/{model}:{action}"
        ))
    }
}
