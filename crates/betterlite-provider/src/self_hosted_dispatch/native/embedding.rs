use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::UpstreamResponse;
use betterlite_http::proxy::outbound::RequestBody;
use betterlite_openai::embedding::EmbeddingResponse;
use http::HeaderMap;
use serde::Serialize;
use std::time::Duration;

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
use super::{
    Body, EmbeddingCall, EmbeddingValues, NativeCall, OllamaEmbedding, TritonEmbedding, failure,
    post, raised,
};

// The Ollama and Triton embedding arms resolve their own values at prepare; every transform is async, so execute sends and transforms.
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
    let values = embedding_values(request, &call)?;
    let native = EmbeddingCall {
        member,
        client_model,
        values,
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
    let (request, url, timeout) = request_body(&call.values)?;
    let encoded =
        serde_json::to_vec(&request).map_err(|source| OperationError::Encode { source })?;
    let response = post(
        client,
        &url,
        HeaderMap::new(),
        Body::Followed(RequestBody::Json(encoded)),
        timeout,
    )
    .await?;
    let decoded = transformed(&call.values, &request, response, runtime).await?;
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

fn embedding_values(
    request: EmbeddingRequest,
    call: &ResolvedEmbedding,
) -> Result<EmbeddingValues, OperationError> {
    Ok(match request {
        EmbeddingRequest::Ollama(OllamaRequest {
            api_base,
            model,
            prompts,
            optional_params,
        }) => EmbeddingValues::Ollama(OllamaEmbedding {
            api_base,
            model,
            prompts,
            optional_params,
            timeout: call.timeout,
        }),
        EmbeddingRequest::Compatible { api_base, .. } => {
            let base = api_base.ok_or_else(|| {
                raised(
                    None,
                    String::from("api_base is required for a Triton embedding"),
                )
            })?;
            EmbeddingValues::Triton(TritonEmbedding {
                api_base: base,
                model: call.model.clone(),
                input: call.input.clone(),
                timeout: call.timeout,
            })
        }
        EmbeddingRequest::Shared { .. } => {
            return Err(failure(String::from(
                "the Triton embedding arm answered a shared request",
            )));
        }
    })
}

#[derive(Serialize)]
#[serde(untagged)]
enum WireRequest {
    Ollama(OllamaEmbeddingRequest),
    Triton(TritonEmbeddingRequest),
}

fn request_body(
    values: &EmbeddingValues,
) -> Result<(WireRequest, String, Duration), OperationError> {
    match values {
        EmbeddingValues::Ollama(value) => {
            let request =
                ollama_embed_request(&value.model, &value.prompts, &value.optional_params)
                    .map_err(|error| raised(error.status(), error.to_string()))?;
            Ok((
                WireRequest::Ollama(request),
                embed_url(&value.api_base),
                value.timeout,
            ))
        }
        EmbeddingValues::Triton(value) => Ok((
            WireRequest::Triton(triton_embed_request(value.input.clone())),
            value.api_base.clone(),
            value.timeout,
        )),
    }
}

async fn transformed(
    values: &EmbeddingValues,
    request: &WireRequest,
    response: UpstreamResponse,
    runtime: &SelfHostedRuntime,
) -> Result<EmbeddingResponse, OperationError> {
    let model = match values {
        EmbeddingValues::Ollama(value) => &value.model,
        EmbeddingValues::Triton(value) => &value.model,
    };
    let counter = RuntimeCount {
        counter: runtime.counter.as_ref(),
        model,
    };
    match (values, request) {
        (EmbeddingValues::Ollama(value), WireRequest::Ollama(_)) => ollama_embed_reply(
            response.status,
            &response.body,
            model,
            &value.prompts,
            Some(&counter),
        )
        .await
        .map_err(|error| raised(error.status(), error.to_string())),
        (EmbeddingValues::Triton(_), WireRequest::Triton(sent)) => {
            let checked = success(response)?;
            let reply = triton_embed_reply(checked.status, &checked.body, model, sent, &counter)
                .map_err(|error| raised(error.status(), error.to_string()))?;
            Ok(EmbeddingResponse {
                object: String::from("list"),
                data: reply.data,
                model: reply.model,
                usage: reply.usage,
            })
        }
        (EmbeddingValues::Ollama(_), WireRequest::Triton(_))
        | (EmbeddingValues::Triton(_), WireRequest::Ollama(_)) => Err(failure(String::from(
            "embedding request and reply providers differ",
        ))),
    }
}
