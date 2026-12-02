use std::convert::Infallible;

use betterlite_core::api::messages_native_call::seams::McpExpansion;
use betterlite_core::api::messages_reasoning_route::seams::{
    BridgeOutcome, BridgePolicy, BridgeRequest as SeamsBridgeRequest, ModelMetadata,
};
use betterlite_core::responses_bridge::{
    BridgeRequest, ModelInfoError, ReasoningEffort, ResponsesBridgeCapabilities,
    responses_api_bridge_check,
};
use betterlite_models::decisions::Json;
use betterlite_models::full_model_metadata::parameters::SupportedParameterSource;
use betterlite_models::full_model_metadata::record::ModelInfo;
use betterlite_models::model_metadata_resolution::names::ModelCostMap;
use betterlite_openai::openai_base_config::Object;
use betterlite_openai::reasoning_models::{
    is_model_gpt_5_4_plus_model, is_model_gpt_5_search_model,
};
use betterlite_sdk::completion_call::bridge_facts::is_gpt_5_model;

const MODE: &str = "mode";

// B174's get_model_info off the bundled model cost map; the entry key is the model or provider/model.
pub(super) struct GatewayMetadata<'host> {
    pub(super) cost: &'host ModelCostMap,
}

impl ModelMetadata for GatewayMetadata<'_> {
    fn model_info(
        &self,
        model: Option<&str>,
        custom_llm_provider: Option<&str>,
    ) -> Option<ModelInfo> {
        let model = model?;
        if let Some(entry) = self.cost.entries.get(model) {
            return ModelInfo::parse(entry).ok();
        }
        let prefixed = format!("{}/{model}", custom_llm_provider?);
        ModelInfo::parse(self.cost.entries.get(&prefixed)?).ok()
    }

    fn model_cost(&self) -> &ModelCostMap {
        self.cost
    }
}

// responses_api_bridge_check's model_info and the five facts this route can answer from its catalog.
struct GatewayBridgeCapabilities<'metadata> {
    metadata: &'metadata GatewayMetadata<'metadata>,
}

impl ResponsesBridgeCapabilities for GatewayBridgeCapabilities<'_> {
    fn model_info(&self, model: &str, custom_llm_provider: &str) -> Result<Object, ModelInfoError> {
        let unknown = || ModelInfoError::Unknown {
            model: model.to_owned(),
        };
        let info = self
            .metadata
            .model_info(Some(model), Some(custom_llm_provider))
            .ok_or_else(unknown)?;
        serde_json::to_value(&info)
            .and_then(serde_json::from_value)
            .map_err(|_error| unknown())
    }

    fn resolved_openai_api_base(&self, api_base: Option<&str>) -> String {
        api_base.unwrap_or_default().to_owned()
    }

    fn foundry_supports_responses(&self, _model: &str, _api_base: Option<&str>) -> bool {
        false
    }

    fn foundry_chat_rejects_tools(
        &self,
        _model: &str,
        _reasoning_effort: Option<&ReasoningEffort>,
    ) -> bool {
        false
    }

    fn is_gpt_5_model(&self, model: &str) -> bool {
        is_gpt_5_model(model)
    }

    fn is_gpt_5_4_plus_model(&self, model: &str) -> bool {
        is_model_gpt_5_4_plus_model(model)
    }

    fn is_gpt_5_search_model(&self, model: &str) -> bool {
        is_model_gpt_5_search_model(model)
    }
}

// The bridge policy LiteLLM's reasoning route asks: only the mode of the checked model_info is read here.
pub(super) struct GatewayBridge<'metadata> {
    capabilities: GatewayBridgeCapabilities<'metadata>,
}

impl<'metadata> GatewayBridge<'metadata> {
    pub(super) const fn new(metadata: &'metadata GatewayMetadata<'metadata>) -> Self {
        Self {
            capabilities: GatewayBridgeCapabilities { metadata },
        }
    }
}

impl BridgePolicy for GatewayBridge<'_> {
    fn bridge(&self, request: &SeamsBridgeRequest<'_>) -> Result<BridgeOutcome, ModelInfoError> {
        let unknown = || ModelInfoError::Unknown {
            model: request.model.to_owned(),
        };
        let tool_values: Vec<_> = request
            .tools
            .unwrap_or_default()
            .iter()
            .map(serde_json::to_value)
            .collect::<Result<_, _>>()
            .map_err(|_error| unknown())?;
        let web_search = request
            .web_search_options
            .map(serde_json::to_value)
            .transpose()
            .map_err(|_error| unknown())?;
        let reasoning: Option<Object> = serde_json::to_value(request.reasoning_effort)
            .and_then(serde_json::from_value)
            .map_err(|_error| unknown())?;
        let summary = reasoning
            .as_ref()
            .and_then(|fields| fields.get("summary"))
            .cloned();
        let effort = reasoning.map(ReasoningEffort::Object);
        let checked = responses_api_bridge_check(
            &BridgeRequest {
                model: request.model,
                custom_llm_provider: request.custom_llm_provider,
                web_search_options: web_search.as_ref(),
                tools: &tool_values,
                reasoning_effort: effort.as_ref(),
                reasoning_summary: summary.as_ref(),
                api_base: request.api_base,
                route_all_openai_to_responses: false,
            },
            &self.capabilities,
        );
        Ok(BridgeOutcome {
            mode: checked
                .model_info
                .get(MODE)
                .and_then(|value| value.as_str())
                .map(str::to_owned),
            model: checked.model,
        })
    }
}

// The litellm_proxy MCP gateway expands nothing; B988 owns the gateway side.
pub(super) struct GatewayMcp;

impl McpExpansion for GatewayMcp {
    fn expands(&self, _tools: &[Json]) -> bool {
        false
    }
}

// LiteLLM asks the target provider for its parameter list; this route answers none declared, so no probe adds one.
pub(super) struct GatewayParameters;

impl SupportedParameterSource for GatewayParameters {
    type Error = Infallible;

    fn supported_openai_params(
        &self,
        _model: &str,
        _custom_llm_provider: Option<&str>,
    ) -> Result<Option<Vec<String>>, Infallible> {
        Ok(None)
    }
}
