use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_logging::datadog_llm_obs::values::as_text;
use betterlite_logging::latency_alerts::api_base::ApiBaseResolver;
use betterlite_models::api_base_lookup::{
    ApiBaseContext, ApiBaseError, ApiBaseParams, get_api_base,
};
use betterlite_models::decisions::Json;
use betterlite_models::resolution::CatalogTables;
use betterlite_models::source::CatalogStore;
use betterlite_sdk::router_completion::ports::ApiBaseLookup;
use betterlite_vertex::model_urls::base_url::VertexApiBaseHooks;
use indexmap::IndexMap;
use secrecy::SecretString;

// litellm.get_api_base for the hanging alert's api_base line, over the cost map the tables load per call
pub struct RuntimeApiBase {
    pub tables: CatalogTables,
}

impl ApiBaseResolver for RuntimeApiBase {
    fn resolve(
        &self,
        model: &str,
        params: &IndexMap<String, Json>,
    ) -> Result<Option<String>, ApiBaseError> {
        let model_alias_map = BTreeMap::new();
        let snapshot = self.tables.model_cost.load();
        let resolution = self.tables.context(&snapshot);
        let hooks = VertexApiBaseHooks;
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

impl RuntimeApiBase {
    #[must_use]
    pub fn bundled() -> Self {
        Self {
            tables: CatalogTables::new(Arc::new(CatalogStore::bundled())),
        }
    }
}

impl ApiBaseLookup for RuntimeApiBase {
    fn api_base(&self, model: &str, litellm_params: &IndexMap<String, Json>) -> Option<String> {
        self.resolve(model, litellm_params).ok().flatten()
    }
}

mod tests;
