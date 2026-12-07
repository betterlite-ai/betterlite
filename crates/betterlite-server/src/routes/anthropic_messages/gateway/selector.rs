use betterlite_bedrock::model_routes::{BedrockRoute, named_route};
use betterlite_core::api::messages_native_call::MessagesConfigSelector;
use betterlite_core::messages_host_binding::{MessagesHostConfig, select_messages_host};
use betterlite_models::compatible_api_selection::{MessagesApiPolicy, messages_api_policy};
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::json_provider_registry::JSONProviderRegistry;

const ANTHROPIC: &str = "anthropic";
const BEDROCK: &str = "bedrock";
const CLAUDE: &str = "claude";
#[derive(Clone, Debug)]
pub(crate) enum GatewayMessagesConfig {
    Anthropic,
    VertexAi,
    GithubCopilot,
    Host(MessagesHostConfig),
    Unbuilt(&'static str),
}

#[derive(Clone, Debug)]
pub(crate) struct GatewaySelector {
    registry: JSONProviderRegistry,
}
impl GatewaySelector {
    pub(super) fn new() -> Self {
        Self {
            registry: JSONProviderRegistry::load(),
        }
    }
}

impl MessagesConfigSelector<GatewayMessagesConfig> for GatewaySelector {
    fn select(&self, provider: &str, model: &str) -> Option<GatewayMessagesConfig> {
        if provider == ANTHROPIC {
            return Some(GatewayMessagesConfig::Anthropic);
        }
        if matches!(provider, "minimax" | "deepseek" | "tencent" | "edenai") {
            return select_messages_host(provider).map(GatewayMessagesConfig::Host);
        }
        if provider == BEDROCK {
            return bedrock_arm(model);
        }
        let lowered = model.to_lowercase();
        if provider == "vertex_ai" && lowered.contains(CLAUDE) {
            return Some(GatewayMessagesConfig::VertexAi);
        }
        if provider == "github_copilot" && lowered.contains(CLAUDE) {
            return Some(GatewayMessagesConfig::GithubCopilot);
        }
        if matches!(provider, "bedrock_mantle" | "azure_ai") && lowered.contains(CLAUDE) {
            return Some(GatewayMessagesConfig::Unbuilt(provider_entry(provider)));
        }
        json_provider_arm(provider, &self.registry)
    }
}
fn bedrock_arm(model: &str) -> Option<GatewayMessagesConfig> {
    let route = named_route(model);
    let native = matches!(
        route,
        Some(BedrockRoute::ClaudePlatform | BedrockRoute::Mantle)
    );
    let converse = matches!(route, Some(BedrockRoute::Converse));
    if native || (!converse && model.contains(CLAUDE)) {
        return Some(GatewayMessagesConfig::Unbuilt(provider_entry(BEDROCK)));
    }
    None
}

fn json_provider_arm(
    provider: &str,
    registry: &JSONProviderRegistry,
) -> Option<GatewayMessagesConfig> {
    let identity: ProviderId = provider.parse().ok()?;
    let policy = messages_api_policy(identity, registry)?;
    match policy {
        MessagesApiPolicy::Deepseek => {
            select_messages_host(provider).map(GatewayMessagesConfig::Host)
        }
        MessagesApiPolicy::Json(_) => {
            Some(GatewayMessagesConfig::Unbuilt(provider_entry(provider)))
        }
    }
}
fn provider_entry(provider: &str) -> &'static str {
    match provider {
        "bedrock" => "anthropic_messages_bedrock",
        "bedrock_mantle" => "anthropic_messages_bedrock_mantle",
        "vertex_ai" => "anthropic_messages_vertex_ai",
        "azure_ai" => "anthropic_messages_azure_ai",
        "github_copilot" => "anthropic_messages_github_copilot",
        "meta" => "anthropic_messages_meta",
        "prism" => "anthropic_messages_prism",
        "cortecs" => "anthropic_messages_cortecs",
        "sail" => "anthropic_messages_sail",
        _ => "anthropic_messages",
    }
}
