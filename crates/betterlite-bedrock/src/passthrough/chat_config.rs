use crate::aws_endpoints::provider::{BedrockInvokeProvider, invoke_provider};
use crate::model_routes::{BedrockRoute, named_route};
use betterlite_context::bedrock_config_selection::chat::{
    BedrockInvokeProvider as ContextInvokeProvider, BedrockRoute as ContextRoute,
    select_bedrock_chat_config,
};
use betterlite_context::bedrock_model::get_bedrock_base_model;
use betterlite_context::chat_config_selection::selection::ChatConfigError;
use betterlite_context::chat_config_selection::tags::ChatConfigTag;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_streaming::stream_base_assembly::provider_metadata::ChatConfigSelection;
// LiteLLM's provider config map for the two AWS providers: Bedrock walks get_bedrock_chat_config, and Mantle keeps its chat config.
pub struct PassthroughChatConfig;
impl ChatConfigSelection for PassthroughChatConfig {
    fn select_chat_config(
        &self,
        model: &str,
        provider: ProviderId,
    ) -> Result<Option<ChatConfigTag>, ChatConfigError> {
        if provider == ProviderId::Bedrock {
            let Some(route) = named_route(model) else {
                return Ok(None);
            };
            let invoke = invoke_provider(model).map(context_invoke_provider);
            let base_model = get_bedrock_base_model(model);
            let tag = select_bedrock_chat_config(context_route(route), invoke, &base_model);
            return Ok(Some(ChatConfigTag::Bedrock(tag)));
        }
        if provider == ProviderId::BedrockMantle {
            return Ok(Some(ChatConfigTag::BedrockMantleChat));
        }
        Ok(None)
    }
}
// B2203's route enum carries the same ten prefixes as model_routes' own table
const fn context_route(route: BedrockRoute) -> ContextRoute {
    match route {
        BedrockRoute::Converse => ContextRoute::Converse,
        BedrockRoute::Invoke => ContextRoute::Invoke,
        BedrockRoute::ClaudePlatform => ContextRoute::ClaudePlatform,
        BedrockRoute::ConverseLike => ContextRoute::ConverseLike,
        BedrockRoute::Agent => ContextRoute::Agent,
        BedrockRoute::Agentcore => ContextRoute::Agentcore,
        BedrockRoute::AsyncInvoke => ContextRoute::AsyncInvoke,
        BedrockRoute::Openai => ContextRoute::Openai,
        BedrockRoute::Mantle => ContextRoute::Mantle,
        BedrockRoute::ChatCompletions => ContextRoute::ChatCompletions,
    }
}
// The invoke provider B591 reads off the model name, in the context crate's own spelling
const fn context_invoke_provider(provider: BedrockInvokeProvider) -> ContextInvokeProvider {
    match provider {
        BedrockInvokeProvider::Cohere => ContextInvokeProvider::Cohere,
        BedrockInvokeProvider::Anthropic => ContextInvokeProvider::Anthropic,
        BedrockInvokeProvider::Mistral => ContextInvokeProvider::Mistral,
        BedrockInvokeProvider::Amazon => ContextInvokeProvider::Amazon,
        BedrockInvokeProvider::Meta => ContextInvokeProvider::Meta,
        BedrockInvokeProvider::Llama => ContextInvokeProvider::Llama,
        BedrockInvokeProvider::Ai21 => ContextInvokeProvider::Ai21,
        BedrockInvokeProvider::Nova => ContextInvokeProvider::Nova,
        BedrockInvokeProvider::DeepseekR1 => ContextInvokeProvider::DeepseekR1,
        BedrockInvokeProvider::Qwen3 => ContextInvokeProvider::Qwen3,
        BedrockInvokeProvider::Qwen2 => ContextInvokeProvider::Qwen2,
        BedrockInvokeProvider::Twelvelabs => ContextInvokeProvider::Twelvelabs,
        BedrockInvokeProvider::Openai => ContextInvokeProvider::Openai,
        BedrockInvokeProvider::Stability => ContextInvokeProvider::Stability,
        BedrockInvokeProvider::Moonshot => ContextInvokeProvider::Moonshot,
    }
}
