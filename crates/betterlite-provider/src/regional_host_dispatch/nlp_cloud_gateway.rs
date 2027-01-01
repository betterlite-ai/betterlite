use crate::prepared::body::headers::CallerHeaders as _;
use std::collections::VecDeque;
use std::str::{self, Utf8Error};

use betterlite_http::error::HttpError;
use betterlite_http::proxy::{StreamResponse, UpstreamResponse};
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::chat::response::ChatResponse;
use betterlite_openai::compatible_wire;
use betterlite_openai::nlp_cloud_chat::NlpCloudConfig;
use betterlite_openai::nlp_cloud_chat::error::NlpCloudError;
use betterlite_openai::nlp_cloud_chat::params;
use betterlite_openai::nlp_cloud_chat::reply::{ReplyInput, decode_reply};
use betterlite_openai::nlp_cloud_chat::request::{
    CompletionInput, CompletionRequest, completion_request,
};
use betterlite_openai::nlp_cloud_chat::stream::{StreamCleaner, StreamError};
use betterlite_openai::openai_base_config::{Headers, Object as OpenAiObject};
use betterlite_prompts::arguments::json::Object;
use betterlite_prompts::message_content::Message;
use betterlite_streaming::provider_chunk_decode::chunk::ProviderChunk;
use futures_util::StreamExt as _;
use futures_util::stream::{self, BoxStream};
use http::{HeaderMap, Method};
use url::Url;
use uuid::Uuid;

use crate::hosted_platform_dispatch::call::CompletionCall;
use crate::operation::{ChatOperation, OperationError, OperationResult};
use crate::prepared::body;
use crate::prepared::body::headers::{insert_headers, supplied_error};
use crate::prepared::deployment::Deployment;
use crate::prepared::{PreparedChat, PreparedHttp, PreparedRequest};
use crate::regional_host_dispatch::logging as regional_logging;
use crate::stream_frames::frames;
use crate::transform_retry::TransformRetry;

use super::gateway::prepare::{DispatchedInput, TEXT_COMPLETION_STREAM_ABSENT, dispatched};
use super::gateway::{
    Call, NlpCloudCall, Regional, RegionalPrepared, RegionalRequest, RegionalResult,
    dispatch_error, failure, provider_error,
};

mod tests;

// _complete_nlp_cloud: the arm's chains, then the handler's own request, reply and NUL-split stream.
pub(super) fn prepare(
    operation: &ChatOperation,
    deployment: &Deployment,
    stream: Option<bool>,
) -> Result<PreparedRequest, OperationError> {
    let (messages, optional, named) = request_parts(operation, deployment, stream)?;
    let supplied = operation.request.caller_headers().map_err(supplied_error)?;
    let input = DispatchedInput {
        messages: &messages,
        optional: &optional,
        headers: supplied.as_ref(),
    };
    let call = dispatched(Regional::NlpCloud, &input, deployment, named)?;
    let built = built_request(&call, operation, supplied.as_ref())?;
    let chat = chat_call(&built, deployment, operation.request.model.as_deref())?;
    Ok(PreparedRequest::Regional(RegionalPrepared {
        call: Call::NlpCloud(Box::new(NlpCloudCall {
            chat,
            model: call.model,
            messages,
        })),
        request: RegionalRequest::Chat(Box::new(operation.request.clone())),
        stream: named,
    }))
}

fn request_parts(
    operation: &ChatOperation,
    deployment: &Deployment,
    stream: Option<bool>,
) -> Result<(Vec<Message>, Object, bool), OperationError> {
    let mut fields = body::chat_request_fields(&operation.request)?;
    // the marker only says what the route named, so it is not a provider parameter
    fields
        .params
        .retain(|name, _value| name != TEXT_COMPLETION_STREAM_ABSENT);
    let messages: Vec<Message> =
        regional_logging::convert(&operation.request.messages).map_err(dispatch_error)?;
    let (policy, _call_drop) = body::parameter_policy(&fields.params, deployment)?;
    let supported = params::SUPPORTED_OPENAI_PARAMS.to_vec();
    let mapping =
        body::listed_parameters(&fields.params, &supported, &deployment.model, deployment)?;
    let standard: OpenAiObject = body::convert(mapping.standard)?;
    let mut mapped = params::map_openai_params(&standard, OpenAiObject::new());
    // the proxy names the stream flag on every call except the text route's buffered one
    if let Some(chosen) = stream {
        mapped.insert(String::from("stream"), serde_json::Value::Bool(chosen));
    }
    let mut optional: Object = body::convert(mapped)?;
    body::drop_nested_paths(&mut optional, &policy.additional_drop_params)?;
    Ok((messages, optional, stream.unwrap_or(false)))
}

fn built_request(
    call: &CompletionCall,
    operation: &ChatOperation,
    supplied: Option<&Headers>,
) -> Result<CompletionRequest, OperationError> {
    completion_request(&CompletionInput {
        model: &call.model,
        messages: &operation.request.messages,
        api_base: call.api_base.as_deref().unwrap_or_default(),
        api_key: call.api_key.as_ref(),
        caller_headers: supplied.unwrap_or(&Headers::new()),
        optional_params: &body::convert(&call.optional_params)?,
        config: &NlpCloudConfig::default(),
    })
    .map_err(nlp_cloud_error)
}

fn chat_call(
    built: &CompletionRequest,
    deployment: &Deployment,
    request_model: Option<&str>,
) -> Result<PreparedChat, OperationError> {
    let url = Url::parse(&built.url).map_err(|source| {
        failure(format!(
            "the NLP Cloud url {} cannot be read: {source}",
            built.url
        ))
    })?;
    let mut headers = HeaderMap::new();
    insert_headers(&mut headers, Some(&built.headers))?;
    let encoded =
        serde_json::to_vec(&built.body).map_err(|source| OperationError::Encode { source })?;
    Ok(PreparedChat {
        http: PreparedHttp {
            method: Method::POST,
            url,
            headers,
            body: encoded,
            deadline: deployment.timeout,
            body_limit: None,
        },
        retry: TransformRetry::DISABLED,
        client_model: request_model.map(str::to_owned),
    })
}

// transform_response reads the body whatever the status is; an "error" key is the provider's own failure.
pub(super) fn decode(
    call: &NlpCloudCall,
    response: &UpstreamResponse,
) -> Result<ChatResponse, OperationError> {
    let request_model = call.chat.client_model.as_deref();
    let reply = decode_reply(ReplyInput {
        status_code: response.status,
        body: &response.body,
        model: request_model.unwrap_or(&call.model),
        created: u64::try_from(compatible_wire::system_clock()).unwrap_or_default(),
        id: format!("chatcmpl-{}", Uuid::new_v4()),
    })
    .map_err(nlp_cloud_error)?;
    Ok(reply.for_client(request_model))
}

// clean_and_iterate_chunks: every network read joins the buffer, and a NUL flushes it as one piece.
pub(super) fn stream(
    call: &NlpCloudCall,
    response: StreamResponse,
    request: &ChatRequest,
) -> OperationResult {
    OperationResult::Regional(RegionalResult::Stream(frames(
        pieces(response),
        "nlp_cloud",
        request,
        &call.model,
    )))
}

struct Source {
    upstream: BoxStream<'static, Result<Vec<u8>, HttpError>>,
    cleaner: StreamCleaner,
    carry: Vec<u8>,
    pending: VecDeque<String>,
    finished: bool,
}

fn pieces(
    response: StreamResponse,
) -> BoxStream<'static, Result<ProviderChunk, NlpCloudStreamError>> {
    let source = Source {
        upstream: response.body_stream(),
        cleaner: StreamCleaner::default(),
        carry: Vec::new(),
        pending: VecDeque::new(),
        finished: false,
    };
    stream::unfold(source, |mut state| async move {
        let item = next_chunk(&mut state).await;
        item.map(|chunk| (chunk, state))
    })
    .boxed()
}

async fn next_chunk(source: &mut Source) -> Option<Result<ProviderChunk, NlpCloudStreamError>> {
    while source.pending.is_empty() {
        if source.finished {
            return None;
        }
        match source.upstream.next().await {
            Some(Ok(bytes)) => source.carry.extend_from_slice(&bytes),
            Some(Err(error)) => return Some(Err(NlpCloudStreamError::Upstream { source: error })),
            None => source.finished = true,
        }
        if let Err(error) = drain(source) {
            return Some(Err(error));
        }
    }
    let piece = source.pending.pop_front()?;
    Some(Ok(ProviderChunk::Text(piece)))
}

// The carry's complete prefix goes to the cleaner one NUL-terminated piece at a time; a character split across reads waits for the next one.
fn drain(source: &mut Source) -> Result<(), NlpCloudStreamError> {
    let consumed = match str::from_utf8(&source.carry) {
        Ok(_whole) => source.carry.len(),
        Err(error) if error.error_len().is_none() && !source.finished => error.valid_up_to(),
        Err(error) => return Err(NlpCloudStreamError::Utf8 { source: error }),
    };
    if consumed == 0 {
        return Ok(());
    }
    let prefix: Vec<u8> = source.carry.drain(..consumed).collect();
    let text =
        str::from_utf8(&prefix).map_err(|invalid| NlpCloudStreamError::Utf8 { source: invalid })?;
    // LiteLLM yields once per read; splitting at every NUL gives a read that holds several pieces the same ones.
    for piece in text.split_inclusive('\0') {
        if let Some(cleaned) = source.cleaner.push(piece)? {
            source.pending.push_back(cleaned);
        }
    }
    if source.finished
        && source.carry.is_empty()
        && let Some(rest) = source.cleaner.finish()
    {
        source.pending.push_back(rest);
    }
    Ok(())
}

#[derive(Debug, thiserror::Error)]
pub(super) enum NlpCloudStreamError {
    #[error("the NLP Cloud stream could not be read: {source}")]
    Upstream {
        #[source]
        source: HttpError,
    },
    #[error("an NLP Cloud stream piece is not valid UTF-8")]
    Utf8 {
        #[source]
        source: Utf8Error,
    },
    #[error(transparent)]
    Clean(#[from] StreamError),
}

// A provider error carries the status, headers and text LiteLLM raises as the provider's answer.
pub(super) fn nlp_cloud_error(error: NlpCloudError) -> OperationError {
    let headers = error
        .headers
        .as_ref()
        .map_or_else(HeaderMap::new, |headers| {
            compatible_wire::header_map(headers).unwrap_or_default()
        });
    provider_error(error.status_code, headers, error.message.into_bytes())
}
