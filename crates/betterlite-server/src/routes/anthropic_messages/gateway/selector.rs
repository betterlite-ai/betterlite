use betterlite_bedrock::model_routes::{BedrockRoute, named_route};
use betterlite_core::api::messages_native_call::MessagesConfigSelector;
use betterlite_core::messages_host_binding::MessagesHostConfig;
use betterlite_core::messages_selector_chain::{
    ChainLink, ChainLinks, MessagesSelectorChain, messages_selector_chain,
};
use betterlite_models::json_provider_registry::JSONProviderRegistry;

const ANTHROPIC: &str = "anthropic";
const BEDROCK: &str = "bedrock";
const BEDROCK_MANTLE: &str = "bedrock_mantle";
const AZURE_AI: &str = "azure_ai";
const CLAUDE: &str = "claude";
#[derive(Clone, Debug)]
pub(crate) enum GatewayMessagesConfig {
    Anthropic,
    VertexAi,
    GithubCopilot,
    Host(MessagesHostConfig),
    Unbuilt(&'static str),
}

// the gateway's arms in core's chain; the providers no port sends yet answer Unbuilt, and the JSON tail answers a host config
pub(crate) fn gateway_selector() -> MessagesSelectorChain<GatewayMessagesConfig> {
    let arm = |provider: &'static str,
               config: GatewayMessagesConfig|
     -> Option<ChainLink<GatewayMessagesConfig>> {
        Some(Box::new(ProviderArm { provider, config }))
    };
    messages_selector_chain(ChainLinks {
        anthropic: arm(ANTHROPIC, GatewayMessagesConfig::Anthropic),
        bedrock: Some(Box::new(BedrockArm)),
        bedrock_mantle: arm(
            BEDROCK_MANTLE,
            GatewayMessagesConfig::Unbuilt("anthropic_messages_bedrock_mantle"),
        ),
        vertex_ai: arm("vertex_ai", GatewayMessagesConfig::VertexAi),
        azure_ai: arm(
            AZURE_AI,
            GatewayMessagesConfig::Unbuilt("anthropic_messages_azure_ai"),
        ),
        github_copilot: arm("github_copilot", GatewayMessagesConfig::GithubCopilot),
        host: GatewayMessagesConfig::Host,
        registry: JSONProviderRegistry::load(),
    })
}

// an arm that answers one config for its provider; the chain adds the claude check where LiteLLM has one
struct ProviderArm {
    provider: &'static str,
    config: GatewayMessagesConfig,
}

impl MessagesConfigSelector<GatewayMessagesConfig> for ProviderArm {
    fn select(&self, provider: &str, _model: &str) -> Option<GatewayMessagesConfig> {
        (provider == self.provider).then(|| self.config.clone())
    }
}

struct BedrockArm;

impl MessagesConfigSelector<GatewayMessagesConfig> for BedrockArm {
    fn select(&self, provider: &str, model: &str) -> Option<GatewayMessagesConfig> {
        if provider != BEDROCK {
            return None;
        }
        let route = named_route(model);
        let native = matches!(
            route,
            Some(BedrockRoute::ClaudePlatform | BedrockRoute::Mantle)
        );
        let converse = matches!(route, Some(BedrockRoute::Converse));
        if native || (!converse && model.contains(CLAUDE)) {
            return Some(GatewayMessagesConfig::Unbuilt("anthropic_messages_bedrock"));
        }
        None
    }
}
