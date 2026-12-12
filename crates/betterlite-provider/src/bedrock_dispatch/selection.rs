use super::DispatchError;
use betterlite_bedrock::aws_endpoints::provider::{
    BedrockInvokeProvider as Family, invoke_provider,
};
use betterlite_bedrock::model_routes::BedrockRoute;
use betterlite_context::bedrock_config_selection::chat::{
    BedrockChatConfigTag as Tag, BedrockInvokeProvider as Invoke, BedrockRoute as Route,
};
use betterlite_context::bedrock_model::get_bedrock_base_model;
use betterlite_context::chat_config_selection::facts::{BedrockFacts, ModelFamilyProbe};
use betterlite_context::chat_config_selection::selection::{ChatConfigRequest, select_chat_config};
use betterlite_context::chat_config_selection::table::ProviderConfigTable;
use betterlite_context::chat_config_selection::tags::ChatConfigTag;
use betterlite_context::chat_config_selection::vertex::VertexModelLists;
use betterlite_core::compatible_providers::DescriptorProjection;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_openai::openai_base_config::{
    CatalogCapabilities, ModelFamily, azure_model_family, is_o_series_model, model_family,
};

pub(super) struct Probe<'a> {
    pub(super) catalog: &'a CatalogCapabilities,
}
impl ModelFamilyProbe for Probe<'_> {
    fn openai_o_series(&self, model: &str) -> bool {
        is_o_series_model(model, self.catalog)
    }
    fn openai_gpt_5(&self, model: &str) -> bool {
        model_family(model, self.catalog) == ModelFamily::GptReasoning
    }
    fn openai_catalog_model(&self, model: &str) -> bool {
        self.catalog.is_catalog_model(model)
    }
    fn azure_gpt_5(&self, model: &str) -> bool {
        azure_model_family(model) == ModelFamily::GptReasoning
    }
}

pub(super) fn select(
    model: &str,
    route: BedrockRoute,
    catalog: &CatalogCapabilities,
) -> Result<Tag, DispatchError> {
    let facts = BedrockFacts {
        route: route_fact(route),
        invoke_provider: invoke_provider(model).map(family_fact),
        base_model: &get_bedrock_base_model(model),
    };
    let request = ChatConfigRequest {
        model,
        provider: ProviderId::Bedrock,
        base_model: None,
        families: &Probe { catalog },
        bedrock: facts,
        vertex: VertexModelLists::default(),
        json_providers: &DescriptorProjection {
            registry: &JSONProviderRegistry::load(),
        },
    };
    let selected = select_chat_config(&request, &mut ProviderConfigTable { rows: None })?
        .ok_or(DispatchError::Selection)?;
    let ChatConfigTag::Bedrock(tag) = selected.tag else {
        return Err(DispatchError::Selection);
    };
    if tag == Tag::InvokeAgent {
        return Err(DispatchError::Agent);
    }
    if matches!(tag, Tag::Moonshot | Tag::DeepSeekR1) {
        return Err(DispatchError::Moonshot);
    }
    Ok(tag)
}
const fn route_fact(value: BedrockRoute) -> Route {
    match value {
        BedrockRoute::Converse => Route::Converse,
        BedrockRoute::Invoke => Route::Invoke,
        BedrockRoute::ClaudePlatform => Route::ClaudePlatform,
        BedrockRoute::ConverseLike => Route::ConverseLike,
        BedrockRoute::Agent => Route::Agent,
        BedrockRoute::Agentcore => Route::Agentcore,
        BedrockRoute::AsyncInvoke => Route::AsyncInvoke,
        BedrockRoute::Openai => Route::Openai,
        BedrockRoute::Mantle => Route::Mantle,
        BedrockRoute::ChatCompletions => Route::ChatCompletions,
    }
}
const fn family_fact(value: Family) -> Invoke {
    match value {
        Family::Cohere => Invoke::Cohere,
        Family::Anthropic => Invoke::Anthropic,
        Family::Mistral => Invoke::Mistral,
        Family::Amazon => Invoke::Amazon,
        Family::Meta => Invoke::Meta,
        Family::Llama => Invoke::Llama,
        Family::Ai21 => Invoke::Ai21,
        Family::Nova => Invoke::Nova,
        Family::DeepseekR1 => Invoke::DeepseekR1,
        Family::Qwen3 => Invoke::Qwen3,
        Family::Qwen2 => Invoke::Qwen2,
        Family::Twelvelabs => Invoke::Twelvelabs,
        Family::Openai => Invoke::Openai,
        Family::Stability => Invoke::Stability,
        Family::Moonshot => Invoke::Moonshot,
    }
}
