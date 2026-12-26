use std::sync::Arc;

use crate::app::inference::google_sdk_call::converted;
use crate::app::inference::router_calls::stream_facts::StreamFacts;
use crate::app::inference::router_completion::RouterSeam;
use crate::app::inference::router_routing::failure::class_failure;
use crate::app::inference::sdk_hooks::SdkHooks;
use crate::app::inference::sdk_hooks::messages::{pre_call, settle, status_class};
use crate::messages_call::MessagesCallError;
use crate::messages_call::outcome::{MessagesDispatch, MessagesOutcome};
use crate::proxy_logging::state::ProxyLogging;
use crate::server::error::ChatCallsError;
use crate::state::ServerState;
use crate::state::sdk_callbacks::Slot as CallbackSlot;
use async_trait::async_trait;
use betterlite_anthropic::anthropic_capability_catalog::CatalogSources;
use betterlite_config::types::Config;
use betterlite_context::anthropic_catalog_lookup::error::CatalogLookupError;
use betterlite_core::api::messages_dispatch::MessagesPublicDispatch;
use betterlite_core::api::messages_dispatch::records::MessagesDispatchInput;
use betterlite_core::api::messages_native_call::records::{
    BehaviorSettings, CallSettings, MessagesForwardCall,
};
use betterlite_core::api::messages_native_call::seams::MessagesNativeCallSeams;
use betterlite_core::api::messages_native_execute::seams::MessagesInterceptor;
use betterlite_core::messages_selector_chain::MessagesSelectorChain;
use betterlite_core::vertex_embedding_dispatch::VertexEmbeddingDispatchError;
use betterlite_logging::logging_state::LoggingStateError;
use betterlite_models::catalog::CatalogError;
use betterlite_models::model_metadata_resolution::names::ModelCostMapError;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_provider::api::messages_native_prepare::anthropic_send::failure::{
    FailureContext, MessagesFailure,
};
use betterlite_redact::error::RedactionError;
use betterlite_redact::secret::Redactor;
use betterlite_router_ports::call_ports::messages_call::CONTEXT_CLASS;
use betterlite_router_ports::call_ports::{
    MessagesDispatchResult as RouterDispatch, MessagesDispatcher,
};
use betterlite_sdk::call_wrapper::error::class_name;
use betterlite_sdk::router_generic::ports::MessagesCallAnswer;
use betterlite_tokenizer::count::error::CountError;
use betterlite_vertex::credential_sources::sdk::{
    CredentialClock, GoogleAuth, HttpPolicy, SystemClock,
};
use chrono::Utc;
use thiserror::Error;

mod bridge;
mod cache;
mod chat;
mod chunk_source;
mod context;
mod entry_error;
mod host;
mod optional_params;
mod parts;
mod policies;
mod port;
mod projection;
mod render;
mod selector;
mod service;
mod standins;
mod tests;
pub(crate) use chat::GatewayChatCompletion;
pub(crate) use selector::{GatewayMessagesConfig, gateway_selector};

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
    callbacks: CallbackSlot,
    logging: Arc<ProxyLogging>,
}

pub(super) struct GatewayParts {
    pub(super) settings: CallSettings,
    pub(super) summary_model: Option<String>,
    pub(super) executor: Arc<ChatExecutor>,
    host: Result<Arc<host::GatewayHost>, Arc<GatewaySetupError>>,
    pub(super) selector: MessagesSelectorChain<GatewayMessagesConfig>,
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
        let rows = parts::GatewayRows {
            config: &state.config,
            executor: Arc::clone(&state.executor),
            chat: GatewayChatCompletion::new(&state.config, Arc::clone(&state.executor), state),
        };
        let built =
            parts::gateway_parts(state, rows, clock, vertex_google, vertex_credential_clock);
        Self {
            parts: Arc::new(built),
            interceptors,
            callbacks: state.sdk_callbacks.clone(),
            logging: Arc::clone(&state.shared.proxy_logging),
        }
    }
}

// litellm.anthropic_messages under its client wrapper: the deployment hooks of one list read run around the send
#[async_trait]
impl MessagesDispatch for GatewayMessagesDispatch {
    async fn dispatch(&self, data: JsonMap) -> Result<MessagesOutcome, MessagesCallError> {
        let hooks = SdkHooks::snapshot(&self.callbacks, &self.logging)
            .map_err(|error| render::plain(error.to_string()))?;
        let request = pre_call(&hooks, data).await?;
        let hooked = converted(&request).map_err(|class| class_failure(&class))?;
        let sent = service::dispatch_with(
            &self.parts,
            self.interceptors.as_ref(),
            &hooks,
            &policies::GatewayMcp,
            hooked,
        )
        .await;
        settle(&hooks, &request, sent).await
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

// The router's anthropic_messages executor: B1134's native dispatch over the route's own seams, without the route's entry pipeline
pub(crate) struct GatewayRouterMessages {
    parts: Arc<GatewayParts>,
    host: Arc<host::GatewayHost>,
}

impl GatewayRouterMessages {
    // the seam's rows and ChatCalls, so a user_config row never resolves to a config.yaml deployment or its key
    pub(crate) fn new(
        state: &ServerState,
        seam: &RouterSeam<'_>,
    ) -> Result<Self, Arc<GatewaySetupError>> {
        let clock: host::Clock = Arc::new(|| Utc::now().fixed_offset());
        let google = GoogleAuth {
            client: state.executor.client.clone(),
            policy: HttpPolicy::default(),
        };
        let chat = GatewayChatCompletion {
            calls: Arc::clone(&seam.calls),
            context: None,
        };
        let rows = parts::GatewayRows {
            config: seam.config,
            executor: Arc::clone(&seam.calls.executor),
            chat: Ok(chat),
        };
        let built = parts::gateway_parts(state, rows, clock, google, Arc::new(SystemClock));
        let parts = Arc::new(built);
        let host = parts.host.clone()?;
        Ok(Self { parts, host })
    }
}

#[async_trait]
impl MessagesDispatcher for GatewayRouterMessages {
    async fn dispatch(
        &self,
        mut input: MessagesDispatchInput,
    ) -> Result<RouterDispatch, MessagesFailure> {
        // the router builds its input with the default settings; litellm.anthropic_messages reads the proxy's globals on this path too
        input.settings = self.parts.settings;
        let provider = &self.host.anthropic;
        let bound = input.request.as_ref();
        let model = bound.map_or_else(String::new, |request| request.model.clone());
        let catalogs = CatalogSources {
            patterns: &provider.patterns,
            runtime: &provider.source,
            packaged: &provider.source,
        };
        let cost = policies::GatewayMetadata {
            cost: &provider.map,
        };
        let bridge = policies::GatewayBridge {
            capabilities: policies::GatewayBridgeCapabilities { metadata: &cost },
        };
        let native = MessagesNativeCallSeams {
            selector: &self.parts.selector,
            provider,
            bridge: &bridge,
            cache: &self.parts.cache,
            mcp: &policies::GatewayMcp,
            catalogs: &catalogs,
        };
        let context = FailureContext {
            model: &model,
            provider: bound.and_then(|request| request.custom_llm_provider.as_deref()),
            redactor: self.redactor(),
        };
        let native_port = port::GatewayNativePort {
            host: Ok(Arc::clone(&self.host)),
        };
        let dispatched = MessagesPublicDispatch { native: &native }
            .dispatch::<GatewayMessagesConfig, port::GatewayNativePort>(&input, &native_port)
            .await
            .map_err(|error| context.dispatch(&error))?;
        Ok(RouterDispatch {
            result: dispatched.outcome,
            source: Arc::new(StreamFacts { model }),
        })
    }

    async fn chat(&self, call: MessagesForwardCall) -> Result<MessagesCallAnswer, MessagesFailure> {
        let model = call.model.clone();
        let answer = bridge::chat_entry(&self.parts, &self.host, call)
            .await
            .map_err(chat_failure)?;
        Ok(MessagesCallAnswer {
            answer,
            source: Arc::new(StreamFacts { model }),
        })
    }

    fn redactor(&self) -> &Redactor {
        &self.host.anthropic.redactor
    }
}

// the chat bridge fails with OpenAI wire types, and the router's failure table reads LiteLLM class names
pub(crate) fn chat_failure(error: MessagesCallError) -> MessagesFailure {
    // the polyfill's own error keeps LiteLLM's class name, so the router hands it back for the route's context branch
    if let MessagesCallError::Context(context) = error {
        return MessagesFailure::with_status(context.status, CONTEXT_CLASS, context.message);
    }
    let status = error.status();
    // the class a provider error that names none gets; a status below 400 maps to no class, so it stays an APIError
    let fallback = status_class(status, "").map_or("APIError", |class| class_name(&class));
    let MessagesCallError::Call(failure) = error else {
        return MessagesFailure::with_status(status, fallback, error.to_string());
    };
    let class = failure
        .error_type
        .filter(|named| named.starts_with(char::is_uppercase))
        .unwrap_or_else(|| String::from(fallback));
    MessagesFailure {
        class,
        message: failure.message,
        status: failure.status,
        model: None,
        provider: None,
    }
}
