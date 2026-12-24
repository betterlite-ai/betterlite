mod tests;

use betterlite_models::compatible_api_selection::{MessagesApiPolicy, messages_api_policy};
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::json_provider_registry::JSONProviderRegistry;

use crate::api::messages_native_call::MessagesConfigSelector;
use crate::json_messages_policy::JsonMessagesPolicy;
use crate::messages_host_binding::{MessagesHostConfig, MessagesHostSelector, NativeHost};

const CLAUDE: &str = "claude";

// one provider arm; Send + Sync since one chain serves every request of a gateway
pub type ChainLink<Config> = Box<dyn MessagesConfigSelector<Config> + Send + Sync>;

// get_provider_anthropic_messages_config: the first arm that answers decides
pub struct MessagesSelectorChain<Config> {
    links: Vec<ChainLink<Config>>,
}

impl<Config> MessagesConfigSelector<Config> for MessagesSelectorChain<Config> {
    fn select(&self, provider: &str, model: &str) -> Option<Config> {
        self.links
            .iter()
            .find_map(|link| link.select(provider, model))
    }
}

// the arms each provider task builds, left None until it merges one, and how Config carries a host config answer
pub struct ChainLinks<Config> {
    pub anthropic: Option<ChainLink<Config>>,
    pub bedrock: Option<ChainLink<Config>>,
    pub bedrock_mantle: Option<ChainLink<Config>>,
    pub vertex_ai: Option<ChainLink<Config>>,
    pub azure_ai: Option<ChainLink<Config>>,
    pub github_copilot: Option<ChainLink<Config>>,
    // the host arms and the JSON tail both answer a MessagesHostConfig
    pub host: fn(MessagesHostConfig) -> Config,
    pub registry: JSONProviderRegistry,
}

// LiteLLM's elif order; the claude-only arms let any other model reach the JSON tail
#[must_use]
pub fn messages_selector_chain<Config>(links: ChainLinks<Config>) -> MessagesSelectorChain<Config>
where
    Config: 'static,
{
    let claude_only =
        |link: ChainLink<Config>| -> ChainLink<Config> { Box::new(ClaudeOnly { link }) };
    let host: ChainLink<Config> = Box::new(Lifted {
        selector: MessagesHostSelector,
        lift: links.host,
    });
    let tail: ChainLink<Config> = Box::new(Lifted {
        selector: JsonTail {
            registry: links.registry,
        },
        lift: links.host,
    });
    let ordered = [
        links.anthropic,
        links.bedrock,
        links.bedrock_mantle.map(claude_only),
        links.vertex_ai.map(claude_only),
        links.azure_ai.map(claude_only),
        Some(host),
        links.github_copilot.map(claude_only),
        Some(tail),
    ];
    MessagesSelectorChain {
        links: ordered.into_iter().flatten().collect(),
    }
}

struct ClaudeOnly<Config> {
    link: ChainLink<Config>,
}

impl<Config> MessagesConfigSelector<Config> for ClaudeOnly<Config> {
    fn select(&self, provider: &str, model: &str) -> Option<Config> {
        if model.to_lowercase().contains(CLAUDE) {
            return self.link.select(provider, model);
        }
        None
    }
}

// B8580 and the JSON tail answer host configs, so each answer is lifted into the caller's Config
struct Lifted<Selector, Answer, Config> {
    selector: Selector,
    lift: fn(Answer) -> Config,
}

impl<Selector, Answer, Config> MessagesConfigSelector<Config> for Lifted<Selector, Answer, Config>
where
    Selector: MessagesConfigSelector<Answer>,
{
    fn select(&self, provider: &str, model: &str) -> Option<Config> {
        self.selector.select(provider, model).map(self.lift)
    }
}

// B1440's JSON tail: a registered provider whose supported_endpoints list /v1/messages, as the host config that sends it
struct JsonTail {
    registry: JSONProviderRegistry,
}

impl MessagesConfigSelector<MessagesHostConfig> for JsonTail {
    fn select(&self, provider: &str, _model: &str) -> Option<MessagesHostConfig> {
        let identity: ProviderId = provider.parse().ok()?;
        match messages_api_policy(identity, &self.registry)? {
            MessagesApiPolicy::Deepseek => Some(MessagesHostConfig::Native(NativeHost::DeepSeek)),
            MessagesApiPolicy::Json(slug) => {
                let descriptor = self.registry.providers.get(&slug)?.clone();
                Some(MessagesHostConfig::Json(Box::new(JsonMessagesPolicy {
                    descriptor,
                })))
            }
        }
    }
}
