mod hidden;
mod host;
mod seams;

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_anthropic::anthropic_capability_catalog::CatalogSources;
use betterlite_config::loader::ConfigError;
use betterlite_context::anthropic_catalog_lookup::error::CatalogLookupError;
use betterlite_core::api::messages_dispatch::MessagesPublicDispatch;
use betterlite_core::api::messages_dispatch::error::MessagesDispatchError;
use betterlite_core::api::messages_dispatch::records::MessagesDispatchInput;
use betterlite_core::api::messages_native_call::records::{
    MessagesForwardCall, MessagesNativeCallResult,
};
use betterlite_core::api::messages_native_call::seams::MessagesNativeCallSeams;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::catalog::CatalogError;
use betterlite_models::model_metadata_resolution::names::ModelCostMapError;
use betterlite_provider::api::messages_native_prepare::anthropic_send::failure::{
    FailureContext, MessagesFailure,
};
use betterlite_provider::api::messages_native_prepare::anthropic_send::host::{
    ANTHROPIC, AnthropicMessagesHost,
};
use betterlite_redact::error::RedactionError;
use betterlite_redact::secret::Redactor;
use betterlite_router_ports::call_ports::{MessagesDispatchResult, MessagesDispatcher};
use betterlite_sdk::router_generic::ports::MessagesCallAnswer;

use self::hidden::{hidden_params_of, stamp_hidden};
use self::seams::RouterSource;

const CHAT_UNBUILT: &str = "the chat completions bridge for anthropic messages is not built yet";

#[derive(Debug, thiserror::Error)]
pub(crate) enum MessagesBuildError {
    #[error("the anthropic credentials could not be read: {0}")]
    Credentials(#[source] Box<ConfigError>),
    #[error("the model cost map could not be read: {0}")]
    CostMap(#[from] ModelCostMapError),
    #[error("the bundled catalog could not be read: {0}")]
    Catalog(#[from] CatalogError),
    #[error("the bundled catalog is not JSON: {0}")]
    CatalogJson(#[source] serde_json::Error),
    #[error("the anthropic candidate patterns could not be read: {0}")]
    Patterns(#[from] CatalogLookupError),
    #[error("the redactor could not be built: {0}")]
    Redaction(#[from] RedactionError),
}

pub(crate) struct RouterMessages {
    host: AnthropicMessagesHost,
}

impl RouterMessages {
    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn build(
        client: ProxiedClient,
        environment: BTreeMap<String, String>,
    ) -> Result<Self, MessagesBuildError> {
        let host = host::build(client, environment)?;
        Ok(Self { host })
    }

    #[cfg_attr(test, mutants::skip)]
    async fn run(
        &self,
        input: &MessagesDispatchInput,
    ) -> Result<MessagesNativeCallResult, MessagesDispatchError> {
        let catalogs = CatalogSources {
            patterns: &self.host.patterns,
            packaged: &self.host.source,
            runtime: &self.host.source,
        };
        let seams = MessagesNativeCallSeams {
            catalogs: &catalogs,
            mcp: self,
            cache: self,
            bridge: self,
            provider: &self.host,
            selector: self,
        };
        let dispatched = MessagesPublicDispatch { native: &seams }
            .dispatch(input, self)
            .await?;
        Ok(dispatched.outcome)
    }
}

#[async_trait]
impl MessagesDispatcher for RouterMessages {
    #[cfg_attr(test, mutants::skip)]
    async fn dispatch(
        &self,
        input: MessagesDispatchInput,
    ) -> Result<MessagesDispatchResult, MessagesFailure> {
        let model = input.request.as_ref().map(|request| request.model.clone());
        let context_model = model.clone().unwrap_or_default();
        let typed_base = input
            .request
            .as_ref()
            .and_then(|request| request.api_base.as_deref());
        let hidden = hidden_params_of(&input.forwarded, typed_base);
        let outcome = self.run(&input).await.map_err(|error| {
            let context = FailureContext {
                model: &context_model,
                provider: Some(ANTHROPIC),
                redactor: &self.host.redactor,
            };
            context.dispatch(&error)
        })?;
        let result = stamp_hidden(outcome, &hidden)?;
        Ok(MessagesDispatchResult {
            result,
            source: Arc::new(RouterSource::new(hidden, model)),
        })
    }

    #[cfg_attr(test, mutants::skip)]
    async fn chat(
        &self,
        _call: MessagesForwardCall,
    ) -> Result<MessagesCallAnswer, MessagesFailure> {
        Err(MessagesFailure::plain(String::from(CHAT_UNBUILT)))
    }

    #[cfg_attr(test, mutants::skip)]
    fn redactor(&self) -> &Redactor {
        &self.host.redactor
    }
}
