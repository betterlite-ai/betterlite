use std::sync::{Arc, Mutex};

use crate::app::inference::failure_logging::FailureExit;
use crate::app::inference::success_logging::SuccessExit;
use crate::messages_call::MessagesCallError;
use crate::messages_call::outcome::{MessagesDispatch, MessagesOutcome};
use crate::server::error::ChatCallsError;
use crate::state::ServerState;
use async_trait::async_trait;
use betterlite_config::types::Config;
use betterlite_context::anthropic_catalog_lookup::error::CatalogLookupError;
use betterlite_core::api::messages_native_call::records::{BehaviorSettings, CallSettings};
use betterlite_core::api::messages_native_execute::seams::MessagesInterceptor;
use betterlite_core::vertex_embedding_dispatch::VertexEmbeddingDispatchError;
use betterlite_logging::logging_state::{LoggingState, LoggingStateError};
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_redact::secret::Redactor;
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
mod live_keys;
mod optional_params;
mod policies;
mod port;
mod projection;
mod render;
pub(crate) mod router_messages;
mod selector;
mod service;
mod standins;
mod stream_logging;
mod summary_call;
mod tests;
pub(crate) use chat::GatewayChatCompletion;
pub(crate) use selector::{GatewayMessagesConfig, GatewaySelector};

#[derive(Debug, Error)]
pub(crate) enum GatewaySetupError {
    #[error("the candidate patterns are invalid")]
    Patterns(#[source] CatalogLookupError),
    #[error("the token counter could not be built")]
    Counter(#[source] CountError),
    #[error("the chat calls could not be built")]
    Chat(#[source] Arc<ChatCallsError>),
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
    host: Result<Arc<host::GatewayHost>, Arc<GatewaySetupError>>,
    pub(super) selector: GatewaySelector,
    pub(super) chat: Result<GatewayChatCompletion, GatewaySetupError>,
    pub(super) polyfill: Result<context::GatewayPolyfill, GatewaySetupError>,
    pub(super) cache: cache::GatewayCache,
    pub(super) redactor: Arc<Redactor>,
    // what a bridged reply and the summary call log through; None when the logging wiring did not start
    pub(super) success: Option<SuccessExit>,
    // what a native stream logs through; None when the logging wiring did not start
    pub(super) streams: Option<Arc<stream_logging::NativeStreams>>,
    // the wrapper's failure exit a broken bridged stream and a failed summary call log through; None when its runtime did not build
    pub(super) failure: Option<Arc<FailureExit>>,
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
        let host = host::build(state, clock, vertex_google, vertex_credential_clock)
            .map(Arc::new)
            .map_err(Arc::new);
        let success = SuccessExit::for_server(state)
            .inspect_err(
                |error| tracing::error!(%error, "the messages gateway logs no bridged success"),
            )
            .ok();
        let failure = FailureExit::for_server(state).ok().map(Arc::new);
        Self {
            parts: Arc::new(GatewayParts {
                settings: call_settings(config),
                host,
                selector: GatewaySelector::new(),
                chat: shared_chat(state),
                polyfill: context::GatewayPolyfill::new(state, success.clone(), failure.clone()),
                cache: cache::GatewayCache::new(
                    config,
                    &state.shared.environment,
                    Arc::clone(&state.shared.config_sync.runtime_overrides),
                    Arc::clone(&state.shared.model_cost),
                ),
                redactor: Arc::clone(&state.redactor),
                streams: success.as_ref().map(|exit| {
                    Arc::new(stream_logging::NativeStreams {
                        shared: Arc::clone(&state.shared),
                        callbacks: Arc::clone(&exit.handler),
                        redactor: Arc::clone(&state.redactor),
                    })
                }),
                success,
                failure,
            }),
            interceptors,
        }
    }
}

// the server's chat calls without a request's context; each bridged call gets its own
fn shared_chat(state: &ServerState) -> Result<GatewayChatCompletion, GatewaySetupError> {
    state
        .chat_calls()
        .map(|calls| GatewayChatCompletion {
            calls,
            context: None,
        })
        .map_err(GatewaySetupError::Chat)
}

#[async_trait]
impl MessagesDispatch for GatewayMessagesDispatch {
    async fn dispatch(
        &self,
        data: JsonMap,
        logging: Option<Arc<Mutex<LoggingState>>>,
    ) -> Result<MessagesOutcome, MessagesCallError> {
        let interceptors = self.interceptors.as_ref();
        service::dispatch_with(
            &self.parts,
            interceptors,
            &policies::GatewayMcp,
            data,
            logging,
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
