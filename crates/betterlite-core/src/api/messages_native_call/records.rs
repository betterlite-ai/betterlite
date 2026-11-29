use betterlite_http::proxy::ProxiedClient;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use secrecy::SecretString;
use serde::Deserialize;
use serde_with::{As, DefaultOnNull};

use super::metadata::AnthropicMetadata;
use crate::api::messages_native_execute::entry::MessagesEntryResult;
use crate::api::messages_options::mock::MockMessage;

// litellm.max_tokens, which constants.DEFAULT_MAX_TOKENS gives an absent request max_tokens
pub const DEFAULT_MAX_TOKENS: i64 = 4096;

// _deployment_passes_through_anthropic_messages' opt-in endpoint
pub const MESSAGES_ENDPOINT: &str = "/v1/messages";

// The kwargs this handler pops before any provider call; none of them may reach a provider as a parameter
pub const PRESANITIZED_KEY: &str = "_litellm_messages_presanitized";
pub const IS_ASYNC_KEY: &str = "is_async";
pub const SKIP_MCP_KEY: &str = "_skip_mcp_handler";

// The kwargs and model_info keys the selection and short-circuits read
pub const COMPACTION_KEY: &str = "compaction";
pub const MOCK_RESPONSE_KEY: &str = "mock_response";
pub const MODEL_INFO_KEY: &str = "model_info";
pub const SUPPORTED_ENDPOINTS_KEY: &str = "supported_endpoints";
pub const CACHE_CONTROL_TTL_KEY: &str = "cache_control_ttl";
pub const DROP_PARAMS_KEY: &str = "drop_params";

// The declared settings behind the two flags and the default this handler applies
#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct BehaviorSettings {
    #[serde(default)]
    pub reasoning_auto_summary: bool,
    #[serde(default)]
    pub drop_params: bool,
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CallSettings {
    #[serde(default = "default_max_tokens")]
    pub default_max_tokens: i64,
    #[serde(default, rename = "use_chat_completions_url_for_anthropic_messages")]
    pub use_chat_completions_url: bool,
    #[serde(default)]
    pub behavior: BehaviorSettings,
}

impl Default for CallSettings {
    fn default() -> Self {
        Self {
            default_max_tokens: DEFAULT_MAX_TOKENS,
            use_chat_completions_url: false,
            behavior: BehaviorSettings::default(),
        }
    }
}

const fn default_max_tokens() -> i64 {
    DEFAULT_MAX_TOKENS
}

// anthropic_messages_handler's declared arguments, with the provider-defined shapes kept as sent
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MessagesNativeRequest {
    pub model: String,
    pub messages: Vec<Json>,
    #[serde(default)]
    pub max_tokens: Option<i64>,
    #[serde(default)]
    pub metadata: Option<Json>,
    #[serde(default)]
    pub stop_sequences: Option<Vec<String>>,
    #[serde(default, deserialize_with = "As::<DefaultOnNull>::deserialize")]
    pub stream: bool,
    #[serde(default)]
    pub system: Option<Json>,
    #[serde(default)]
    pub temperature: Option<f64>,
    #[serde(default)]
    pub thinking: Option<Json>,
    #[serde(default)]
    pub tool_choice: Option<Json>,
    #[serde(default)]
    pub tools: Option<Vec<Json>>,
    #[serde(default)]
    pub top_k: Option<i64>,
    #[serde(default)]
    pub top_p: Option<f64>,
    #[serde(default)]
    pub container: Option<Json>,
    #[serde(default)]
    pub api_base: Option<String>,
    #[serde(default)]
    pub custom_llm_provider: Option<String>,
    // the async wrapper's marker: its messages were sanitized before dispatch
    #[serde(default)]
    pub presanitized: bool,
    // never part of a case or a config file: credentials stay out of every serialized record
    #[serde(skip)]
    pub api_key: Option<SecretString>,
    #[serde(skip)]
    pub client: Option<ProxiedClient>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MessagesNativeCallInput {
    pub request: MessagesNativeRequest,
    #[serde(default)]
    pub settings: CallSettings,
    // the caller's **kwargs: model_info, compaction, mock_response and every provider extra
    #[serde(default)]
    pub forwarded: IndexMap<String, Json>,
}

// The call a following stage runs: the formed arguments after sanitizing, the cache hook and metadata validation
pub struct MessagesForwardCall {
    pub model: String,
    pub max_tokens: i64,
    pub messages: Vec<Json>,
    pub metadata: Option<AnthropicMetadata>,
    pub stop_sequences: Option<Vec<String>>,
    pub stream: bool,
    pub system: Option<Json>,
    pub temperature: Option<f64>,
    pub thinking: Option<Json>,
    pub tool_choice: Option<Json>,
    pub tools: Option<Vec<Json>>,
    pub top_k: Option<i64>,
    pub top_p: Option<f64>,
    pub api_key: Option<SecretString>,
    pub api_base: Option<String>,
    pub client: Option<ProxiedClient>,
    pub custom_llm_provider: String,
    pub is_async: bool,
    pub kwargs: IndexMap<String, Json>,
}

// anthropic_messages_with_mcp's arguments: the resolved model and the container the caller sent
pub struct McpExpansionCall {
    pub call: MessagesForwardCall,
    pub container: Option<Json>,
}

// What the dispatcher hands back: the composer runs the branch this names
pub enum MessagesNativeCallResult {
    Mock(Box<MockMessage>),
    Mcp(Box<McpExpansionCall>),
    Responses(Box<MessagesForwardCall>),
    Chat(Box<MessagesForwardCall>),
    Native(Box<MessagesEntryResult>),
}

// The task's own name for the outcome the composer switches on
pub type MessagesDispatch = MessagesNativeCallResult;
