use betterlite_anthropic::anthropic_capability_catalog::CatalogSources;
use betterlite_bedrock::claude_invoke::params as claude;
use betterlite_bedrock::converse_options::supported::supported_openai_params;
use betterlite_bedrock::moonshot;
use betterlite_bedrock::openai_invoke::params;
use betterlite_context::bedrock_config_selection::chat::BedrockChatConfigTag as Tag;
use betterlite_openai::compatible_wire::ChatParams;

use super::mapping::family_names;
use super::transform::Environment;

// A Bedrock chat config's own get_supported_openai_params; the dispatch filters the Converse names before use.
pub(crate) enum ConfigParams {
    Dynamic(Vec<String>),
    Fixed(Vec<&'static str>),
}

pub(crate) async fn config_params(
    tag: Tag,
    model: &str,
    parent: &ChatParams<'_>,
    env: &mut Environment<'_>,
    catalogs: &CatalogSources<'_>,
) -> ConfigParams {
    let fixed = match tag {
        Tag::Converse | Tag::Nova => {
            return ConfigParams::Dynamic(supported_openai_params(model, env, catalogs).await);
        }
        Tag::AnthropicClaude | Tag::ClaudePlatform | Tag::Mantle => {
            claude::get_supported_openai_params(model, env, catalogs).await
        }
        Tag::Moonshot => moonshot::Config::default().supported_params(model, parent.catalog),
        Tag::OpenAi => parent.config.supported_params(model, parent.catalog),
        Tag::RuntimeChatCompletions => {
            params::supported_params(parent.config, parent.catalog, model, env).await
        }
        Tag::Titan
        | Tag::Anthropic
        | Tag::Llama
        | Tag::Ai21
        | Tag::Cohere
        | Tag::Mistral
        | Tag::TwelveLabs
        | Tag::Qwen3
        | Tag::Qwen2
        | Tag::Invoke
        | Tag::InvokeAgent
        | Tag::DeepSeekR1
        | Tag::AgentCore => family_names(tag).to_vec(),
    };
    ConfigParams::Fixed(fixed)
}
