mod hidden;

use std::sync::Arc;

use async_trait::async_trait;
use betterlite_core::api::messages_dispatch::records::MessagesDispatchInput;
use betterlite_core::api::messages_native_call::records::MessagesForwardCall;
use betterlite_models::decisions::{HiddenParams, Json};
use betterlite_provider::api::messages_native_prepare::anthropic_send::failure::{
    FailureContext, MessagesFailure,
};
use betterlite_provider::api::messages_native_prepare::anthropic_send::host::ANTHROPIC;
use betterlite_redact::secret::Redactor;
use betterlite_router_ports::call_ports::{MessagesDispatchResult, MessagesDispatcher};
use betterlite_sdk::router_generic::ports::{MessagesCallAnswer, MessagesStreamSource};

use self::hidden::{hidden_params_of, stamp_hidden};
use crate::messages::session::MessagesCore;

const CHAT_UNBUILT: &str = "the chat completions bridge for anthropic messages is not built yet";

#[async_trait]
impl MessagesDispatcher for MessagesCore {
    #[cfg_attr(test, mutants::skip)]
    async fn dispatch(
        &self,
        input: MessagesDispatchInput,
    ) -> Result<MessagesDispatchResult, MessagesFailure> {
        let model = input.request.as_ref().map(|request| request.model.clone());
        let typed_base = input
            .request
            .as_ref()
            .and_then(|request| request.api_base.as_deref());
        let hidden = hidden_params_of(&input.forwarded, typed_base);
        let outcome = MessagesCore::dispatch(self, &input)
            .await
            .map_err(|error| {
                let context = FailureContext {
                    model: model.as_deref().unwrap_or_default(),
                    provider: Some(ANTHROPIC),
                    redactor: &self.host.redactor,
                };
                context.dispatch(&error)
            })?;
        let result = stamp_hidden(outcome, &hidden)?;
        Ok(MessagesDispatchResult {
            result,
            source: Arc::new(RouterSource { hidden, model }),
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

struct RouterSource {
    hidden: HiddenParams,
    model: Option<String>,
}

impl MessagesStreamSource for RouterSource {
    #[cfg_attr(test, mutants::skip)]
    fn hidden_params(&self) -> HiddenParams {
        self.hidden.clone()
    }

    #[cfg_attr(test, mutants::skip)]
    fn has_buffered_provider_output(&self) -> bool {
        false
    }

    #[cfg_attr(test, mutants::skip)]
    fn chunks(&self) -> Option<Vec<Json>> {
        None
    }

    #[cfg_attr(test, mutants::skip)]
    fn messages(&self) -> Option<Vec<Json>> {
        None
    }

    #[cfg_attr(test, mutants::skip)]
    fn model(&self) -> Option<String> {
        self.model.clone()
    }
}
