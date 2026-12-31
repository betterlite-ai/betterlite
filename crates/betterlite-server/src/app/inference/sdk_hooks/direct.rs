use std::sync::{Arc, Mutex, PoisonError, Weak};

use betterlite_core::api::messages_fake_stream::MessagesFakeStream;
use betterlite_core::api::responses_agentic_execution::AgenticResult;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::error::GenericError;
use bytes::Bytes;
use futures_util::stream::{self, StreamExt as _};
use opentelemetry::{Context, context::FutureExt as _};

use super::{SdkHooks, continuation::Follow};
use crate::app::inference::google_sdk_call::converted;
use crate::app::inference::router_routing::failure::{class_failure, generic_failure};
use crate::messages_call::{
    MessagesCallError,
    outcome::{MessagesDispatch, MessagesOutcome},
};
use crate::shared_stream::call::SharedSource;
use crate::stream_chunks::StreamItem;

// The direct dispatcher owns the SDK wrapper. Carry its re-entry port only for the lifetime of this call.
pub(super) struct Direct {
    dispatch: Weak<dyn MessagesDispatch>,
    logging: Option<Arc<Mutex<LoggingState>>>,
}

pub(crate) async fn dispatch(
    port: &Arc<dyn MessagesDispatch>,
    data: Object,
    logging: Option<Arc<Mutex<LoggingState>>>,
) -> Result<MessagesOutcome, MessagesCallError> {
    let direct = Direct {
        dispatch: Arc::downgrade(port),
        logging: logging.clone(),
    };
    port.dispatch(data, logging)
        .with_context(Context::current_with_value(direct))
        .await
}

// Only the follow-up's first SDK entry consumes the parent's snapshot.
struct Inherited(Mutex<Option<SdkHooks>>);

pub(super) fn inherited() -> Option<SdkHooks> {
    let context = Context::current();
    let next = context.get::<Inherited>()?;
    let mut slot = next.0.lock().unwrap_or_else(PoisonError::into_inner);
    slot.take()
}

impl Direct {
    pub(super) async fn send(
        &self,
        hooks: &SdkHooks,
        args: RequestMap,
    ) -> Result<Json, GenericError> {
        let port = self
            .dispatch
            .upgrade()
            .ok_or_else(|| plain_error("the Messages dispatcher is gone"))?;
        let inherited = Inherited(Mutex::new(Some(hooks.clone())));
        let answer = port
            .dispatch(converted(args)?, self.logging.clone())
            .with_context(Context::current_with_value(inherited))
            .await
            .map_err(|error| plain_error(&error.to_string()))?;
        let MessagesOutcome::Message { body, .. } = answer else {
            return Err(GenericError::from(plain_error(
                "a Messages continuation expected JSON",
            )));
        };
        Ok(converted(body)?)
    }
}

pub(super) async fn continued(
    hooks: &SdkHooks,
    request: &RequestMap,
    outcome: MessagesOutcome,
) -> Result<MessagesOutcome, MessagesCallError> {
    if hooks.agentic.is_empty() && !request.contains_key("_websearch_interception_converted_stream")
    {
        return Ok(outcome);
    }
    let context = Context::current();
    let Some(port) = context.get::<Direct>() else {
        return Ok(outcome);
    };
    let MessagesOutcome::Message { body, hidden } = outcome else {
        return Ok(outcome);
    };
    let response: Json = converted(&body).map_err(|class| class_failure(&class))?;
    let result = Follow::Direct(port)
        .run(hooks, request, &response)
        .await
        .map_err(generic_failure)?;
    let Some(replacement) = result else {
        return Ok(MessagesOutcome::Message { body, hidden });
    };
    match replacement {
        AgenticResult::Response(raw) => Ok(MessagesOutcome::Message {
            body: converted(raw).map_err(|class| class_failure(&class))?,
            hidden,
        }),
        AgenticResult::Stream(events) => Ok(streamed(events, hidden)),
    }
}

pub(crate) fn streamed(events: MessagesFakeStream, hidden: Object) -> MessagesOutcome {
    let items = stream::iter(events.map(|frame| Ok(StreamItem::Bytes(Bytes::from(frame))))).boxed();
    MessagesOutcome::Stream {
        source: SharedSource {
            items,
            snapshot: None,
            buffered: None,
        },
        hidden,
    }
}
