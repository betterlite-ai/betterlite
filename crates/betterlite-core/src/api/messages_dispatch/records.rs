use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use secrecy::SecretString;
use serde::Deserialize;

use crate::api::messages_native_call::records::{
    CallSettings, MessagesNativeCallResult, MessagesNativeRequest,
};

// The public call both entries hand over: bind()'s arguments, or none when it could not bind them
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MessagesDispatchInput {
    // _public_request's `fields is None`: the legacy signature did not bind, so nothing projects
    pub request: Option<MessagesNativeRequest>,
    #[serde(default)]
    pub settings: CallSettings,
    // the caller's **kwargs, the mapping the native request hands on
    #[serde(default)]
    pub forwarded: IndexMap<String, Json>,
}

// rust_bridge.catalog.Route.MESSAGES: the only route context this module builds
pub const MESSAGES_ROUTE: &str = "messages";

// LiteLLMMessagesRequest: the request _public_request projects from the bound public arguments
#[derive(Debug, Clone)]
pub struct MessagesPublicRequest {
    pub model: String,
    pub messages: Vec<Json>,
    pub max_tokens: i64,
    pub stream: bool,
    pub api_key: Option<SecretString>,
    pub api_base: Option<String>,
    pub custom_llm_provider: Option<String>,
    // the caller's **kwargs, handed on as the native request's mapping
    pub kwargs: IndexMap<String, Json>,
}

// _context's RouteContext for Route.MESSAGES
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessagesRouteContext {
    pub route: &'static str,
    pub provider: Option<String>,
    pub model: String,
}

// What the public entries answer: the projected request, its route context and the executor's result
pub struct MessagesDispatchResult {
    pub request: MessagesPublicRequest,
    pub context: MessagesRouteContext,
    pub outcome: MessagesNativeCallResult,
}
