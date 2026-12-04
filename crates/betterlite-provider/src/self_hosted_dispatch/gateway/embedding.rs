use betterlite_http::proxy::{ProxiedClient, UpstreamResponse};
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_openai::embedding::{
    EmbeddingInput, EmbeddingRecord, EmbeddingResponse, EmbeddingUsage, EmbeddingVector,
};
use betterlite_openai::hosted_vllm;
use betterlite_openai::local_servers::oobabooga;
use betterlite_prompts::arguments::json::Object;
use http::HeaderMap;
use secrecy::SecretString;

use crate::compatible_embedding_call::send_shared;
use crate::operation::{EmbeddingOperation, OperationError, OperationResult, success};
use crate::prepared::body;
use crate::prepared::deployment::Deployment;
use crate::prepared::{PreparedRequest, Upstream};
use crate::self_hosted_dispatch::SelfHosted;
use crate::self_hosted_dispatch::SelfHostedPrepared;
use crate::self_hosted_dispatch::call::{EmbeddingCall, EmbeddingRequest};
use crate::self_hosted_dispatch::context::{DispatchSettings, EmbeddingContext};
use crate::self_hosted_dispatch::embedding::dispatch as dispatch_arm;
use crate::self_hosted_dispatch::runtime::SelfHostedRuntime;

use super::params;
use super::reply::reply_error;
use super::{SharedCall, call_logging, client_model, dispatch_error, failure, raised, runtime_for};

mod request;

// The values the member's embedding arm resolved before its provider config builds the request.
struct Compatible {
    api_base: Option<String>,
    api_key: Option<SecretString>,
    input: EmbeddingInput,
    optional_params: Object,
}

pub(super) fn prepare(
    member: SelfHosted,
    operation: &EmbeddingOperation,
    deployment: &Deployment,
    runtime: &SelfHostedRuntime,
) -> Result<PreparedRequest, OperationError> {
    if member == SelfHosted::Llamafile || member == SelfHosted::LmStudio {
        return shared_prepared(member, operation, deployment);
    }
    let call = embedding_call(member, operation, deployment)?;
    let context = EmbeddingContext {
        settings: DispatchSettings::from(&runtime.settings),
        environment: &runtime.environment,
        compatible: &runtime.compatible,
        globals: &runtime.globals,
    };
    let request = dispatch_arm(provider_id(member), &call, &context)
        .ok_or_else(|| unsupported(member))?
        .map_err(dispatch_error)?;
    compatible_request(member, operation, deployment, request, runtime)
}

// The arm's compatible request, sent over the member's own wire.
fn compatible_request(
    member: SelfHosted,
    operation: &EmbeddingOperation,
    deployment: &Deployment,
    request: EmbeddingRequest,
    runtime: &SelfHostedRuntime,
) -> Result<PreparedRequest, OperationError> {
    let EmbeddingRequest::Compatible {
        api_base,
        api_key,
        input,
        optional_params,
        ..
    } = request
    else {
        return Err(unsupported(member));
    };
    let compatible = Compatible {
        api_base,
        api_key,
        input,
        optional_params,
    };
    if member == SelfHosted::HostedVllm {
        request::hosted_vllm_request(operation, deployment, &compatible, runtime)
    } else if member == SelfHosted::Oobabooga {
        request::oobabooga_request(operation, deployment, &compatible)
    } else {
        request::xinference_request(operation, deployment, compatible)
    }
}

// The Ollama and Triton arms' own resolved values, which B10234's native module sends and transforms.
pub(crate) fn native_values(
    member: SelfHosted,
    operation: &EmbeddingOperation,
    deployment: &Deployment,
    runtime: &SelfHostedRuntime,
) -> Result<(EmbeddingCall, EmbeddingRequest), OperationError> {
    let call = embedding_call(member, operation, deployment)?;
    let context = EmbeddingContext {
        settings: DispatchSettings::from(&runtime.settings),
        environment: &runtime.environment,
        compatible: &runtime.compatible,
        globals: &runtime.globals,
    };
    let request = dispatch_arm(provider_id(member), &call, &context)
        .ok_or_else(|| unsupported(member))?
        .map_err(dispatch_error)?;
    Ok((call, request))
}

// The ready openai_like call that execute re-dispatches and sends over the shared embedding path.
fn shared_prepared(
    member: SelfHosted,
    operation: &EmbeddingOperation,
    deployment: &Deployment,
) -> Result<PreparedRequest, OperationError> {
    let call = embedding_call(member, operation, deployment)?;
    Ok(PreparedRequest::SelfHosted(SelfHostedPrepared::Shared(
        SharedCall { member, call },
    )))
}

pub(super) async fn execute(
    inner: &SharedCall,
    client: &ProxiedClient,
    deployment: &Deployment,
) -> Result<Upstream, OperationError> {
    let SharedCall { member, call } = inner;
    let runtime = runtime_for(*member, deployment)?;
    let context = EmbeddingContext {
        settings: DispatchSettings::from(&runtime.settings),
        environment: &runtime.environment,
        compatible: &runtime.compatible,
        globals: &runtime.globals,
    };
    let request = dispatch_arm(provider_id(*member), call, &context)
        .ok_or_else(|| unsupported(*member))?
        .map_err(dispatch_error)?;
    let EmbeddingRequest::Shared { call: shared, .. } = request else {
        return Err(failure(String::from(
            "the shared embedding arm answered another request",
        )));
    };
    let (mut state, env) = call_logging(runtime, &call.model)?;
    let response = send_shared(*shared, client, &mut state, &env)
        .await
        .map_err(|error| raised(error.status_code(), error.to_string()))?;
    let body = serde_json::to_vec(&response).map_err(|source| OperationError::Encode { source })?;
    Ok(Upstream::Buffered(UpstreamResponse {
        status: 200,
        headers: HeaderMap::new(),
        body,
    }))
}

pub(super) fn decode_shared(
    _inner: &SharedCall,
    upstream: Upstream,
) -> Result<OperationResult, OperationError> {
    let Upstream::Buffered(response) = upstream else {
        return Err(failure(String::from(
            "the shared embedding answered as a stream",
        )));
    };
    let decoded: EmbeddingResponse = body::parse(response, "embedding")?;
    Ok(OperationResult::Embedding(Box::new(decoded)))
}

pub(super) fn decode(
    member: SelfHosted,
    prepared: &PreparedRequest,
    upstream: Upstream,
) -> Result<OperationResult, OperationError> {
    let Upstream::Buffered(response) = upstream else {
        return Err(failure(String::from(
            "the embedding endpoint answered as a stream",
        )));
    };
    if member == SelfHosted::HostedVllm {
        let checked = success(response)?;
        let mut log = |_text: &str| {};
        let mut decoded =
            hosted_vllm::embedding::transform_embedding_response(&checked.body, &mut log)
                .map_err(|error| raised(Some(error.status_code()), error.to_string()))?;
        restamp(prepared, &mut decoded);
        return Ok(OperationResult::Embedding(Box::new(decoded)));
    }
    if member == SelfHosted::Oobabooga {
        return oobabooga_decode(prepared, response);
    }
    let mut decoded: EmbeddingResponse = body::parse(response, "embedding")?;
    restamp(prepared, &mut decoded);
    Ok(OperationResult::Embedding(Box::new(decoded)))
}

fn oobabooga_decode(
    prepared: &PreparedRequest,
    response: UpstreamResponse,
) -> Result<OperationResult, OperationError> {
    let checked = success(response)?;
    let text = String::from_utf8(checked.body).map_err(|error| raised(None, error.to_string()))?;
    let model = client_model(prepared).unwrap_or_default();
    let reply =
        oobabooga::reply::transform_embedding_response(model, &text).map_err(reply_error)?;
    let mut decoded = EmbeddingResponse {
        object: String::from("list"),
        data: vec![EmbeddingRecord {
            object: String::from("embedding"),
            embedding: EmbeddingVector::Floats(reply.embedding),
            index: 0,
        }],
        model: reply.model,
        usage: EmbeddingUsage {
            prompt_tokens: u32::try_from(reply.prompt_tokens).unwrap_or(u32::MAX),
            completion_tokens: 0,
            completion_tokens_details: None,
            prompt_tokens_details: None,
            total_tokens: u32::try_from(reply.total_tokens).unwrap_or(u32::MAX),
        },
    };
    restamp(prepared, &mut decoded);
    Ok(OperationResult::Embedding(Box::new(decoded)))
}

// The proxy writes the client's own model name over the routed reply's.
fn restamp(prepared: &PreparedRequest, decoded: &mut EmbeddingResponse) {
    if let Some(model) = client_model(prepared) {
        model.clone_into(&mut decoded.model);
    }
}

fn embedding_call(
    member: SelfHosted,
    operation: &EmbeddingOperation,
    deployment: &Deployment,
) -> Result<EmbeddingCall, OperationError> {
    Ok(EmbeddingCall {
        model: deployment.model.clone(),
        input: operation.request.input.clone(),
        optional_params: params::embedding_options(member, operation, deployment)?,
        litellm_params: Object::new(),
        api_key: deployment.api_key.clone(),
        api_base: Some(deployment.api_base.clone()).filter(|base| !base.is_empty()),
        headers: None,
        timeout: deployment.timeout,
        aembedding: true,
    })
}

const fn provider_id(member: SelfHosted) -> ProviderId {
    match member {
        SelfHosted::HostedVllm => ProviderId::HostedVllm,
        SelfHosted::Vllm => ProviderId::Vllm,
        SelfHosted::Oobabooga => ProviderId::Oobabooga,
        SelfHosted::Lemonade => ProviderId::Lemonade,
        SelfHosted::DockerModelRunner => ProviderId::DockerModelRunner,
        SelfHosted::Llamafile => ProviderId::Llamafile,
        SelfHosted::LmStudio => ProviderId::LmStudio,
        SelfHosted::Xinference => ProviderId::Xinference,
        SelfHosted::Ollama => ProviderId::Ollama,
        SelfHosted::OllamaChat => ProviderId::OllamaChat,
        SelfHosted::Triton => ProviderId::Triton,
        SelfHosted::Petals => ProviderId::Petals,
    }
}

fn unsupported(member: SelfHosted) -> OperationError {
    OperationError::UnsupportedOperation {
        provider: member.slug().to_owned(),
        operation: String::from("embedding"),
    }
}
