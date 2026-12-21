use super::support::{RETRY_SKIPPED, list_of, object_of, text_of};
use super::timeouts::{apply_defaults, blocking_timeout, passthrough_timeout};
use crate::router_source::RouterSource;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::deployment_clients::request::{DeploymentView, RequestContext};
use betterlite_router::fallback_attempts::metadata::router_metadata_key;
use betterlite_router::tag_routing::request::ROUTING_REQUEST_TAGS_KEY;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::types::{Deployment, RouterError};
use betterlite_sdk::router_generic::ports::GenericDeployments;
use std::sync::Arc;
const GENERIC_FUNCTION: &str = "_ageneric_api_call_with_fallbacks";
const ALIAS_MARKER_KEY: &str = "_alias_marker_forwarded_params";
#[derive(Default)]
pub struct DeploymentsConfig {
    pub default_litellm_params: JsonObject,
    pub timeout: Option<f64>,
    pub request_timeout: Option<f64>,
    pub stream_timeout: Option<f64>,
    pub explicit_timeout: Option<f64>,
    pub configured_request_timeout: Option<f64>,
    pub pass_through_timeout: Option<f64>,
}
pub struct GenericDeploymentsAdapter {
    pub source: Arc<dyn RouterSource>,
    pub config: Arc<DeploymentsConfig>,
}
fn string_tags(value: Option<&Json>) -> Vec<String> {
    let Some(Json::List(items)) = value else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| match item {
            Json::Text(tag) => Some(tag.clone()),
            Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => None,
        })
        .collect()
}
fn apply_deployment(deployment: &Deployment, context: &mut RequestContext) {
    let model = text_of(&deployment.litellm_params, "model").unwrap_or_default();
    let tags = string_tags(deployment.litellm_params.get("tags"));
    let tools = list_of(&deployment.litellm_params, "tools");
    let view = DeploymentView {
        model_name: &deployment.model_name,
        model,
        api_base: deployment.litellm_params.get("api_base"),
        model_info: &deployment.model_info,
        tags: &tags,
        credential_name: text_of(&deployment.litellm_params, "litellm_credential_name")
            .filter(|name| !name.is_empty()),
        tools: &tools,
        tool_choice: deployment
            .litellm_params
            .get("tool_choice")
            .filter(|value| !matches!(*value, Json::Null)),
    };
    context.update(&view);
}
fn update_metadata(deployment: &Deployment, request: &mut RequestMap, metadata_key: &str) {
    let metadata = object_of(request, metadata_key);
    let request_tags = string_tags(metadata.get("tags"));
    let tools = list_of(request, "tools");
    let mut context = RequestContext {
        tags: request_tags.clone(),
        metadata,
        model_info: object_of(request, "model_info"),
        tools: if tools.is_empty() { None } else { Some(tools) },
        tool_choice: request.get("tool_choice").cloned(),
    };
    apply_deployment(deployment, &mut context);
    if !context.metadata.contains_key(ROUTING_REQUEST_TAGS_KEY) {
        let tags = request_tags.into_iter().map(Json::Text).collect();
        context
            .metadata
            .insert(ROUTING_REQUEST_TAGS_KEY.to_owned(), Json::List(tags));
    }
    request.insert(metadata_key.to_owned(), Json::Object(context.metadata));
    request.insert(String::from("model_info"), Json::Object(context.model_info));
    if let Some(merged) = context.tools {
        request.insert(String::from("tools"), Json::List(merged));
    }
    if let Some(choice) = context.tool_choice {
        request.insert(String::from("tool_choice"), choice);
    }
}
impl GenericDeployments for GenericDeploymentsAdapter {
    fn update(
        &self,
        deployment: &Deployment,
        request: &mut RequestMap,
        function_name: &str,
    ) -> Result<(), RouterError> {
        let _router = self.source.current()?;
        request.shift_remove(ALIAS_MARKER_KEY);
        let metadata_key = router_metadata_key(Some(function_name));
        update_metadata(deployment, request, metadata_key);
        let timeout = if function_name == GENERIC_FUNCTION {
            passthrough_timeout(request, &deployment.litellm_params, &self.config)?
        } else {
            blocking_timeout(request, &deployment.litellm_params, &self.config)?
        };
        request.insert(String::from("timeout"), timeout);
        apply_defaults(request, metadata_key, &self.config.default_litellm_params)?;
        request.shift_remove(RETRY_SKIPPED);
        Ok(())
    }
}
