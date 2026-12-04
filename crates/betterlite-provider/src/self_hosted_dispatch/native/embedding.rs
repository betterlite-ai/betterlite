use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::UpstreamResponse;
use betterlite_http::proxy::outbound::RequestBody;
use betterlite_openai::embedding::EmbeddingResponse;
use http::HeaderMap;

use crate::ollama_generate::embed::{
    embed_url, transform_embedding_request as ollama_embed_request,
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
    match &call.values {
        EmbeddingValues::Ollama(value) => ollama(value, runtime, client).await,
        EmbeddingValues::Triton(value) => triton(value, runtime, client).await,
    }
}

pub(super) fn decode(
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

async fn ollama(
    value: &OllamaEmbedding,
    runtime: &SelfHostedRuntime,
    client: &ProxiedClient,
) -> Result<Upstream, OperationError> {
    let request = ollama_embed_request(&value.model, &value.prompts, &value.optional_params)
        .map_err(|error| raised(error.status(), error.to_string()))?;
    let encoded =
        serde_json::to_vec(&request).map_err(|source| OperationError::Encode { source })?;
    let url = embed_url(&value.api_base);
    let response = post(
        client,
        &url,
        HeaderMap::new(),
        Body::Followed(RequestBody::Json(encoded)),
        value.timeout,
    )
    .await?;
    let counter = RuntimeCount {
        counter: runtime.counter.as_ref(),
        model: &value.model,
    };
    let decoded = ollama_embed_reply(
        response.status,
        &response.body,
        &value.model,
        &value.prompts,
        Some(&counter),
    )
    .await
    .map_err(|error| raised(error.status(), error.to_string()))?;
    embedding_body(&decoded)
}

async fn triton(
    value: &TritonEmbedding,
    runtime: &SelfHostedRuntime,
    client: &ProxiedClient,
) -> Result<Upstream, OperationError> {
    let request = triton_embed_request(value.input.clone());
    let encoded =
        serde_json::to_vec(&request).map_err(|source| OperationError::Encode { source })?;
    let checked = success(
        post(
            client,
            &value.api_base,
            HeaderMap::new(),
            Body::Followed(RequestBody::Json(encoded)),
            value.timeout,
        )
        .await?,
    )?;
    let counter = RuntimeCount {
        counter: runtime.counter.as_ref(),
        model: &value.model,
    };
    let reply = triton_embed_reply(
        checked.status,
        &checked.body,
        &value.model,
        &request,
        &counter,
    )
    .map_err(|error| raised(error.status(), error.to_string()))?;
    let decoded = EmbeddingResponse {
        object: String::from("list"),
        data: reply.data,
        model: reply.model,
        usage: reply.usage,
    };
    embedding_body(&decoded)
}
