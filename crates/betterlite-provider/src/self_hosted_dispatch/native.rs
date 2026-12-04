use std::collections::BTreeMap;
use std::io::Error as IoError;
use std::time::Duration;

use betterlite_http::error::HttpError;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_http::proxy::{ProxiedClient, UpstreamResponse};
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::embedding::EmbeddingInput;
use betterlite_prompts::arguments::json::Object;
use betterlite_prompts::message_content::Message;
use http::header::{AUTHORIZATION, HeaderName};
use http::{HeaderMap, HeaderValue, Method};
use serde_json::Error as JsonError;
use url::Url;

use crate::operation::{ChatOperation, OperationError, OperationResult};
use crate::prepared::body;
use crate::prepared::deployment::Deployment;
use crate::prepared::{PreparedChat, PreparedRequest, Upstream};
use crate::self_hosted_dispatch::gateway::runtime_for;
use crate::self_hosted_dispatch::{SelfHosted, SelfHostedPrepared, SelfHostedResult};
use crate::stream_frames;

mod chat;
mod counter;
pub(crate) mod embedding;
mod streams;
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
    pub(super) input: EmbeddingInput,
    pub(super) timeout: Duration,
}

// B10233's Oobabooga stream request, whose raw lines the native frames writer reads.
#[derive(Debug, Clone)]
pub struct RelayCall {
    pub(super) chat: Box<PreparedChat>,
    pub(super) request: ChatRequest,
    pub(super) model: String,
}

// The Oobabooga stream keeps B10233's request and has its raw lines read as native frames.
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

pub(crate) async fn execute(
    call: &NativeCall,
    client: &ProxiedClient,
    deployment: &Deployment,
) -> Result<Upstream, OperationError> {
    match call {
        NativeCall::Relay(relay) => relay.chat.send(client, true).await,
        NativeCall::Chat(chat) => execute_chat(chat, client, deployment).await,
        NativeCall::Embedding(embedding) => embedding::execute(embedding, client, deployment).await,
    }
}

async fn execute_chat(
    chat: &ChatCall,
    client: &ProxiedClient,
    deployment: &Deployment,
) -> Result<Upstream, OperationError> {
    let runtime = runtime_for(chat.member, deployment)?;
    chat::requests::execute(chat, runtime, client).await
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
    let chunks = streams::chunks(SelfHosted::Oobabooga, response.body_stream());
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

// The body a native request sends: the Ollama buffered posts travel as raw content with no Content-Type and no redirects.
pub(super) enum Body {
    Raw(Vec<u8>),
    Followed(RequestBody),
}

pub(super) async fn post(
    client: &ProxiedClient,
    url: &str,
    headers: HeaderMap,
    body: Body,
    deadline: Duration,
) -> Result<UpstreamResponse, OperationError> {
    let target =
        Url::parse(url).map_err(|source| failure(format!("the {url} is not a URL: {source}")))?;
    match body {
        Body::Raw(data) => {
            let mut built = client
                .client
                .post(target)
                .timeout(deadline)
                .headers(headers)
                .body(data)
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
        Body::Followed(body) => {
            let request = OutboundRequest {
                method: Method::POST,
                url: target,
                query: Vec::new(),
                headers,
                body,
                deadline,
            };
            let response = client.send_following(request).await?;
            response
                .buffered(client.limits.body_bytes)
                .await
                .map_err(OperationError::from)
        }
    }
}

// A stream only hands its frames on when the provider accepted it; a failed stream buffers its body so decode reports the provider's own error.
pub(super) async fn stream_request(
    client: &ProxiedClient,
    url: &str,
    headers: HeaderMap,
    encoded: &[u8],
    deadline: Duration,
) -> Result<Upstream, OperationError> {
    let target =
        Url::parse(url).map_err(|source| failure(format!("the {url} is not a URL: {source}")))?;
    let request = OutboundRequest {
        method: Method::POST,
        url: target,
        query: Vec::new(),
        headers,
        body: RequestBody::Json(encoded.to_vec()),
        deadline,
    };
    let response = client.send_following(request).await?;
    if response.response.status().is_success() {
        return Ok(Upstream::Streaming(response));
    }
    let buffered = response
        .buffered(client.limits.body_bytes)
        .await
        .map_err(OperationError::from)?;
    Ok(Upstream::Buffered(buffered))
}

// The same headers betterlite-http marks sensitive when it builds its own outbound request
const SECRET_HEADERS: [&str; 4] = [
    "authorization",
    "proxy-authorization",
    "x-api-key",
    "api-key",
];

fn http_failure(source: HttpError) -> OperationError {
    if matches!(source, HttpError::Timeout) {
        return OperationError::Timeout;
    }
    OperationError::from(TransportError::Rejected(source))
}
