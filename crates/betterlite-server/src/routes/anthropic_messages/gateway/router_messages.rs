use std::sync::Arc;

use async_trait::async_trait;
use betterlite_anthropic::anthropic_capability_catalog::CatalogSources;
use betterlite_core::api::messages_dispatch::MessagesPublicDispatch;
use betterlite_core::api::messages_dispatch::records::MessagesDispatchInput;
use betterlite_core::api::messages_native_call::records::MessagesForwardCall;
use betterlite_core::api::messages_native_call::seams::MessagesNativeCallSeams;
use betterlite_provider::api::messages_native_prepare::anthropic_send::failure::{
    FailureContext, MessagesFailure,
};
use betterlite_redact::secret::Redactor;
use betterlite_router_ports::call_ports::{
    MessagesDispatchResult as RouterDispatch, MessagesDispatcher,
};
use betterlite_sdk::call_wrapper::error::class_name;
use betterlite_sdk::router_generic::ports::MessagesCallAnswer;
use chrono::Utc;

use super::{
    GatewayMessagesConfig, GatewayMessagesDispatch, GatewayParts, GatewaySetupError, bridge, host,
    policies, port,
};
use crate::app::inference::router_calls::stream_facts::StreamFacts;
use crate::app::inference::sdk_hooks::messages::status_class;
use crate::messages_call::MessagesCallError;
use crate::state::ServerState;

// The router's anthropic_messages executor: B1134's native dispatch over the route's own seams, without the route's entry pipeline
pub(crate) struct GatewayRouterMessages {
    parts: Arc<GatewayParts>,
    host: Arc<host::GatewayHost>,
}

impl GatewayRouterMessages {
    pub(crate) fn new(state: &ServerState) -> Result<Self, Arc<GatewaySetupError>> {
        let clock: host::Clock = Arc::new(|| Utc::now().fixed_offset());
        let parts = GatewayMessagesDispatch::new(state, Arc::from(Vec::new()), clock).parts;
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
            logging: None,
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
        let answer = bridge::chat_entry(&self.parts, &self.host, call, None)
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
