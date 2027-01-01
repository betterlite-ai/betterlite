use super::support::text_of;
use crate::router_source::RouterSource;
use betterlite_models::resolution::{ResolutionContext, ResolutionRequest, resolve};
use betterlite_openai::passthrough::transformation::replace_path_segment;
use betterlite_sdk::{call_setup::RequestMap, router_generic::ports::EndpointModels};
use secrecy::SecretString;
use std::sync::Arc;
pub struct EndpointModelsAdapter {
    pub source: Arc<dyn RouterSource>,
}
fn strip_provider(
    model: &str,
    custom_llm_provider: Option<&str>,
    api_base: Option<&str>,
    resolution: &ResolutionContext<'_>,
) -> Option<String> {
    let request = ResolutionRequest {
        model,
        custom_llm_provider,
        api_base,
        api_key: None::<&SecretString>,
    };
    resolve(&request, resolution).ok().map(|found| found.model)
}
impl EndpointModels for EndpointModelsAdapter {
    fn rewrite(
        &self,
        endpoint: &str,
        model: &str,
        model_name: &str,
        request: &RequestMap,
    ) -> String {
        let Ok(router) = self.source.current() else {
            return endpoint.to_owned();
        };
        if endpoint.is_empty() {
            return endpoint.to_owned();
        }
        let cost_snapshot = router.lookup.model_cost.load();
        let resolution = router.lookup.resolution(&cost_snapshot);
        let replacement = strip_provider(
            model_name,
            text_of(request, "custom_llm_provider"),
            text_of(request, "api_base"),
            &resolution,
        )
        .unwrap_or_else(|| model_name.to_owned());
        replace_path_segment(endpoint, model, &replacement)
    }
}
