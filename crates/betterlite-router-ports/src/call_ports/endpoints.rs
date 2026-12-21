use std::sync::Arc;

use betterlite_models::catalog::BundledCatalog;
use betterlite_models::resolution::{CatalogTables, ResolutionRequest, resolve};
use betterlite_router::deployment_identity::passthrough::{
    PassThroughCall, endpoint_for_deployment,
};
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_generic::ports::EndpointModels;
use secrecy::SecretString;

use super::support::text_of;
use crate::router_source::RouterSource;

pub struct EndpointModelsAdapter {
    pub source: Arc<dyn RouterSource>,
}

fn strip_provider(
    model: &str,
    custom_llm_provider: Option<&str>,
    api_base: Option<&str>,
) -> Option<String> {
    let tables = CatalogTables::new(BundledCatalog::default().get());
    let request = ResolutionRequest {
        model,
        custom_llm_provider,
        api_base,
        api_key: None::<&SecretString>,
    };
    resolve(&request, &tables.context())
        .ok()
        .map(|found| found.model)
}

impl EndpointModels for EndpointModelsAdapter {
    fn rewrite(
        &self,
        endpoint: &str,
        model: &str,
        model_name: &str,
        request: &RequestMap,
    ) -> String {
        if self.source.current().is_err() {
            return endpoint.to_owned();
        }
        let call = PassThroughCall {
            endpoint: Some(endpoint),
            custom_llm_provider: text_of(request, "custom_llm_provider"),
            api_base: text_of(request, "api_base"),
            model,
            model_name,
        };
        match endpoint_for_deployment(&call, strip_provider) {
            Some(rewritten) => rewritten,
            None => endpoint.to_owned(),
        }
    }
}
