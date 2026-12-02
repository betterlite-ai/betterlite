use betterlite_bedrock::model_routes::{BedrockRoute, named_route};
use betterlite_core::api::messages_native_call::MessagesConfigSelector;
use betterlite_core::messages_host_binding::{MessagesHostConfig, select_messages_host};
use betterlite_models::compatible_api_selection::{MessagesApiPolicy, messages_api_policy};
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::json_provider_registry::JSONProviderRegistry;

const ANTHROPIC: &str = "anthropic";
const BEDROCK: &str = "bedrock";
const CLAUDE: &str = "claude";

// get_provider_anthropic_messages_config's arms, in LiteLLM's order, plus the native arms no port sends yet.
#[derive(Clone, Debug)]
pub(crate) enum GatewayMessagesConfig {
    Anthropic,
    Host(MessagesHostConfig),
    Unbuilt(&'static str),
}

// utils.py L8937-L9010: the anthropic arm matches every model, the claude-only arms match on the model text.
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
        if matches!(
            provider,
            "bedrock_mantle" | "vertex_ai" | "azure_ai" | "github_copilot"
        ) && lowered.contains(CLAUDE)
        {
            return Some(GatewayMessagesConfig::Unbuilt(static_entry(provider)));
        }
        json_provider_arm(provider, &self.registry)
    }
}

// bedrock/common_utils.py L1518-L1560: the platform and mantle routes first, then Converse opts out, then claude.
fn bedrock_arm(model: &str) -> Option<GatewayMessagesConfig> {
    let route = named_route(model);
    let native = matches!(
        route,
        Some(BedrockRoute::ClaudePlatform | BedrockRoute::Mantle)
    );
    let converse = matches!(route, Some(BedrockRoute::Converse));
    if native || (!converse && model.contains(CLAUDE)) {
        return Some(GatewayMessagesConfig::Unbuilt(static_entry(BEDROCK)));
    }
    None
}

// B1440's JSON providers Anthropic answers natively, each named by the entry a missing port fails with.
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
        MessagesApiPolicy::Json(_) => Some(GatewayMessagesConfig::Unbuilt(json_entry(provider))),
    }
}

// The not-built failure names a static entry, so the JSON providers with their own name spell it out.
fn json_entry(provider: &str) -> &'static str {
    match provider {
        "meta" => "anthropic_messages_meta",
        "prism" => "anthropic_messages_prism",
        "cortecs" => "anthropic_messages_cortecs",
        "sail" => "anthropic_messages_sail",
        _ => "anthropic_messages",
    }
}

fn static_entry(provider: &str) -> &'static str {
    match provider {
        "bedrock" => "anthropic_messages_bedrock",
        "bedrock_mantle" => "anthropic_messages_bedrock_mantle",
        "vertex_ai" => "anthropic_messages_vertex_ai",
        "azure_ai" => "anthropic_messages_azure_ai",
        "github_copilot" => "anthropic_messages_github_copilot",
        _ => "anthropic_messages",
    }
}
