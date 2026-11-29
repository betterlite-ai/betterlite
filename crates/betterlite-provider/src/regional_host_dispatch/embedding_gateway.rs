use std::time::Duration;

use betterlite_http::proxy::{ProxiedClient, UpstreamResponse};
use betterlite_models::controls::call_params::normalize_drop_params;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_openai::compatible_wire;
use betterlite_openai::dashscope_embedding;
use betterlite_openai::dashscope_embedding::error::DashscopeError;
use betterlite_openai::dashscope_family::{self, DashscopeFamily, FamilyEnv};
use betterlite_openai::embedding::EmbeddingRequest;
use betterlite_openai::gigachat_embedding::{self, EmbeddingRequestInput, GigaChatEmbeddingError};
use betterlite_openai::openai_base_config::Headers;
use betterlite_openai::volcengine_common::VolcEngineError;
use betterlite_openai::volcengine_embedding::error::VolcEngineEmbeddingError;
use betterlite_openai::volcengine_embedding::{
    params as volcengine_params, reply as volcengine_reply, request as volcengine_request,
};
use betterlite_prompts::arguments::json::{Json, Object};
use http::header::HeaderName;
use http::{HeaderMap, Method};
use indexmap::IndexMap;
use secrecy::{ExposeSecret as _, SecretString};
use serde::Serialize;
use url::Url;

use crate::hosted_platform_dispatch::call::EmbeddingCall;
use crate::operation::{EmbeddingOperation, OperationError, OperationResult};
use crate::prepared::body;
use crate::prepared::deployment::Deployment;
use crate::prepared::{PreparedChat, PreparedHttp, PreparedRequest, Upstream};
use crate::regional_host_dispatch::context::EmbeddingContext;
use crate::regional_host_dispatch::embedding::dispatch as embedding_dispatch;
use crate::regional_host_dispatch::gigachat::GigachatTokenBearer;
use crate::transform_retry::TransformRetry;

use super::gateway::runtime::RegionalRuntime;
use super::gateway::{
    Call, EmbeddingGatewayCall, Regional, RegionalPrepared, RegionalRequest, dispatch_error,
    failure, provider_error, unavailable,
};

mod tests;

// The reply body the shared embedding decoder accepts, the same bound the OpenAI adapter gives it.
const EMBEDDING_BODY_LIMIT: usize = 0x0200_0000;

// main.py's five embedding arms: B8312's dispatch resolves each key chain, then the provider's own port builds the request.
pub(super) fn prepare(
    regional: Regional,
    operation: &EmbeddingOperation,
    deployment: &Deployment,
) -> Result<PreparedRequest, OperationError> {
    let Some(runtime) = deployment.regional.as_deref() else {
        return Err(unavailable(regional));
    };
    let non_default = non_default_params(&operation.request)?;
    let api_base = Some(deployment.api_base.as_str()).filter(|base| !base.is_empty());
    let context = EmbeddingContext {
        aembedding: true,
        api_base,
        api_key: deployment.api_key.as_ref(),
        extra_headers: None,
        input: &operation.request.input,
        model: &operation.model,
        optional_params: &non_default,
        ssl_verify: None,
        timeout: deployment.timeout,
        settings: runtime.keys(),
    };
    let call = match embedding_dispatch(provider_id(regional), &context) {
        Some(Ok(resolved)) => resolved,
        Some(Err(error)) => return Err(dispatch_error(error)),
        None => return Err(unavailable(regional)),
    };
    Ok(PreparedRequest::Regional(RegionalPrepared {
        call: Call::Embedding(Box::new(EmbeddingGatewayCall { regional, call })),
        request: RegionalRequest::Embedding,
        stream: false,
    }))
}

const fn provider_id(regional: Regional) -> ProviderId {
    match regional {
        Regional::Volcengine => ProviderId::Volcengine,
        Regional::Dashscope => ProviderId::Dashscope,
        Regional::Qwencloud => ProviderId::Qwencloud,
        Regional::QwenAiPlatform => ProviderId::QwenAiPlatform,
        Regional::Gigachat => ProviderId::Gigachat,
        Regional::Minimax => ProviderId::Minimax,
        Regional::NlpCloud => ProviderId::NlpCloud,
        Regional::Ai21Chat => ProviderId::Ai21Chat,
        Regional::Modelscope => ProviderId::Modelscope,
        Regional::Tencent => ProviderId::Tencent,
    }
}

// get_optional_params_embeddings receives only the parameters the caller set.
fn non_default_params(request: &EmbeddingRequest) -> Result<Object, OperationError> {
    let mut fields: Object = body::convert(request)?;
    fields.shift_remove("model");
    fields.shift_remove("input");
    fields.retain(|_name, value| *value != Json::Null);
    Ok(fields)
}

pub(super) async fn execute(
    client: &ProxiedClient,
    runtime: &RegionalRuntime,
    call: &EmbeddingGatewayCall,
    deployment: &Deployment,
) -> Result<Upstream, OperationError> {
    match call.regional {
        Regional::Volcengine => volcengine(client, &call.call, deployment).await,
        Regional::Dashscope | Regional::Qwencloud | Regional::QwenAiPlatform => {
            let brand = family(call.regional).ok_or_else(|| unavailable(call.regional))?;
            dashscope(client, brand, &call.call).await
        }
        Regional::Gigachat => gigachat(client, runtime, &call.call).await,
        Regional::Minimax
        | Regional::NlpCloud
        | Regional::Ai21Chat
        | Regional::Modelscope
        | Regional::Tencent => Err(unavailable(call.regional)),
    }
}

async fn volcengine(
    client: &ProxiedClient,
    call: &EmbeddingCall,
    deployment: &Deployment,
) -> Result<Upstream, OperationError> {
    let mut optional = call.optional_params.clone();
    volcengine_params::map_openai_params(
        &call.optional_params,
        &mut optional,
        drop_params(deployment),
    )
    .map_err(volcengine_params_error)?;
    let caller = call.headers.clone().unwrap_or_default();
    let headers = volcengine_request::validate_environment(&caller, call.api_key.as_ref())
        .map_err(volcengine_params_error)?;
    let url = volcengine_request::get_complete_url(call.api_base.as_deref());
    let body = volcengine_request::transform_embedding_request(&call.model, &call.input, &optional);
    send(client, &url, &headers, &body, call.timeout).await
}

async fn dashscope(
    client: &ProxiedClient,
    brand: DashscopeFamily,
    call: &EmbeddingCall,
) -> Result<Upstream, OperationError> {
    let config = dashscope_family::embedding_config(brand, &empty_family_env());
    let caller = call.headers.clone().unwrap_or_default();
    let headers = config
        .validate_environment(
            call.api_key.as_ref().map(ExposeSecret::expose_secret),
            &caller,
        )
        .map_err(|error| failure(error.to_string()))?;
    let url = config.complete_url(call.api_base.as_deref());
    let non_default: IndexMap<String, Json> = body::convert(call.optional_params.clone())?;
    let optional = dashscope_embedding::map_openai_params(&non_default, IndexMap::new());
    let input: Json = body::convert(call.input.clone())?;
    let body = dashscope_embedding::transform_embedding_request(&call.model, &input, &optional);
    send(client, &url, &headers, &body, call.timeout).await
}

async fn gigachat(
    client: &ProxiedClient,
    runtime: &RegionalRuntime,
    call: &EmbeddingCall,
) -> Result<Upstream, OperationError> {
    let bearer = GigachatTokenBearer {
        tokens: runtime.tokens(),
    };
    let caller = call.headers.clone().unwrap_or_default();
    let built = gigachat_embedding::embedding_request(
        &bearer,
        &EmbeddingRequestInput {
            model: &call.model,
            input: &call.input,
            api_base: call.api_base.as_deref(),
            env_base: runtime.gigachat_route().api_base.as_deref(),
            credentials: credentials(call),
            caller_headers: &caller,
        },
    )
    .await
    .map_err(gigachat_error)?;
    send(
        client,
        &built.url,
        &built.headers,
        &built.body,
        call.timeout,
    )
    .await
}

// the arm's key is the credential chain get_llm_provider and the environment resolved for this call
fn credentials(call: &EmbeddingCall) -> Option<&SecretString> {
    call.api_key
        .as_ref()
        .filter(|key| !key.expose_secret().is_empty())
}

fn drop_params(deployment: &Deployment) -> bool {
    normalize_drop_params(deployment.drop_params.as_ref()) == Some(true)
        || deployment.global_drop_params
}

fn empty_family_env() -> FamilyEnv {
    FamilyEnv {
        base: None,
        brand_key: None,
        fallback_key: None,
        rerank_base: None,
        image_base: None,
    }
}

const fn family(regional: Regional) -> Option<DashscopeFamily> {
    match regional {
        Regional::Dashscope => Some(DashscopeFamily::Dashscope),
        Regional::Qwencloud => Some(DashscopeFamily::QwenCloud),
        Regional::QwenAiPlatform => Some(DashscopeFamily::QwenAiPlatform),
        Regional::Gigachat
        | Regional::Minimax
        | Regional::NlpCloud
        | Regional::Volcengine
        | Regional::Ai21Chat
        | Regional::Modelscope
        | Regional::Tencent => None,
    }
}

async fn send<T>(
    client: &ProxiedClient,
    url: &str,
    headers: &Headers,
    body: &T,
    timeout: Duration,
) -> Result<Upstream, OperationError>
where
    T: Serialize + ?Sized,
{
    let parsed = Url::parse(url)
        .map_err(|source| failure(format!("the embedding url {url} cannot be read: {source}")))?;
    let mut map = HeaderMap::new();
    for (name, value) in headers {
        let header_name = HeaderName::try_from(name.as_str()).map_err(|source| {
            failure(format!("the header name {name} cannot be sent: {source}"))
        })?;
        map.insert(header_name, body::header_value(value, name)?);
    }
    let encoded = serde_json::to_vec(body).map_err(|source| OperationError::Encode { source })?;
    let chat = PreparedChat {
        http: PreparedHttp {
            method: Method::POST,
            url: parsed,
            headers: map,
            body: encoded,
            deadline: timeout,
            body_limit: Some(EMBEDDING_BODY_LIMIT),
        },
        retry: TransformRetry::DISABLED,
        client_model: None,
    };
    chat.send(client, false).await
}

// A status of 400 or more is the provider's own error, raised before any reply transform runs.
pub(super) fn decode(
    call: &EmbeddingGatewayCall,
    response: UpstreamResponse,
) -> Result<OperationResult, OperationError> {
    if response.status >= 400 {
        let UpstreamResponse {
            status,
            headers,
            body,
        } = response;
        return Err(provider_error(status, headers, body));
    }
    let decoded = match call.regional {
        Regional::Volcengine => volcengine_reply::decode_reply(&response.body, &call.call.model)
            .map_err(volcengine_reply_error)?,
        Regional::Dashscope | Regional::Qwencloud | Regional::QwenAiPlatform => {
            dashscope_embedding::reply::decode_dashscope_embedding(
                &response.body,
                response.status,
                &call.call.model,
            )
            .map_err(dashscope_error)?
            .response
        }
        Regional::Gigachat => {
            gigachat_embedding::transform_response(&response.body).map_err(gigachat_error)?
        }
        Regional::Minimax
        | Regional::NlpCloud
        | Regional::Ai21Chat
        | Regional::Modelscope
        | Regional::Tencent => return Err(unavailable(call.regional)),
    };
    Ok(OperationResult::Embedding(Box::new(decoded)))
}

fn volcengine_reply_error(error: VolcEngineError) -> OperationError {
    provider_error(
        error.status_code,
        compatible_wire::header_map(&error.headers).unwrap_or_default(),
        error.message.into_bytes(),
    )
}

fn dashscope_error(error: DashscopeError) -> OperationError {
    provider_error(
        error.status_code,
        compatible_wire::header_map(&error.headers).unwrap_or_default(),
        error.message.into_bytes(),
    )
}

fn volcengine_params_error(error: VolcEngineEmbeddingError) -> OperationError {
    match error {
        VolcEngineEmbeddingError::MissingApiKey => OperationError::MissingApiKey,
        kept @ (VolcEngineEmbeddingError::UnsupportedEncodingFormat { .. }
        | VolcEngineEmbeddingError::UnsupportedParam { .. }) => {
            provider_error(400, HeaderMap::new(), kept.to_string().into_bytes())
        }
    }
}

fn gigachat_error(error: GigaChatEmbeddingError) -> OperationError {
    let headers = error
        .headers
        .as_ref()
        .map_or_else(HeaderMap::new, |headers| {
            compatible_wire::header_map(headers).unwrap_or_default()
        });
    provider_error(error.status_code, headers, error.message.into_bytes())
}
