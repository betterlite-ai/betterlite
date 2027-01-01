use std::str::FromStr as _;
use std::sync::Arc;

use betterlite_bedrock::model_routes::{BedrockRoute, named_route};
use betterlite_core::api::search_providers::registry::names::SearchProviderName;
use betterlite_core::messages_host_binding::select_messages_host;
use betterlite_models::compatible_api_selection::messages_api_policy;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_websearch::execution::capabilities::ProviderCapabilities;

const CLAUDE: &str = "claude";

#[derive(Clone)]
pub struct NativeSearch {
    pub registry: Arc<JSONProviderRegistry>,
}

impl ProviderCapabilities for NativeSearch {
    // get_provider_anthropic_messages_config's arms; github_copilot's config is the one that leaves web search to the caller
    fn handles_web_search_natively(&self, model: &str, provider: &str) -> bool {
        let claude = model.to_lowercase().contains(CLAUDE);
        match provider {
            "anthropic" => true,
            "bedrock" => {
                let route = named_route(model);
                matches!(
                    route,
                    Some(BedrockRoute::ClaudePlatform | BedrockRoute::Mantle)
                ) || (!matches!(route, Some(BedrockRoute::Converse)) && model.contains(CLAUDE))
            }
            "bedrock_mantle" | "vertex_ai" | "azure_ai" => claude,
            "github_copilot" => false,
            _ => {
                select_messages_host(provider).is_some()
                    || provider
                        .parse::<ProviderId>()
                        .ok()
                        .and_then(|identity| messages_api_policy(identity, &self.registry))
                        .is_some()
            }
        }
    }

    // parallel_ai's search config is the only one that overrides supports_rich_search_input
    fn supports_rich_search_input(&self, search_provider: &str) -> bool {
        matches!(
            SearchProviderName::from_str(search_provider),
            Ok(SearchProviderName::ParallelAi)
        )
    }
}
