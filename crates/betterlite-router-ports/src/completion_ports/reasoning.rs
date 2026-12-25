use std::sync::Arc;

use betterlite_context::reasoning_override::params_with_reasoning_override;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::router_predicates::params::{ParamSupport, ResolvedProvider};
use betterlite_router::routing_groups::params::drop_classifier_effort;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::ports::ReasoningSteps;
use betterlite_sdk::router_completion::types::Deployment;

use super::errors::deployment_spec;
use crate::router_source::RouterSource;

// B323's reasoning steps: the classifier effort drop and the deployment params with the request override.
pub struct ReasoningAdapter {
    pub source: Arc<dyn RouterSource>,
    pub params: Arc<dyn ParamSupport + Send + Sync>,
}

// drop_classifier_effort and the tier pins take a sized ParamSupport; this newtype lends them the shared trait object.
pub(crate) struct DynSupport<'support>(pub(crate) &'support (dyn ParamSupport + Send + Sync));

impl ParamSupport for DynSupport<'_> {
    fn is_authenticating_provider(&self, model: &str, custom_llm_provider: Option<&str>) -> bool {
        self.0
            .is_authenticating_provider(model, custom_llm_provider)
    }

    fn resolve_provider(
        &self,
        model: &str,
        custom_llm_provider: Option<&str>,
    ) -> Option<ResolvedProvider> {
        self.0.resolve_provider(model, custom_llm_provider)
    }

    fn supported_openai_params(
        &self,
        model: &str,
        custom_llm_provider: &str,
        base_model: Option<&str>,
    ) -> Option<Vec<String>> {
        self.0
            .supported_openai_params(model, custom_llm_provider, base_model)
    }
}

impl ReasoningSteps for ReasoningAdapter {
    fn drop_effort(&self, deployment: &Deployment, model: &str, request: &mut RequestMap) {
        if self.source.current().is_err() {
            return;
        }
        if let Ok(spec) = deployment_spec(deployment) {
            let support = DynSupport(self.params.as_ref());
            let _dropped = drop_classifier_effort(&spec, model, request, &support);
        }
    }

    fn params(&self, deployment: &Deployment, request: &RequestMap) -> JsonObject {
        if self.source.current().is_err() {
            return JsonObject::new();
        }
        params_with_reasoning_override(&deployment.litellm_params, request)
    }
}
