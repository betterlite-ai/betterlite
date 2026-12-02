use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::types::Config;
use betterlite_core::api::messages_native_call::records::{BehaviorSettings, CallSettings};
use betterlite_core::api::messages_native_execute::seams::MessagesInterceptor;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};

use crate::messages_call::MessagesCallError;
use crate::messages_call::outcome::{MessagesDispatch, MessagesOutcome};
use crate::state::ServerState;

mod bridge;
mod cache;
mod chat;
mod context;
mod host;
mod policies;
mod port;
mod render;
mod selector;
mod service;
mod tests;

pub(crate) use chat::GatewayChatCompletion;
pub(crate) use port::GatewayNativePort;
pub(crate) use selector::{GatewayMessagesConfig, GatewaySelector};

// The production /v1/messages dispatch over B1118's entry, B1134's public call and the native and chat ports.
pub(crate) struct GatewayMessagesDispatch {
    parts: Arc<GatewayParts>,
    interceptors: Arc<[Arc<dyn MessagesInterceptor>]>,
}

// Everything one dispatch of this route may need, built once from the server state.
pub(super) struct GatewayParts {
    pub(super) settings: CallSettings,
    pub(super) summary_model: Option<String>,
    pub(super) executor: Arc<ChatExecutor>,
    pub(super) host: Result<Arc<host::GatewayHost>, String>,
    pub(super) selector: GatewaySelector,
    pub(super) chat: Result<GatewayChatCompletion, String>,
    pub(super) polyfill: Result<context::GatewayPolyfill, String>,
    pub(super) cache: cache::GatewayCache,
    pub(super) redactor: Result<Arc<Redactor>, String>,
}

impl GatewayMessagesDispatch {
    // This route passes an empty interceptor slice; B987 puts the advisor in it from the route state.
    pub(crate) fn new(
        state: &ServerState,
        interceptors: Arc<[Arc<dyn MessagesInterceptor>]>,
    ) -> Self {
        let config = &state.config;
        let executor = Arc::clone(&state.executor);
        let host = host::build(
            config,
            executor.client.clone(),
            Arc::clone(&state.shared.bundled_catalog),
        )
        .map(Arc::new);
        Self {
            parts: Arc::new(GatewayParts {
                settings: call_settings(config),
                summary_model: config
                    .sections
                    .summary_model_access
                    .context_management_summary_model
                    .clone(),
                executor: Arc::clone(&executor),
                host,
                selector: GatewaySelector::new(),
                chat: GatewayChatCompletion::new(
                    config,
                    executor,
                    &state.anthropic_runtime,
                    &state.azure_runtime,
                    &state.regional_runtime,
                ),
                polyfill: context::GatewayPolyfill::new(config, &state.executor),
                cache: cache::GatewayCache::new(config),
                redactor: Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH)
                    .map(Arc::new)
                    .map_err(|error| error.to_string()),
            }),
            interceptors,
        }
    }
}

#[async_trait]
impl MessagesDispatch for GatewayMessagesDispatch {
    async fn dispatch(&self, data: JsonMap) -> Result<MessagesOutcome, MessagesCallError> {
        service::dispatch(&self.parts, self.interceptors.as_ref(), data).await
    }
}

// The settings the declared sections carry, composed the way anthropic_messages_handler reads them.
fn call_settings(config: &Config) -> CallSettings {
    CallSettings {
        default_max_tokens: config.litellm_settings.default_max_tokens,
        use_chat_completions_url: config
            .sections
            .messages_native_call
            .use_chat_completions_url,
        behavior: BehaviorSettings {
            reasoning_auto_summary: config.sections.messages_thinking.reasoning_auto_summary,
            drop_params: config.litellm_settings.drop_params.unwrap_or(false),
        },
    }
}
