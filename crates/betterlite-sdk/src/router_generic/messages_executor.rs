use std::sync::Arc;

use async_trait::async_trait;
use betterlite_core::api::messages_native_execute::entry::{
    MessagesEntryResult, MessagesExecuteStream,
};
use betterlite_core::api::messages_native_execute::error::MessagesExecuteError;
use betterlite_models::decisions::{HiddenParams, Json};

use super::messages_input::messages_input;
use super::ports::MessagesCall;
use crate::call_wrapper::error::plain_error;
use crate::router_call_contract::error::GenericError;
use crate::router_call_contract::{
    GenericCallExecutor, GenericOutcome, GenericRequest, GenericStream,
};

// Router.anthropic_messages' executor: B982's handler behind B10154's call, with its stream kept as a GenericStream.
pub(super) struct MessagesExecutor {
    pub(super) messages: Arc<dyn MessagesCall>,
}

#[async_trait]
impl GenericCallExecutor for MessagesExecutor {
    async fn call(&self, request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        let input = messages_input(request.args)?;
        let answer = self.messages.call(input).await?;
        Ok(match answer {
            MessagesEntryResult::Response(body) => GenericOutcome::Json(body),
            MessagesEntryResult::Stream(stream) => {
                GenericOutcome::Stream(Box::new(MessagesSource {
                    stream: Some(stream),
                }))
            }
            MessagesEntryResult::None => GenericOutcome::Json(Json::Null),
        })
    }
}

// The provider stream B10154's contract exposes; the fallback-aware wrapper is B312's.
struct MessagesSource {
    stream: Option<Box<dyn MessagesExecuteStream>>,
}

#[async_trait]
impl GenericStream for MessagesSource {
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, GenericError> {
        let Some(stream) = self.stream.as_mut() else {
            return Ok(None);
        };
        stream.next_chunk().await.map_err(stream_error)
    }

    async fn close(&mut self) {
        self.stream = None;
    }

    // B982's message stream exposes chunks only, so this adapter has no hidden params and the empty map is its only value
    #[cfg_attr(test, mutants::skip)]
    fn hidden_params(&self) -> HiddenParams {
        HiddenParams::new()
    }

    fn has_buffered_provider_output(&self) -> bool {
        false
    }

    fn chunks(&self) -> Option<&[Json]> {
        None
    }

    fn messages(&self) -> Option<&[Json]> {
        None
    }

    fn model(&self) -> Option<&str> {
        None
    }
}

// B011 already classified the provider's exception; every other variant is a plain Python Exception.
fn stream_error(error: MessagesExecuteError) -> GenericError {
    match error {
        MessagesExecuteError::Classified(class) => GenericError::from(*class),
        raised @ (MessagesExecuteError::Transform(_)
        | MessagesExecuteError::FakeStream(_)
        | MessagesExecuteError::MissingAttribute { .. }
        | MessagesExecuteError::DuplicateKeyword { .. }
        | MessagesExecuteError::AdvisorNotBuilt
        | MessagesExecuteError::FieldType { .. }
        | MessagesExecuteError::Raised(_)) => GenericError::from(plain_error(&raised.to_string())),
    }
}
