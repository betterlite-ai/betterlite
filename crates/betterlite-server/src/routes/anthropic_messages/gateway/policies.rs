use std::collections::BTreeSet;
use std::convert::Infallible;

use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::messages_native_call::seams::McpExpansion;
use betterlite_core::api::messages_reasoning_route::seams::{
    BridgeOutcome, BridgePolicy, BridgeRequest as SeamsBridgeRequest, ModelMetadata,
};
use betterlite_core::responses_bridge::{
    BridgeRequest, ModelInfoError, ReasoningEffort, ResponsesBridgeCapabilities,
    responses_api_bridge_check,
};
use betterlite_models::decisions::Json;
use betterlite_models::full_model_metadata::parameters::{
    ProviderParameterSource, SupportedParameterSource,
};
use betterlite_models::full_model_metadata::record::ModelInfo;
use betterlite_models::model_metadata_resolution::names::ModelCostMap;
use betterlite_models::params::CallType;
use betterlite_models::params::capabilities::OpenAiConfigTag;
use betterlite_openai::openai_base_config::Object;
use betterlite_openai::openai_base_config::{CatalogCapabilities, ModelFamily, model_family};
use betterlite_openai::reasoning_models::{
    is_model_gpt_5_4_plus_model, is_model_gpt_5_search_model,
};
use betterlite_openai::text_completion_execution::catalog::CompletionCatalog;
use betterlite_sdk::completion_call::bridge_facts::is_gpt_5_model;
const MODE: &str = "mode";

pub(super) struct GatewayMetadata<'host> {
    pub(super) cost: &'host ModelCostMap,
}
impl ModelMetadata for GatewayMetadata<'_> {
    fn model_info(
        &self,
        model: Option<&str>,
        custom_llm_provider: Option<&str>,
    ) -> Option<ModelInfo> {
        let name = model?;
        if let Some(entry) = self.cost.entries.get(name) {
            return ModelInfo::parse(entry).ok();
        }
        let prefixed = format!("{}/{name}", custom_llm_provider?);
        ModelInfo::parse(self.cost.entries.get(&prefixed)?).ok()
    }
    fn model_cost(&self) -> &ModelCostMap {
        self.cost
    }
}

pub(super) struct GatewayBridgeCapabilities<'metadata> {
    pub(super) metadata: &'metadata GatewayMetadata<'metadata>,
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

pub(super) struct GatewayBridge<'metadata> {
    pub(super) capabilities: GatewayBridgeCapabilities<'metadata>,
}

impl BridgePolicy for GatewayBridge<'_> {
    fn bridge(&self, request: &SeamsBridgeRequest<'_>) -> Result<BridgeOutcome, ModelInfoError> {
        let facts = BridgeFacts::of(request)?;
        let summary = facts
            .reasoning
            .as_ref()
            .and_then(|fields| fields.get("summary"))
            .cloned();
        let effort = facts.reasoning.map(ReasoningEffort::Object);
        let checked = responses_api_bridge_check(
            &BridgeRequest {
                model: request.model,
                custom_llm_provider: request.custom_llm_provider,
                web_search_options: facts.web_search.as_ref(),
                tools: &facts.tools,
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

struct BridgeFacts {
    tools: Vec<JsonValue>,
    web_search: Option<JsonValue>,
    reasoning: Option<Object>,
}
impl BridgeFacts {
    fn of(request: &SeamsBridgeRequest<'_>) -> Result<Self, ModelInfoError> {
        let unknown = |_error| ModelInfoError::Unknown {
            model: request.model.to_owned(),
        };
        Ok(Self {
            tools: request
                .tools
                .unwrap_or_default()
                .iter()
                .map(serde_json::to_value)
                .collect::<Result<Vec<_>, _>>()
                .map_err(unknown)?,
            web_search: request
                .web_search_options
                .map(serde_json::to_value)
                .transpose()
                .map_err(unknown)?,
            reasoning: serde_json::to_value(request.reasoning_effort)
                .and_then(serde_json::from_value)
                .map_err(unknown)?,
        })
    }
}
pub(super) struct GatewayMcp;

impl McpExpansion for GatewayMcp {
    fn expands(&self, _tools: &[Json]) -> bool {
        false
    }
}
pub(super) struct GatewayParameters<'host> {
    pub(super) host: &'host super::host::GatewayHost,
}

impl SupportedParameterSource for GatewayParameters<'_> {
    type Error = Infallible;
    fn supported_openai_params(
        &self,
        model: &str,
        custom_llm_provider: Option<&str>,
    ) -> Result<Option<Vec<String>>, Infallible> {
        let loaded = self.host.anthropic.catalogs.load();
        let completion = CompletionCatalog::new(&loaded.snapshot.catalog);
        let catalog = CatalogCapabilities {
            chat_models: completion.chat_models,
            text_models: completion.text_models,
        };
        let config = match model_family(model, &catalog) {
            ModelFamily::OSeries => OpenAiConfigTag::OSeries,
            ModelFamily::GptReasoning => OpenAiConfigTag::Gpt5,
            ModelFamily::Audio | ModelFamily::Gpt => OpenAiConfigTag::Gpt,
            ModelFamily::Unknown => OpenAiConfigTag::UnknownModel,
        };
        let capabilities = BTreeSet::new();
        let resolution = self.host.anthropic.resolution(&loaded);
        let source = ProviderParameterSource {
            resolution: &resolution,
            call_type: CallType::ChatCompletion,
            config,
            capabilities: &capabilities,
            base_model: None,
        };
        source.supported_openai_params(model, custom_llm_provider)
    }
}
