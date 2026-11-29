use async_trait::async_trait;
use betterlite_anthropic::anthropic_capability_catalog::CatalogSources;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use secrecy::SecretString;

use crate::api::messages_native_execute::entry::MessagesEntryResult;
use crate::api::messages_native_execute::seams::CacheControlHook;
use crate::api::messages_reasoning_route::seams::{BridgePolicy, ProviderResolution};

use super::error::NativeMessagesFailure;

// ProviderConfigManager.get_provider_anthropic_messages_config's answer, or the OpenAI-like pass-through config
pub enum NativeMessagesTarget<C> {
    Provider(C),
    OpenAiLike { cache_control_ttl: bool },
}

// The native call the base handler runs once this dispatcher has formed every argument
pub struct NativeMessagesCall<C> {
    pub target: NativeMessagesTarget<C>,
    pub model: String,
    pub messages: Vec<Json>,
    pub optional_request_params: IndexMap<String, Json>,
    // the handler's api_base argument and get_llm_provider's dynamic_api_base
    pub api_base: Option<String>,
    pub provider_api_base: Option<String>,
    pub api_key: Option<SecretString>,
    pub client: Option<ProxiedClient>,
    pub custom_llm_provider: String,
    pub stream: bool,
    pub is_async: bool,
    pub kwargs: IndexMap<String, Json>,
}

impl<C> NativeMessagesCall<C> {
    // handler.py L656-L660: get_llm_provider's base wins only for a config that asks for it
    #[must_use]
    pub fn resolved_api_base(&self, uses_provider_api_base: bool) -> Option<&str> {
        match &self.provider_api_base {
            Some(base) if uses_provider_api_base => Some(base.as_str()),
            _ => self.api_base.as_deref(),
        }
    }
}

// The base handler's anthropic_messages_handler, supplied by the provider crate that owns the config contract
#[async_trait]
pub trait NativeMessagesPort<C: Send>: Send + Sync {
    async fn execute(
        &self,
        call: NativeMessagesCall<C>,
    ) -> Result<MessagesEntryResult, NativeMessagesFailure>;
}

// LiteLLM_Proxy_MCP_Handler._should_use_litellm_mcp_gateway, composed by B081's MCP expander
pub trait McpExpansion: Send + Sync {
    fn expands(&self, tools: &[Json]) -> bool;
}

// Everything the dispatcher asks the composition layer for
pub struct MessagesNativeCallSeams<'seams, Selector: ?Sized> {
    pub selector: &'seams Selector,
    pub provider: &'seams (dyn ProviderResolution + Send + Sync),
    pub bridge: &'seams (dyn BridgePolicy + Send + Sync),
    pub cache: &'seams (dyn CacheControlHook + Send + Sync),
    pub mcp: &'seams (dyn McpExpansion + Send + Sync),
    pub catalogs: &'seams CatalogSources<'seams>,
}
