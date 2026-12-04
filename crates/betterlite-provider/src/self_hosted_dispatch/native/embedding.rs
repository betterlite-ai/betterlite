use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::UpstreamResponse;
use betterlite_http::proxy::outbound::RequestBody;
use betterlite_openai::embedding::EmbeddingResponse;
use betterlite_prompts::arguments::json::Json;
use http::HeaderMap;
use indexmap::IndexMap;
use serde::Serialize;

use crate::ollama_generate::embed::{
    OllamaEmbeddingRequest, embed_url, transform_embedding_request as ollama_embed_request,
    transform_embedding_response as ollama_embed_reply,
};
use crate::operation::{EmbeddingOperation, OperationError, OperationResult, success};
use crate::prepared::body;
use crate::prepared::deployment::Deployment;
use crate::prepared::{PreparedRequest, Upstream};
use crate::self_hosted_dispatch::call::{
    EmbeddingCall as ResolvedEmbedding, EmbeddingRequest, OllamaRequest,
};
use crate::self_hosted_dispatch::gateway;
use crate::self_hosted_dispatch::runtime::SelfHostedRuntime;
use crate::self_hosted_dispatch::{SelfHosted, SelfHostedPrepared};
use crate::triton::embedding::{
    EmbeddingRequest as TritonEmbeddingRequest,
    transform_embedding_request as triton_embed_request,
    transform_embedding_response as triton_embed_reply,
};

use super::counter::RuntimeCount;
use super::{Body, EmbeddingCall, NativeCall, failure, post, raised};

// Prepare the resolved native wire body once; execute sends it and awaits the reply transform.
pub(crate) fn prepare(
    member: SelfHosted,
    operation: &EmbeddingOperation,
    deployment: &Deployment,
    runtime: &SelfHostedRuntime,
) -> Result<PreparedRequest, OperationError> {
    let (call, request) =
        gateway::embedding::resolved_values(member, operation, deployment, runtime)?;
    let client_model = operation
        .request
        .model
        .clone()
        .filter(|model| !model.is_empty());
    let (wire_request, url) = embedding_request(request, &call)?;
    let native = EmbeddingCall {
        member,
        client_model,
        model: call.model,
        timeout: call.timeout,
        request: wire_request,
        url,
    };
    Ok(PreparedRequest::SelfHosted(SelfHostedPrepared::Native(
        NativeCall::Embedding(Box::new(native)),
    )))
}

pub(super) async fn execute(
    call: &EmbeddingCall,
    client: &ProxiedClient,
    deployment: &Deployment,
) -> Result<Upstream, OperationError> {
    let runtime = gateway::runtime_for(call.member, deployment)?;
    let encoded = match &call.request {
        WireRequest::Ollama(request) => serde_json::to_vec(&OllamaWire {
            model: &request.model,
            input: &request.input,
            truncate: request.truncate.as_ref(),
            options: request.options.as_ref(),
            keep_alive: request.keep_alive.as_ref(),
            dimensions: request.dimensions.as_ref(),
        }),
        WireRequest::Triton(request) => serde_json::to_vec(request),
    }
    .map_err(|source| OperationError::Encode { source })?;
    let response = post(
        client,
        &call.url,
        HeaderMap::new(),
        Body::Followed(RequestBody::Json(encoded)),
        call.timeout,
    )
    .await?;
    let decoded = transformed(call, response, runtime).await?;
    embedding_body(&decoded)
}

pub(crate) fn decode(
    call: &EmbeddingCall,
    upstream: Upstream,
) -> Result<OperationResult, OperationError> {
    match upstream {
        Upstream::Buffered(response) => {
            let mut decoded: EmbeddingResponse = body::parse(response, "embedding")?;
            if let Some(model) = call.client_model.as_deref() {
                model.clone_into(&mut decoded.model);
            }
            Ok(OperationResult::Embedding(Box::new(decoded)))
        }
        Upstream::Streaming(_) => Err(failure(String::from(
            "the native embedding request was answered as a stream",
        ))),
        Upstream::Anthropic(_) => Err(failure(String::from(
            "the native embedding request was answered as an Anthropic upstream",
        ))),
    }
}

// The reply transforms already ran, so the buffered body is the OpenAI embedding JSON decode parses.
fn embedding_body(decoded: &EmbeddingResponse) -> Result<Upstream, OperationError> {
    let body = serde_json::to_vec(decoded).map_err(|source| OperationError::Encode { source })?;
    Ok(Upstream::Buffered(UpstreamResponse {
        status: 200,
        headers: HeaderMap::new(),
        body,
    }))
}

// The transform's optional fields stay absent on the wire, including options.
#[derive(Serialize)]
struct OllamaWire<'request> {
    model: &'request str,
    input: &'request [String],
    #[serde(skip_serializing_if = "Option::is_none")]
    truncate: Option<&'request Json>,
    #[serde(skip_serializing_if = "Option::is_none")]
    options: Option<&'request IndexMap<String, Json>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    keep_alive: Option<&'request Json>,
    #[serde(skip_serializing_if = "Option::is_none")]
    dimensions: Option<&'request Json>,
}

#[derive(Debug, Clone)]
pub(in crate::self_hosted_dispatch) enum WireRequest {
    Ollama(Box<OllamaEmbeddingRequest>),
    Triton(TritonEmbeddingRequest),
}

fn embedding_request(
    request: EmbeddingRequest,
    call: &ResolvedEmbedding,
) -> Result<(WireRequest, String), OperationError> {
    match request {
        EmbeddingRequest::Ollama(OllamaRequest {
            api_base,
            model,
            prompts,
            optional_params,
        }) => {
            let payload = ollama_embed_request(&model, &prompts, &optional_params)
                .map_err(|error| raised(error.status(), error.to_string()))?;
            Ok((WireRequest::Ollama(Box::new(payload)), embed_url(&api_base)))
        }
        EmbeddingRequest::Compatible { api_base, .. } => {
            let url = api_base.ok_or_else(|| {
                raised(
                    None,
                    String::from("api_base is required for a Triton embedding"),
                )
            })?;
            Ok((
                WireRequest::Triton(triton_embed_request(call.input.clone())),
                url,
            ))
        }
        EmbeddingRequest::Shared { .. } => Err(failure(String::from(
            "the Triton embedding arm answered a shared request",
        ))),
    }
}

async fn transformed(
    call: &EmbeddingCall,
    response: UpstreamResponse,
    runtime: &SelfHostedRuntime,
) -> Result<EmbeddingResponse, OperationError> {
    let model = match &call.request {
        WireRequest::Ollama(request) => &request.model,
        WireRequest::Triton(_) => &call.model,
    };
    let counter = RuntimeCount {
        counter: runtime.counter.as_ref(),
        model,
    };
    match &call.request {
        WireRequest::Ollama(request) => ollama_embed_reply(
            response.status,
            &response.body,
            model,
            &request.input,
            Some(&counter),
        )
        .await
        .map_err(|error| raised(error.status(), error.to_string())),
        WireRequest::Triton(request) => {
            let checked = success(response)?;
            let reply = triton_embed_reply(checked.status, &checked.body, model, request, &counter)
                .map_err(|error| raised(error.status(), error.to_string()))?;
            Ok(EmbeddingResponse {
                object: String::from("list"),
                data: reply.data,
                model: reply.model,
                usage: reply.usage,
            })
        }
    }
}
