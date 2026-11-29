use std::fmt::Display;
use std::future::Future;

use betterlite_openai::openai_base_config::Object;
use serde::Serialize;

use crate::api::messages_dispatch::records::MessagesDispatchInput;
use crate::api::messages_native_call::records::MessagesNativeCallResult;
use crate::api::messages_native_execute::entry::MessagesEntryResult;
use crate::api::skills::continuation::messages::{ContinuationRequest, MessagesContinuation};
use crate::api::skills::hook::response::HookResponse;

pub trait MessagesDispatchService {
    type Error: Display;

    fn dispatch(
        &self,
        input: MessagesDispatchInput,
    ) -> impl Future<Output = Result<MessagesNativeCallResult, Self::Error>> + Send;
}

pub struct MessagesDispatchContinuation<Dispatch> {
    pub dispatch: Dispatch,
}

#[derive(Debug, thiserror::Error)]
pub enum MessagesAdapterError<E> {
    #[error("{0}")]
    Dispatch(E),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error("the messages continuation cannot stream")]
    Stream,
    #[error("the messages dispatch did not run the call")]
    Unrouted,
    #[error("the messages response body is not a JSON object")]
    Body,
    #[error("max_tokens {0} does not fit the messages call")]
    MaxTokens(u64),
}

impl<Dispatch: MessagesDispatchService + Sync> MessagesContinuation
    for MessagesDispatchContinuation<Dispatch>
{
    type Error = MessagesAdapterError<Dispatch::Error>;

    async fn create(
        &self,
        request: &ContinuationRequest,
    ) -> Result<Option<HookResponse>, Self::Error> {
        let input = dispatch_input::<Dispatch::Error>(request)?;
        let outcome = self
            .dispatch
            .dispatch(input)
            .await
            .map_err(MessagesAdapterError::Dispatch)?;
        hook_response(outcome)
    }
}

// litellm.anthropic.acreate(model=, messages=, tools=, max_tokens=): the four fields the loop forwards
fn dispatch_input<E>(
    request: &ContinuationRequest,
) -> Result<MessagesDispatchInput, MessagesAdapterError<E>> {
    let Ok(max_tokens) = i64::try_from(request.max_tokens) else {
        return Err(MessagesAdapterError::MaxTokens(request.max_tokens));
    };
    let mut fields = Object::new();
    fields.insert("model".to_owned(), serde_json::to_value(&request.model)?);
    fields.insert(
        "messages".to_owned(),
        serde_json::to_value(&request.messages)?,
    );
    fields.insert("tools".to_owned(), serde_json::to_value(&request.tools)?);
    fields.insert("max_tokens".to_owned(), serde_json::to_value(max_tokens)?);
    let mut input = Object::new();
    input.insert("request".to_owned(), serde_json::to_value(fields)?);
    Ok(serde_json::from_value(serde_json::to_value(input)?)?)
}

fn hook_response<E: Display>(
    outcome: MessagesNativeCallResult,
) -> Result<Option<HookResponse>, MessagesAdapterError<E>> {
    match outcome {
        MessagesNativeCallResult::Native(entry) => entry_response(*entry),
        MessagesNativeCallResult::Mock(message) => body_response(&*message),
        MessagesNativeCallResult::Mcp(_)
        | MessagesNativeCallResult::Responses(_)
        | MessagesNativeCallResult::Chat(_) => Err(MessagesAdapterError::Unrouted),
    }
}

fn entry_response<E: Display>(
    entry: MessagesEntryResult,
) -> Result<Option<HookResponse>, MessagesAdapterError<E>> {
    match entry {
        MessagesEntryResult::Response(body) => body_response(&body),
        MessagesEntryResult::Stream(_stream) => Err(MessagesAdapterError::Stream),
        MessagesEntryResult::None => Ok(None),
    }
}

fn body_response<Body: Serialize, E: Display>(
    body: &Body,
) -> Result<Option<HookResponse>, MessagesAdapterError<E>> {
    let Ok(fields) = serde_json::from_value::<Object>(serde_json::to_value(body)?) else {
        return Err(MessagesAdapterError::Body);
    };
    Ok(Some(HookResponse::Dict(fields)))
}
