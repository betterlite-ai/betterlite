use super::DispatchError;
use super::gateway::rejected;
use crate::{
    anthropic_dispatch::gateway::runtime::AnthropicRuntime,
    bedrock_dispatch_contract::BedrockPlanRequest, operation::OperationError,
};
use betterlite_bedrock::aws_endpoints::provider::{
    BedrockInvokeProvider as Family, invoke_provider,
};
use betterlite_bedrock::model_routes::BedrockRoute;
use betterlite_bedrock::{mantle_inputs::region::split_region_prefix, model_routes::ParamValue};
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

pub(super) struct Probe<'catalog> {
    pub(super) catalog: &'catalog CatalogCapabilities,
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

#[rustfmt::skip]
pub(super) fn select( model: &str, route: BedrockRoute, catalog: &CatalogCapabilities, ) -> Result<Tag, DispatchError> {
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

// Each selector fact mirrors the leaf enum. Keep both matches exhaustive when a leaf gains a variant.
macro_rules! project {
    ($name:ident, $source:ident => $target:ident, $($variant:ident),+ $(,)?) => {
        const fn $name(value: $source) -> $target {
            match value { $($source::$variant => $target::$variant,)+ }
        }
    };
}

project!(route_fact, BedrockRoute => Route, Converse, Invoke, ClaudePlatform, ConverseLike,
    Agent, Agentcore, AsyncInvoke, Openai, Mantle, ChatCompletions);
project!(family_fact, Family => Invoke, Cohere, Anthropic, Mistral, Amazon, Meta, Llama,
    Ai21, Nova, DeepseekR1, Qwen3, Qwen2, Twelvelabs, Openai, Stability, Moonshot);

#[rustfmt::skip]
pub(super) fn catalog_entries( runtime: &AnthropicRuntime, plan: &mut BedrockPlanRequest, ) -> Result<(), OperationError> {
    let base = get_bedrock_base_model(&plan.model);
    let (_, mantle) = split_region_prefix(&plan.model);
    for model in [&base, &plan.model] {
        for key in [
            model.clone(),
            format!("bedrock/{model}"),
            format!("bedrock_mantle/{mantle}"),
            format!("bedrock/converse/{model}"),
        ] {
            let Some(raw) = runtime.map.entries.get(&key) else {
                continue;
            };
            let value: ParamValue = serde_json::from_str(raw.get()).map_err(rejected)?;
            if let ParamValue::Mapping(fields) = &value
                && matches!(fields.get("litellm_provider"), Some(ParamValue::Text(provider)) if provider == "bedrock_converse")
            {
                plan.converse_models.insert(model.clone());
            }
            plan.price_map.insert(key, value);
        }
    }
    Ok(())
}
