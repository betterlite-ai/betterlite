use std::sync::Arc;

use crate::messages_call::MessagesCallError;
use crate::messages_call::outcome::{MessagesDispatch, MessagesOutcome};
use crate::server::error::ChatCallsError;
use crate::state::ServerState;
use async_trait::async_trait;
use betterlite_config::types::Config;
use betterlite_context::anthropic_catalog_lookup::error::CatalogLookupError;
use betterlite_core::api::messages_native_call::records::{BehaviorSettings, CallSettings};
use betterlite_core::api::messages_native_execute::seams::MessagesInterceptor;
use betterlite_core::api::summary_model_access::settings::read_summary_settings;
use betterlite_core::vertex_embedding_dispatch::VertexEmbeddingDispatchError;
use betterlite_logging::logging_state::LoggingStateError;
use betterlite_models::catalog::CatalogError;
use betterlite_models::model_metadata_resolution::names::ModelCostMapError;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_redact::error::RedactionError;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_tokenizer::count::error::CountError;
use betterlite_vertex::credential_sources::sdk::{
    CredentialClock, GoogleAuth, HttpPolicy, SystemClock,
};
use thiserror::Error;

mod bridge;
mod cache;
mod chat;
mod chunk_source;
mod context;
mod entry_error;
mod host;
mod optional_params;
mod policies;
mod port;
mod projection;
mod render;
mod selector;
mod service;
mod standins;
mod tests;
pub(crate) use chat::GatewayChatCompletion;
pub(crate) use selector::{GatewayMessagesConfig, GatewaySelector};

#[derive(Debug, Error)]
pub(crate) enum GatewaySetupError {
    #[error("the bundled catalog could not be read")]
    Asset(#[source] CatalogError),
    #[error("the bundled catalog is not JSON")]
    CatalogJson(#[source] serde_json::Error),
    #[error("the model cost map is invalid")]
    CostMap(#[source] ModelCostMapError),
    #[error("the candidate patterns are invalid")]
    Patterns(#[source] CatalogLookupError),
    #[error("the redactor is invalid")]
    Redactor(#[source] RedactionError),
    #[error("the token counter could not be built")]
    Counter(#[source] CountError),
    #[error("the chat calls could not be built")]
    Chat(#[source] ChatCallsError),
    #[error("the logging state is invalid")]
    Logging(#[source] LoggingStateError),
    #[error("the Vertex deployment settings are invalid")]
    VertexDispatch(#[source] VertexEmbeddingDispatchError),
}
pub(crate) struct GatewayMessagesDispatch {
    parts: Arc<GatewayParts>,
    interceptors: Arc<[Arc<dyn MessagesInterceptor>]>,
}

pub(super) struct GatewayParts {
    pub(super) settings: CallSettings,
    pub(super) summary_model: Option<String>,
    pub(super) executor: Arc<ChatExecutor>,
    host: Result<Arc<host::GatewayHost>, Arc<GatewaySetupError>>,
    pub(super) selector: GatewaySelector,
    pub(super) chat: Result<GatewayChatCompletion, GatewaySetupError>,
    pub(super) polyfill: Result<context::GatewayPolyfill, GatewaySetupError>,
    pub(super) cache: cache::GatewayCache,
    pub(super) redactor: Result<Arc<Redactor>, GatewaySetupError>,
}
impl GatewayMessagesDispatch {
    pub(crate) fn new(
        state: &ServerState,
        interceptors: Arc<[Arc<dyn MessagesInterceptor>]>,
        clock: host::Clock,
    ) -> Self {
        let google = GoogleAuth {
            client: state.executor.client.clone(),
            policy: HttpPolicy::default(),
        };
        let vertex_clock: Arc<dyn CredentialClock> = Arc::new(SystemClock);
        Self::new_with_vertex_auth(state, interceptors, clock, google, vertex_clock)
    }

    fn new_with_vertex_auth(
        state: &ServerState,
        interceptors: Arc<[Arc<dyn MessagesInterceptor>]>,
        clock: host::Clock,
        vertex_google: GoogleAuth,
        vertex_credential_clock: Arc<dyn CredentialClock>,
    ) -> Self {
        let config = &state.config;
        let executor = Arc::clone(&state.executor);
        let host = host::build(
            config,
            executor.client.clone(),
            Arc::clone(&state.shared.bundled_catalog),
            &state.shared.environment,
            state.shared.aws_credentials.clone(),
            clock,
            vertex_google,
            vertex_credential_clock,
        )
        .map(Arc::new)
        .map_err(Arc::new);
        Self {
            parts: Arc::new(GatewayParts {
                settings: call_settings(config),
                summary_model: read_summary_settings(Some(&config.sections.summary_model_access)).0,
                executor: Arc::clone(&executor),
                host,
                selector: GatewaySelector::new(),
                chat: GatewayChatCompletion::new(config, executor, state),
                polyfill: context::GatewayPolyfill::new(config, &state.executor),
                cache: cache::GatewayCache::new(config, &state.shared.environment),
                redactor: Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH)
                    .map(Arc::new)
                    .map_err(GatewaySetupError::Redactor),
            }),
            interceptors,
        }
    }
}

#[async_trait]
impl MessagesDispatch for GatewayMessagesDispatch {
    async fn dispatch(&self, data: JsonMap) -> Result<MessagesOutcome, MessagesCallError> {
        service::dispatch_with(
            &self.parts,
            self.interceptors.as_ref(),
            &policies::GatewayMcp,
            data,
        )
        .await
    }
}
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
