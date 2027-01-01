use betterlite_bedrock::mantle_settings::chat::MantleChatConfig;
use betterlite_core::api::copilot_chat::copilot_params;
use betterlite_foundry::chat::capabilities::{
    filter_params, gpt_reasoning_name, supported_params as foundry_params,
};
use betterlite_models::model_catalog_keys::ModelCostKeys;

use super::capabilities::Reasoning;
use super::compatible::openai_subclass;
use super::lists::Lookup;

// The platform configs whose list asks the capability tables per model.
#[derive(Clone, Copy)]
pub(super) enum PlatformConfig {
    AzureAiStudio,
    AzureModelRouter,
    BedrockMantleChat,
    GithubCopilot,
}

pub(super) async fn names(
    config: PlatformConfig,
    lookup: &Lookup<'_>,
    model: &str,
) -> Option<Vec<String>> {
    let sources = lookup.sources;
    let catalog = lookup.catalog;
    let mut keys = ModelCostKeys::default();
    let mut environment = sources.environment(&mut keys);
    let listed = match config {
        // AzureModelRouterConfig inherits AzureAIStudioConfig's list
        PlatformConfig::AzureAiStudio | PlatformConfig::AzureModelRouter => {
            let mut reasoning = Reasoning {
                environment: &mut environment,
                cost_map: sources.cost_map,
            };
            if gpt_reasoning_name(model) {
                foundry_params(&mut reasoning, model, catalog, sources.resolution.catalog).await
            } else {
                let mut parent = openai_subclass(lookup, model)?;
                filter_params(&mut reasoning, model, &mut parent).await;
                parent
            }
        }
        PlatformConfig::BedrockMantleChat => {
            let mantle = MantleChatConfig::new(None);
            return Some(
                mantle
                    .supported_params(model, catalog, &mut environment)
                    .await,
            );
        }
        // GithubCopilotConfig extends OpenAIConfig, so its parent list follows OpenAIConfig's model dispatch
        PlatformConfig::GithubCopilot => {
            let parent = openai_subclass(lookup, model)?;
            copilot_params(parent, model, &mut environment).await
        }
    };
    Some(listed.into_iter().map(str::to_owned).collect())
}
