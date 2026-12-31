use std::sync::{Arc, Mutex, Weak};

use crate::app::inference::google_sdk_call::converted;
use crate::app::inference::router_calls::stream_facts::StreamFacts;
use crate::app::inference::router_routing::failure::class_failure;
use crate::app::inference::sdk_hooks::SdkHooks;
use crate::app::inference::sdk_hooks::messages::{pre_call, settle, status_class};
use crate::messages_call::MessagesCallError;
use crate::messages_call::outcome::{MessagesDispatch, MessagesOutcome};
use crate::proxy_logging::state::ProxyLogging;
use crate::server::ServerError;
use crate::server::error::ChatCallsError;
use crate::state::sdk_callbacks::Slot as CallbackSlot;
use crate::state::shared::Shared;
use async_trait::async_trait;
use betterlite_config::types::Config;
use betterlite_context::anthropic_catalog_lookup::error::CatalogLookupError;
use betterlite_core::api::messages_dispatch::records::MessagesDispatchInput;
use betterlite_core::api::messages_native_call::records::{
    BehaviorSettings, CallSettings, MessagesForwardCall,
};
use betterlite_core::api::messages_native_execute::seams::MessagesInterceptor;
use betterlite_core::messages_selector_chain::MessagesSelectorChain;
use betterlite_core::vertex_embedding_dispatch::VertexEmbeddingDispatchError;
use betterlite_logging::logging_state::{LoggingState, LoggingStateError};
use betterlite_models::catalog::CatalogError;
use betterlite_models::model_metadata_resolution::names::ModelCostMapError;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_provider::api::messages_native_prepare::anthropic_send::failure::{
    FailureContext, MessagesFailure,
};
use betterlite_redact::secret::Redactor;
use betterlite_router_ports::call_ports::messages_call::CONTEXT_CLASS;
use betterlite_router_ports::call_ports::{
    MessagesDispatchResult as RouterDispatch, MessagesDispatcher,
};
use betterlite_sdk::call_wrapper::error::class_name;
use betterlite_sdk::router_generic::ports::{MessagesCallAnswer, MessagesLog};
use betterlite_tokenizer::count::error::CountError;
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
mod parts;
mod policies;
mod port;
mod projection;
mod render;
mod selector;
mod service;
mod standins;
pub(crate) mod stream_logging;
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
    #[error("the token counter could not be built")]
    Counter(#[source] CountError),
    #[error("the chat calls could not be built")]
    Chat(#[source] Arc<ChatCallsError>),
    #[error("the logging state is invalid")]
    Logging(#[source] LoggingStateError),
    #[error("the success logger could not be built: {0}")]
    Success(#[source] Box<ServerError>),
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
    pub(super) redactor: Arc<Redactor>,
    // weak, so a dispatcher held anywhere under Shared never keeps Shared alive
    pub(super) shared: Weak<Shared>,
}

// litellm.anthropic_messages under its client wrapper: the deployment hooks of one list read run around the send
#[async_trait]
impl MessagesDispatch for GatewayMessagesDispatch {
    async fn dispatch(
        &self,
        data: JsonMap,
        logging: Option<Arc<Mutex<LoggingState>>>,
    ) -> Result<MessagesOutcome, MessagesCallError> {
        let mut attempt = self.parts.attempt(logging.as_ref());
        let result = async {
            let hooks = SdkHooks::snapshot(&self.callbacks, &self.logging)
                .map_err(|error| render::plain(error.to_string()))?;
            let request = pre_call(&hooks, data).await?;
            let hooked = converted(&request).map_err(|class| class_failure(&class))?;
            let entry = service::EntryHooks {
                interceptors: self.interceptors.as_ref(),
                sdk: &hooks,
                attempt: attempt.as_ref(),
            };
            let sent =
                service::dispatch_with(&self.parts, entry, &policies::GatewayMcp, hooked, logging)
                    .await;
            if sent.is_err()
                && let Some(record) = &mut attempt
            {
                record.failed_at = Some((record.log.clock)());
            }
            settle(&hooks, &request, sent).await
        }
        .await;
        if let (Err(error), Some(record)) = (&result, attempt) {
            record.report(error).await;
        }
        result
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
#[derive(Clone)]
pub(crate) struct GatewayRouterMessages {
    parts: Arc<GatewayParts>,
    host: Arc<host::GatewayHost>,
}

impl GatewayRouterMessages {
    async fn dispatch_native(
        &self,
        mut input: MessagesDispatchInput,
        log: Option<&MessagesLog>,
    ) -> Result<RouterDispatch, MessagesFailure> {
        // the router builds its input with the default settings; litellm.anthropic_messages reads the proxy's globals on this path too
        input.settings = self.parts.settings;
        let bound = input.request.as_ref();
        let model = bound.map_or_else(String::new, |request| request.model.clone());
        let context = FailureContext {
            model: &model,
            provider: bound.and_then(|request| request.custom_llm_provider.as_deref()),
            redactor: self.redactor(),
        };
        let native = port::NativeRequest::new(
            &self.parts,
            Arc::clone(&self.host),
            log.map(|binding| Arc::clone(&binding.logging.state)),
            log.map_or_else(Arc::default, |binding| Arc::clone(&binding.superseded)),
        );
        let attempt = self.parts.attempt(native.logging.as_ref());
        let result = match native
            .dispatch(&self.parts, &policies::GatewayMcp, &input)
            .await
        {
            Ok(answer) => answer,
            Err(error) => {
                let failed = context.dispatch(&error);
                if let Some(record) = attempt {
                    record.report(&render::failure(failed.clone())).await;
                }
                return Err(failed);
            }
        };
        Ok(RouterDispatch {
            result,
            source: Arc::new(StreamFacts { model }),
        })
    }

    async fn chat_with(
        &self,
        call: MessagesForwardCall,
        logging: Option<Arc<Mutex<LoggingState>>>,
    ) -> Result<MessagesCallAnswer, MessagesFailure> {
        let model = call.model.clone();
        let attempt = self.parts.attempt(logging.as_ref());
        let reply =
            bridge::chat_entry(&self.parts, &self.host, call, logging, attempt.as_ref()).await;
        if let (Err(error), Some(record)) = (&reply, attempt) {
            record.report(error).await;
        }
        Ok(MessagesCallAnswer {
            answer: reply.map_err(chat_failure)?,
            source: Arc::new(StreamFacts { model }),
        })
    }
}

struct LoggedMessages {
    gateway: GatewayRouterMessages,
    log: MessagesLog,
}

#[async_trait]
impl MessagesDispatcher for LoggedMessages {
    async fn dispatch(
        &self,
        input: MessagesDispatchInput,
    ) -> Result<RouterDispatch, MessagesFailure> {
        self.gateway.dispatch_native(input, Some(&self.log)).await
    }

    async fn chat(&self, call: MessagesForwardCall) -> Result<MessagesCallAnswer, MessagesFailure> {
        self.gateway
            .chat_with(call, Some(Arc::clone(&self.log.logging.state)))
            .await
    }

    fn redactor(&self) -> &Redactor {
        self.gateway.redactor()
    }
}

#[async_trait]
impl MessagesDispatcher for GatewayRouterMessages {
    fn bind_logging(
        &self,
        log: MessagesLog,
    ) -> Result<Arc<dyn MessagesDispatcher>, MessagesFailure> {
        stream_logging::replay::clear_cache_hit(&log.logging.state);
        Ok(Arc::new(LoggedMessages {
            gateway: self.clone(),
            log,
        }))
    }

    async fn dispatch(
        &self,
        input: MessagesDispatchInput,
    ) -> Result<RouterDispatch, MessagesFailure> {
        self.dispatch_native(input, None).await
    }

    async fn chat(&self, call: MessagesForwardCall) -> Result<MessagesCallAnswer, MessagesFailure> {
        self.chat_with(call, None).await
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
