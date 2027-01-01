use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_http::proxy::{ProxiedClient, UpstreamResponse};
use betterlite_models::controls::call_params::normalize_drop_params;
use betterlite_models::decisions::Json as DecisionsJson;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_openai::dashscope_embedding;
use betterlite_openai::dashscope_family::{self, DashscopeFamily};
use betterlite_openai::embedding::EmbeddingRequest;
use betterlite_openai::gigachat_embedding::{self, EmbeddingRequestInput};
use betterlite_openai::openai_base_config::Object as OpenAiObject;
use betterlite_openai::volcengine_embedding::{
    params as volcengine_params, reply as volcengine_reply, request as volcengine_request,
};
use betterlite_prompts::arguments::json::{Json, Object};
use indexmap::IndexMap;
use secrecy::ExposeSecret;

use crate::hosted_platform_dispatch::call::EmbeddingCall;
use crate::operation::{EmbeddingOperation, OperationError, OperationResult};
use crate::prepared::body;
use crate::prepared::deployment::Deployment;
use crate::prepared::{PreparedRequest, Upstream};
use crate::regional_host_dispatch::context::EmbeddingContext;
use crate::regional_host_dispatch::embedding::dispatch as embedding_dispatch;
use crate::regional_host_dispatch::gigachat::{GigachatTokenBearer, live_call};

use self::transport::{
    dashscope_error, gigachat_error, send, volcengine_params_error, volcengine_reply_error,
};
use super::compatible_gateway::flatten_extra;
use super::gateway::runtime::RegionalRuntime;
use super::gateway::{
    Call, EmbeddingGatewayCall, Regional, RegionalPrepared, RegionalRequest, dispatch_error,
    empty_family_env, failure, provider_error, unavailable,
};

mod tests;
mod transport;

// main.py's five embedding arms: B8312's dispatch resolves each key chain, then the provider's own port builds the request.
pub(super) fn prepare(
    regional: Regional,
    operation: &EmbeddingOperation,
    deployment: &Deployment,
) -> Result<PreparedRequest, OperationError> {
    let Some(runtime) = deployment.regional.as_deref() else {
        return Err(unavailable(regional));
    };
    let mut non_default = non_default_params(&operation.request)?;
    // main.py hands these arms the call's extra_headers alone
    let extra: Option<BTreeMap<String, String>> = non_default
        .shift_remove("extra_headers")
        .map(body::convert)
        .transpose()?;
    let api_base = Some(deployment.api_base.as_str()).filter(|base| !base.is_empty());
    let context = EmbeddingContext {
        aembedding: true,
        api_base,
        api_key: deployment.api_key.as_ref(),
        extra_headers: extra.as_ref(),
        input: &operation.request.input,
        model: &operation.model,
        optional_params: &non_default,
        ssl_verify: None,
        timeout: deployment.timeout,
        settings: &runtime.keys,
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
        Regional::Dashscope => dashscope(client, DashscopeFamily::Dashscope, &call.call).await,
        Regional::Qwencloud => dashscope(client, DashscopeFamily::QwenCloud, &call.call).await,
        Regional::QwenAiPlatform => {
            dashscope(client, DashscopeFamily::QwenAiPlatform, &call.call).await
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
    let mut params = call.optional_params.clone();
    let extra = params.shift_remove("extra_body");
    let non_default: OpenAiObject = body::convert(params)?;
    let mut optional = OpenAiObject::new();
    volcengine_params::map_openai_params(&non_default, &mut optional, drop_params(deployment))
        .map_err(volcengine_params_error)?;
    let caller = call.headers.clone().unwrap_or_default();
    let headers = volcengine_request::validate_environment(&caller, call.api_key.as_ref())
        .map_err(volcengine_params_error)?;
    let url = volcengine_request::get_complete_url(call.api_base.as_deref());
    let transformed =
        volcengine_request::transform_embedding_request(&call.model, &call.input, &optional);
    let mut payload: Object = body::convert(transformed)?;
    // llm_http_handler.py merges extra_body over the transformed request
    if let Some(fields) = extra {
        payload.insert(String::from("extra_body"), fields);
        flatten_extra(&mut payload)?;
    }
    send(client, &url, &headers, &payload, call.timeout).await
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
    let non_default: IndexMap<String, DecisionsJson> = body::convert(call.optional_params.clone())?;
    let optional = dashscope_embedding::map_openai_params(&non_default, IndexMap::new());
    let input: DecisionsJson = body::convert(call.input.clone())?;
    let payload = dashscope_embedding::transform_embedding_request(&call.model, &input, &optional);
    send(client, &url, &headers, &payload, call.timeout).await
}

async fn gigachat(
    client: &ProxiedClient,
    runtime: &RegionalRuntime,
    call: &EmbeddingCall,
) -> Result<Upstream, OperationError> {
    let live = live_call(
        &runtime.secrets,
        &runtime.keys,
        call.api_key.as_ref(),
        call.api_base.as_deref(),
    )
    .await?;
    let bearer = GigachatTokenBearer {
        tokens: Arc::clone(&runtime.tokens),
    };
    let caller = call.headers.clone().unwrap_or_default();
    let built = gigachat_embedding::embedding_request(
        &bearer,
        &EmbeddingRequestInput {
            model: &call.model,
            input: &call.input,
            api_base: call.api_base.as_deref(),
            env_base: live.base.as_deref(),
            credentials: live.key.as_ref(),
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

fn drop_params(deployment: &Deployment) -> bool {
    normalize_drop_params(deployment.drop_params.as_ref()) == Some(true)
        || deployment.global_drop_params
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
