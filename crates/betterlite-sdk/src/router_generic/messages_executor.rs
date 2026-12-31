use std::mem;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};

use async_trait::async_trait;
use betterlite_core::api::messages_native_execute::entry::{
    MessagesEntryResult, MessagesExecuteStream,
};
use betterlite_core::api::messages_native_execute::error::{MessagesExecuteError, RaisedException};
use betterlite_core::api::messages_native_transform::error::TransformError;
use betterlite_error::error::details::{ApiDetails, ResponseDetails};
use betterlite_error::error::{ErrorClass, ErrorContext};
use betterlite_models::decisions::{HiddenParams, Json};

use super::messages_input::messages_input;
use super::ports::{MessagesCall, MessagesLog, MessagesStreamSource};
use crate::call_wrapper::error::plain_error;
use crate::router_call_contract::error::{FailureCause, GenericError};
use crate::router_call_contract::{
    GenericCallExecutor, GenericOutcome, GenericRequest, GenericStream,
};

// Router.anthropic_messages' executor: B982's handler behind B10154's call, with its stream kept as a GenericStream.
pub(super) struct MessagesExecutor {
    pub(super) messages: Arc<dyn MessagesCall>,
    // The fallback walk can keep its first stream alive after a new attempt takes over.
    pub(super) active: Mutex<Weak<AtomicBool>>,
}

#[async_trait]
impl GenericCallExecutor for MessagesExecutor {
    async fn call(&self, request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        let messages = if let Some(logging) = request.logging {
            let superseded = Arc::new(AtomicBool::new(false));
            let previous = mem::replace(
                &mut *self.active.lock().unwrap_or_else(PoisonError::into_inner),
                Arc::downgrade(&superseded),
            );
            if let Some(old) = previous.upgrade() {
                old.store(true, Ordering::Release);
            }
            self.messages.bind_logging(MessagesLog {
                logging,
                superseded,
            })?
        } else {
            Arc::clone(&self.messages)
        };
        let input = messages_input(request.args)?;
        let answer = messages.call(input).await?;
        Ok(match answer.answer {
            MessagesEntryResult::Response(body) => GenericOutcome::Json(body),
            MessagesEntryResult::Stream(stream) => {
                let facts = answer.source;
                GenericOutcome::Stream(Box::new(MessagesSource {
                    stream: Some(stream),
                    facts,
                }))
            }
            MessagesEntryResult::None => GenericOutcome::Json(Json::Null),
        })
    }
}

// The provider stream B10154's contract exposes; the fallback-aware wrapper is B312's.
struct MessagesSource {
    stream: Option<Box<dyn MessagesExecuteStream>>,
    facts: Arc<dyn MessagesStreamSource>,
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

    // FallbackAwareAnthropicMessagesStream reads these off the live source iterator, not from the bytes this stream yields
    fn hidden_params(&self) -> HiddenParams {
        self.facts.hidden_params()
    }

    fn has_buffered_provider_output(&self) -> bool {
        self.facts.has_buffered_provider_output()
    }

    fn chunks(&self) -> Option<Vec<Json>> {
        self.facts.chunks()
    }

    fn messages(&self) -> Option<Vec<Json>> {
        self.facts.messages()
    }

    fn model(&self) -> Option<String> {
        self.facts.model()
    }
}

// B011 already classified the provider's exception; a raised one keeps its wire fields, a transform failure keeps its status, and the rest are plain Python Exceptions.
fn stream_error(error: MessagesExecuteError) -> GenericError {
    let class = match &error {
        MessagesExecuteError::Classified(class) => (**class).clone(),
        MessagesExecuteError::Raised(raised) => raised_class(raised),
        MessagesExecuteError::Transform(transform) => transform_class(transform),
        MessagesExecuteError::FakeStream(_)
        | MessagesExecuteError::MissingAttribute { .. }
        | MessagesExecuteError::DuplicateKeyword { .. }
        | MessagesExecuteError::AdvisorNotBuilt
        | MessagesExecuteError::FieldType { .. } => plain_error(&error.to_string()),
    };
    GenericError::from(FailureCause::Messages {
        class,
        error: Arc::new(error),
    })
}

// B982 reports a transform failure as BadRequestError for its 400s and InternalServerError for the rest.
fn transform_class(error: &TransformError) -> ErrorClass {
    let context = ErrorContext {
        message: error.to_string(),
        model: None,
        provider: None,
        max_retries: None,
        num_retries: None,
        body_type: None,
        body_param: None,
        body_code: None,
    };
    match error.status_code() {
        400 => ErrorClass::BadRequest(Box::new(ResponseDetails::<400>::from(context))),
        _ => ErrorClass::InternalServer(Box::new(context)),
    }
}

// The status, type, param and code @client reads survive on the class the caller and the retry gate inspect.
fn raised_class(raised: &RaisedException) -> ErrorClass {
    ErrorClass::Api(Box::new(ApiDetails {
        context: ErrorContext {
            message: raised.message.clone(),
            model: None,
            provider: None,
            max_retries: None,
            num_retries: None,
            body_type: raised.kind.clone(),
            body_param: raised.param.clone(),
            body_code: raised.code.clone(),
        },
        status: raised.status.unwrap_or(500),
    }))
}
