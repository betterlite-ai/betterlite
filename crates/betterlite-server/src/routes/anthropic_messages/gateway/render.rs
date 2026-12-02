use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_core::api::messages_context_clear::error::ContextManagementError;
use betterlite_core::api::messages_native_execute::entry::{
    MessagesEntryResult, MessagesExecuteStream,
};
use betterlite_core::api::messages_native_execute::error::MessagesExecuteError;
use betterlite_core::dispatch::error::DispatchError;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_provider::api::messages_native_prepare::anthropic_send::failure::{
    FailureContext, MessagesFailure,
};
use betterlite_redact::secret::Redactor;
use bytes::Bytes;
use futures_util::StreamExt as _;
use futures_util::stream;
use serde::Serialize;

use crate::messages_call::outcome::MessagesOutcome;
use crate::messages_call::{CallFailure, Context, MessagesCallError};
use crate::shared_stream::call::SharedSource;
use crate::sse_data_generator::types::{
    FailureKind, FailureParam, FailureType, ItemStream, StreamFailure,
};
use crate::stream_chunks::StreamItem;

const INTERNAL_SERVER_ERROR: &str = "InternalServerError";

// The request fields every failure raised while this route renders is reported under.
pub(super) struct StreamErrors {
    pub(super) model: String,
    pub(super) provider: Option<String>,
    pub(super) redactor: Arc<Redactor>,
}

// A failure handed back to the route as the call's own, with its class kept for the log line.
pub(super) fn failure(failure: MessagesFailure) -> MessagesCallError {
    MessagesCallError::Call(Box::new(CallFailure {
        status: failure.status,
        message: failure.message,
        error_type: Some(failure.class),
        param: None,
        headers: BTreeMap::new(),
        timeout: None,
        cooldown: None,
    }))
}

// A chat call's own failure keeps the status, type and param the chat route answers it with.
pub(super) fn called(
    status: u16,
    error_type: String,
    param: Option<String>,
    message: String,
) -> MessagesCallError {
    MessagesCallError::Call(Box::new(CallFailure {
        status: Some(status),
        message,
        error_type: Some(error_type),
        param,
        headers: BTreeMap::new(),
        timeout: None,
        cooldown: None,
    }))
}

pub(super) fn plain(message: String) -> MessagesCallError {
    failure(MessagesFailure::with_status(
        500_u16,
        INTERNAL_SERVER_ERROR,
        message,
    ))
}

// A native arm no port serves yet answers the dispatch boundary's own not-built exception.
pub(super) fn not_built(entry: &'static str) -> MessagesCallError {
    plain(DispatchError::NotBuilt { entry }.to_string())
}

// B972's context edit failure keeps its own status and wording.
pub(super) fn context(error: &ContextManagementError) -> MessagesCallError {
    MessagesCallError::Context(Context {
        status: error.status_code,
        message: error.message.clone(),
    })
}

// The entry's answer as the route renders it: a body object, a byte stream, or the None it may never answer.
pub(super) fn entry(
    result: MessagesEntryResult,
    errors: StreamErrors,
) -> Result<MessagesOutcome, MessagesCallError> {
    match result {
        MessagesEntryResult::Response(value) => Ok(MessagesOutcome::Message {
            body: body_object(&value)?,
            hidden: JsonMap::new(),
        }),
        MessagesEntryResult::Stream(stream) => Ok(MessagesOutcome::Stream {
            source: SharedSource {
                items: item_stream(stream, errors),
                snapshot: None,
                buffered: None,
            },
            hidden: JsonMap::new(),
        }),
        MessagesEntryResult::None => Err(plain(
            "the anthropic messages call answered with no response".to_owned(),
        )),
    }
}

fn body_object<T: Serialize>(value: &T) -> Result<JsonMap, MessagesCallError> {
    serde_json::to_value(value)
        .and_then(serde_json::from_value)
        .map_err(|error| {
            plain(format!(
                "the anthropic messages answer is not JSON: {error}"
            ))
        })
}

struct EntryState {
    inner: Box<dyn MessagesExecuteStream>,
    errors: StreamErrors,
    done: bool,
}

fn item_stream(inner: Box<dyn MessagesExecuteStream>, errors: StreamErrors) -> ItemStream {
    Box::pin(stream::unfold(
        EntryState {
            inner,
            errors,
            done: false,
        },
        step,
    ))
}

// The provider bytes are relayed as they arrive; the one failure a stream can meet ends it after its frame.
async fn step(mut state: EntryState) -> Option<(Result<StreamItem, StreamFailure>, EntryState)> {
    if state.done {
        return None;
    }
    match state.inner.next_chunk().await {
        Ok(Some(bytes)) => Some((Ok(StreamItem::Bytes(Bytes::from(bytes))), state)),
        Ok(None) => None,
        Err(error) => {
            state.done = true;
            let failure = state.errors.stream_failure(&error);
            Some((Err(failure), state))
        }
    }
}

impl StreamErrors {
    fn stream_failure(&self, error: &MessagesExecuteError) -> StreamFailure {
        let context = FailureContext {
            model: &self.model,
            provider: self.provider.as_deref(),
            redactor: &self.redactor,
        };
        reported(&context.execute(error))
    }
}

fn reported(failure: &MessagesFailure) -> StreamFailure {
    StreamFailure {
        message: failure.message.clone(),
        error_type: FailureType::Text(failure.class.clone()),
        param: FailureParam::Missing,
        status_code: Some(failure.status.unwrap_or(500_u16)),
        code: None,
        body: None,
        kind: FailureKind::Other,
    }
}
