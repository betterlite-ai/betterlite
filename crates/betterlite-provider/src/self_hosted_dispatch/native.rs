use std::collections::BTreeMap;
use std::io::Error as IoError;
use std::time::Duration;

use betterlite_http::error::HttpError;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_http::proxy::{ProxiedClient, StreamResponse, UpstreamResponse};
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::openai_base_config::CatalogCapabilities;
use betterlite_prompts::arguments::json::Object;
use betterlite_prompts::message_content::Message;
use http::header::{AUTHORIZATION, HeaderName};
use http::{HeaderMap, HeaderValue, Method};
use serde_json::Error as JsonError;
use url::Url;

use crate::operation::{ChatOperation, EmbeddingOperation, OperationError, OperationResult};
use crate::prepared::body;
use crate::prepared::deployment::Deployment;
use crate::prepared::{PreparedChat, PreparedRequest, Upstream};
use crate::self_hosted_dispatch::runtime::SelfHostedRuntime;
use crate::self_hosted_dispatch::{SelfHosted, SelfHostedPrepared, SelfHostedResult};
use crate::stream_frames;

mod chat;
mod counter;
mod embedding;
mod streams;
#[cfg(test)]
mod tests;

// The values execute sends for one native member, resolved at prepare from B8157's arm.
#[derive(Debug, Clone)]
pub enum NativeCall {
    Chat(Box<ChatCall>),
    Embedding(Box<EmbeddingCall>),
    Relay(Box<RelayCall>),
}

// One native chat request: the member's own transforms build the wire body at execute.
#[derive(Debug, Clone)]
pub struct ChatCall {
    pub(super) member: SelfHosted,
    pub(super) model: String,
    pub(super) client_model: Option<String>,
    // the route asked for a stream, so a buffered upstream still becomes frames
    pub(super) stream: bool,
    pub(super) api_base: Option<String>,
    pub(super) headers: Option<BTreeMap<String, String>>,
    pub(super) optional_params: Object,
    pub(super) messages: Vec<Message>,
    pub(super) timeout: Duration,
    // the text route names itself in the passthrough, and the Ollama prompt then comes from the messages' text
    pub(super) text_completion: bool,
    pub(super) request: ChatRequest,
}

// One native embedding request: the Ollama arm's own base and prompts, or Triton's input.
#[derive(Debug, Clone)]
pub struct EmbeddingCall {
    pub(super) member: SelfHosted,
    pub(super) client_model: Option<String>,
    pub(super) values: EmbeddingValues,
}

#[derive(Debug, Clone)]
pub(super) enum EmbeddingValues {
    Ollama(OllamaEmbedding),
    Triton(TritonEmbedding),
}

#[derive(Debug, Clone)]
pub(super) struct OllamaEmbedding {
    pub(super) api_base: String,
    pub(super) model: String,
    pub(super) prompts: Vec<String>,
    pub(super) optional_params: Object,
    pub(super) timeout: Duration,
}

#[derive(Debug, Clone)]
pub(super) struct TritonEmbedding {
    pub(super) api_base: String,
    pub(super) model: String,
    pub(super) input: betterlite_openai::embedding::EmbeddingInput,
    pub(super) timeout: Duration,
}

// B10233's Oobabooga stream request, whose raw lines the native frames writer reads.
#[derive(Debug, Clone)]
pub struct RelayCall {
    pub(super) chat: Box<PreparedChat>,
    pub(super) request: ChatRequest,
    pub(super) model: String,
}

pub(crate) fn prepare_chat(
    member: SelfHosted,
    operation: &ChatOperation,
    deployment: &Deployment,
    catalog: &CatalogCapabilities,
    runtime: &SelfHostedRuntime,
    stream: bool,
) -> Result<PreparedRequest, OperationError> {
    chat::prepare(member, operation, deployment, catalog, runtime, stream)
}

pub(crate) fn oobabooga_stream(
    prepared: PreparedRequest,
    operation: &ChatOperation,
    deployment: &Deployment,
) -> Result<PreparedRequest, OperationError> {
    let PreparedRequest::Stream(chat) = prepared else {
        return Err(failure(String::from(
            "the Oobabooga stream prepared another request",
        )));
    };
    Ok(PreparedRequest::SelfHosted(SelfHostedPrepared::Native(
        NativeCall::Relay(Box::new(RelayCall {
            chat,
            request: operation.request.clone(),
            model: deployment.model.clone(),
        })),
    )))
}

pub(crate) fn prepare_embedding(
    member: SelfHosted,
    operation: &EmbeddingOperation,
    deployment: &Deployment,
    runtime: &SelfHostedRuntime,
) -> Result<PreparedRequest, OperationError> {
    embedding::prepare(member, operation, deployment, runtime)
}

pub(crate) async fn execute(
    call: &NativeCall,
    client: &ProxiedClient,
    deployment: &Deployment,
) -> Result<Upstream, OperationError> {
    match call {
        NativeCall::Chat(chat) => chat::execute(chat, client, deployment).await,
        NativeCall::Embedding(embedding) => embedding::execute(embedding, client, deployment).await,
        NativeCall::Relay(relay) => relay.chat.send(client, true).await,
    }
}

pub(crate) fn decode(
    call: &NativeCall,
    upstream: Upstream,
) -> Result<OperationResult, OperationError> {
    match call {
        NativeCall::Chat(chat) => chat::decode(chat, upstream),
        NativeCall::Embedding(embedding) => embedding::decode(embedding, upstream),
        NativeCall::Relay(relay) => relay_decode(relay, upstream),
    }
}

// The Oobabooga lines are read as OpenAI frames, where LiteLLM's wrapper reads them as generic strings.
fn relay_decode(relay: &RelayCall, upstream: Upstream) -> Result<OperationResult, OperationError> {
    let Upstream::Streaming(response) = upstream else {
        return Err(failure(String::from(
            "the Oobabooga stream answered as a whole body",
        )));
    };
    let chunks = streams::oobabooga_chunks(response.body_stream());
    let frames = stream_frames::frames(
        chunks,
        SelfHosted::Oobabooga.slug(),
        &relay.request,
        &relay.model,
    );
    Ok(OperationResult::SelfHosted(SelfHostedResult::Stream(
        frames,
    )))
}

// A failure LiteLLM raises as a 500 before or after the call, kept in the encode variant OperationError has.
pub(super) fn failure(message: String) -> OperationError {
    OperationError::Encode {
        source: JsonError::io(IoError::other(message)),
    }
}

// A transform error LiteLLM answers with the exception's own status, or a 500 when it carries none.
pub(super) fn raised(status: Option<u16>, message: String) -> OperationError {
    OperationError::Provider {
        response: Box::new(UpstreamResponse {
            status: status.unwrap_or(500),
            headers: HeaderMap::new(),
            body: message.into_bytes(),
        }),
    }
}

// The caller's headers as B8157's arm resolved them, with the credential marked sensitive.
pub(super) fn header_map(
    headers: Option<&BTreeMap<String, String>>,
) -> Result<HeaderMap, OperationError> {
    let mut map = HeaderMap::new();
    for (name, value) in headers.iter().flat_map(|entries| entries.iter()) {
        let parsed =
            HeaderName::try_from(name.as_str()).map_err(|error| raised(None, error.to_string()))?;
        let encoded = if parsed == AUTHORIZATION {
            body::authorization_value(value)?
        } else {
            body::header_value(value, name)?
        };
        map.insert(parsed, encoded);
    }
    Ok(map)
}

pub(super) async fn post_json(
    client: &ProxiedClient,
    url: &str,
    headers: HeaderMap,
    body: &[u8],
    deadline: Duration,
) -> Result<StreamResponse, OperationError> {
    let target =
        Url::parse(url).map_err(|source| failure(format!("the {url} is not a URL: {source}")))?;
    let request = OutboundRequest {
        method: Method::POST,
        url: target,
        query: Vec::new(),
        headers,
        body: RequestBody::Json(body.to_vec()),
        deadline,
    };
    client
        .send_following(request)
        .await
        .map_err(OperationError::from)
}

// The whole body of a reply, bounded by the client's limit.
pub(super) async fn buffered(
    response: StreamResponse,
    client: &ProxiedClient,
) -> Result<UpstreamResponse, OperationError> {
    response
        .buffered(client.limits.body_bytes)
        .await
        .map_err(OperationError::from)
}

// The same headers betterlite-http marks sensitive when it builds its own outbound request
const SECRET_HEADERS: [&str; 4] = [
    "authorization",
    "proxy-authorization",
    "x-api-key",
    "api-key",
];

// LiteLLM posts these bodies through httpx's content=, which adds no Content-Type at all.
pub(super) async fn post_raw(
    client: &ProxiedClient,
    url: &str,
    headers: HeaderMap,
    body: Vec<u8>,
    deadline: Duration,
) -> Result<UpstreamResponse, OperationError> {
    let target =
        Url::parse(url).map_err(|source| failure(format!("the {url} is not a URL: {source}")))?;
    let mut built = client
        .client
        .post(target)
        .timeout(deadline)
        .headers(headers)
        .body(body)
        .build()
        .map_err(|source| http_failure(HttpError::Request(source)))?;
    for (_name, value) in built
        .headers_mut()
        .iter_mut()
        .filter(|(name, _value)| SECRET_HEADERS.contains(&name.as_str()))
    {
        value.set_sensitive(true);
    }
    client
        .execute_buffered(built, client.limits.body_bytes)
        .await
        .map_err(http_failure)
}

// The petals handler posts a form the way httpx encodes a dict: urlencoded with a space as +.
pub(super) async fn post_form(
    client: &ProxiedClient,
    url: &str,
    headers: HeaderMap,
    body: String,
    deadline: Duration,
) -> Result<StreamResponse, OperationError> {
    let target =
        Url::parse(url).map_err(|source| failure(format!("the {url} is not a URL: {source}")))?;
    let request = OutboundRequest {
        method: Method::POST,
        url: target,
        query: Vec::new(),
        headers,
        body: RequestBody::Bytes {
            content_type: HeaderValue::from_static("application/x-www-form-urlencoded"),
            data: body.into_bytes(),
        },
        deadline,
    };
    client
        .send_following(request)
        .await
        .map_err(OperationError::from)
}

fn http_failure(source: HttpError) -> OperationError {
    if matches!(source, HttpError::Timeout) {
        return OperationError::Timeout;
    }
    OperationError::from(TransportError::Rejected(source))
}
