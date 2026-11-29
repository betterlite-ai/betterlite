use std::str::from_utf8;
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::sections::regional_host_keys::Environment;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::StreamResponse;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_models::decisions::Json as LogJson;
use betterlite_openai::chat::ChatMessage;
use betterlite_openai::compatible_wire;
use betterlite_openai::gigachat_chat::config::GigachatChatConfig;
use betterlite_openai::gigachat_chat::error::GigaChatError;
use betterlite_openai::gigachat_chat::request::{
    CompletionInput, CompletionRequest, completion_request,
};
use betterlite_openai::openai_base_config::{Headers, Object as OpenAiObject};
use betterlite_prompts::message_content::Message;
use chrono::Utc;
use http::{HeaderMap, HeaderName, HeaderValue, Method};
use secrecy::{ExposeSecret as _, SecretString};
use url::Url;
use uuid::Uuid;

use crate::anthropic_dispatch::gateway::logging as call_logging;
use crate::anthropic_dispatch::gateway::logging::TracingSink;
use crate::hosted_platform_dispatch::call::CompletionCall;
use crate::operation::OperationError;
use crate::prepared::body;
use crate::prepared::deployment::Deployment;
use crate::prepared::{PreparedRequest, Upstream};
use crate::regional_host_dispatch::context::CallLogging;
use crate::regional_host_dispatch::gigachat::{self, GigachatFilesSettings, GigachatTokenBearer};
use crate::regional_host_dispatch::logging as regional_logging;
use crate::regional_host_dispatch::{compatible_gateway, embedding_gateway, nlp_cloud_gateway};

use super::runtime::RegionalRuntime;
use super::{
    Call, CompatibleCall, GigachatCall, NlpCloudCall, Regional, dispatch_error, failure,
    provider_error, unavailable,
};

pub(super) async fn execute(
    client: &ProxiedClient,
    prepared: &PreparedRequest,
    deployment: &Deployment,
) -> Result<Upstream, OperationError> {
    let PreparedRequest::Regional(regional_prepared) = prepared else {
        return Err(failure(String::from(
            "the regional adapter was given another prepared request",
        )));
    };
    match &regional_prepared.call {
        Call::Gigachat(call) => gigachat(client, call, regional_prepared.stream, deployment).await,
        Call::Minimax(chat) => chat.send(client, regional_prepared.stream).await,
        Call::NlpCloud(call) => nlp_cloud(client, deployment, call, regional_prepared.stream).await,
        Call::Compatible(call) => {
            compatible(client, deployment, call, regional_prepared.stream).await
        }
        Call::Embedding(call) => {
            let Some(runtime) = deployment.regional.as_deref() else {
                return Err(unavailable(call.regional));
            };
            embedding_gateway::execute(client, runtime, call, deployment).await
        }
    }
}

// The handler posts the buffered reply itself, and the arm has posted a stream before this send.
async fn nlp_cloud(
    client: &ProxiedClient,
    deployment: &Deployment,
    call: &NlpCloudCall,
    stream: bool,
) -> Result<Upstream, OperationError> {
    let sent = call.chat.send(client, stream).await?;
    let (Some(runtime), Upstream::Buffered(response)) = (deployment.regional.as_deref(), &sent)
    else {
        return Ok(sent);
    };
    let text = from_utf8(&response.body).unwrap_or_default();
    post_call(
        runtime,
        &call.model,
        &call.messages,
        LogJson::Text(text.to_owned()),
        None,
    )?;
    Ok(sent)
}

// _complete_custom_openai posts the call on a provider error and after a stream, and on no buffered success.
async fn compatible(
    client: &ProxiedClient,
    deployment: &Deployment,
    call: &CompatibleCall,
    stream: bool,
) -> Result<Upstream, OperationError> {
    let sent = call.chat.send(client, stream).await?;
    let Some(runtime) = deployment.regional.as_deref() else {
        return Ok(sent);
    };
    match &sent {
        Upstream::Buffered(response) if response.status >= 400 => {
            let text = from_utf8(&response.body).unwrap_or_default();
            let headers = header_map(&response.headers);
            post_call(
                runtime,
                &call.model,
                &call.messages,
                LogJson::Text(text.to_owned()),
                Some(&headers),
            )?;
        }
        Upstream::Streaming(_response) => {
            post_call(runtime, &call.model, &call.messages, LogJson::Null, None)?;
        }
        Upstream::Buffered(_) | Upstream::Anthropic(_) => {}
    }
    Ok(sent)
}

fn header_map(headers: &HeaderMap) -> Headers {
    headers
        .iter()
        .filter_map(|(name, value)| {
            value
                .to_str()
                .ok()
                .map(|written| (name.as_str().to_owned(), written.to_owned()))
        })
        .collect()
}

async fn gigachat(
    client: &ProxiedClient,
    call: &GigachatCall,
    stream: bool,
    deployment: &Deployment,
) -> Result<Upstream, OperationError> {
    let (Some(runtime), Some(model_id)) = (
        deployment.regional.as_deref(),
        deployment.model_id.as_deref(),
    ) else {
        return Err(unavailable(Regional::Gigachat));
    };
    let credentials = upload_credentials(&call.call, &runtime.keys.environment);
    let settings = GigachatFilesSettings {
        api_base: call.call.api_base.as_deref(),
        api_base_env: runtime.gigachat_route.api_base.as_deref(),
        credentials,
    };
    let uploader = runtime.uploader(model_id, &settings);
    let bearer = GigachatTokenBearer {
        tokens: Arc::clone(&runtime.tokens),
    };
    let config = gigachat::chat_config(&bearer, &*uploader);
    let built = build_completion(&config, runtime, call).await?;
    let request = build_outbound(&built, deployment.timeout)?;
    let response = client
        .send_following(request)
        .await
        .map_err(OperationError::from)?;
    answer(client, runtime, call, response, stream).await
}

// _upload_image reads _current_credentials, the chain validate_environment resolved for this call
pub(super) fn upload_credentials<'value>(
    call: &'value CompletionCall,
    keys: &'value Environment,
) -> Option<&'value SecretString> {
    [
        call.api_key.as_ref(),
        keys.gigachat_credentials.as_ref(),
        keys.gigachat_api_key.as_ref(),
    ]
    .into_iter()
    .flatten()
    .find(|value| !value.expose_secret().is_empty())
}

// The completion request B8177 builds from the captured call, with the error posted as the arm's own does.
async fn build_completion(
    config: &GigachatChatConfig<'_>,
    runtime: &RegionalRuntime,
    call: &GigachatCall,
) -> Result<CompletionRequest, OperationError> {
    let keys = &runtime.keys.environment;
    let messages: Vec<ChatMessage> = body::convert(call.call.messages.clone())?;
    let optional: OpenAiObject = body::convert(call.call.optional_params.clone())?;
    let caller_headers: Headers = call.call.headers.clone().unwrap_or_default();
    let input = CompletionInput {
        model: &call.call.model,
        messages: &messages,
        api_base: call.call.api_base.as_deref(),
        env_base: runtime.gigachat_route.api_base.as_deref(),
        api_key: call.call.api_key.as_ref(),
        credentials: keys.gigachat_credentials.as_ref(),
        fallback_key: keys.gigachat_api_key.as_ref(),
        caller_headers: &caller_headers,
        optional_params: &optional,
    };
    match completion_request(config, &input).await {
        Ok(built) => Ok(built),
        Err(error) => {
            post_error(runtime, &call.call, &error.message, error.headers.as_ref())?;
            Err(gigachat_error(error))
        }
    }
}

fn build_outbound(
    request: &CompletionRequest,
    deadline: Duration,
) -> Result<OutboundRequest, OperationError> {
    let url = Url::parse(&request.url).map_err(|source| {
        failure(format!(
            "the GigaChat url {} cannot be read: {source}",
            request.url
        ))
    })?;
    let mut headers = HeaderMap::new();
    for (name, value) in &request.headers {
        let header_name = HeaderName::try_from(name.as_str()).map_err(|source| {
            failure(format!("the header name {name} cannot be sent: {source}"))
        })?;
        let header_value = HeaderValue::try_from(value.as_str()).map_err(|source| {
            OperationError::InvalidHeader {
                name: name.clone(),
                source,
            }
        })?;
        headers.insert(header_name, header_value);
    }
    let body =
        serde_json::to_vec(&request.body).map_err(|source| OperationError::Encode { source })?;
    Ok(OutboundRequest {
        method: Method::POST,
        url,
        query: Vec::new(),
        headers,
        body: RequestBody::Json(body),
        deadline,
    })
}

// A provider error answers with its status and body, after the post the GigaChat arm makes only then.
async fn answer(
    client: &ProxiedClient,
    runtime: &RegionalRuntime,
    call: &GigachatCall,
    response: StreamResponse,
    stream: bool,
) -> Result<Upstream, OperationError> {
    if response.response.status().as_u16() >= 400 {
        let error = response
            .buffered(client.limits.body_bytes)
            .await
            .map_err(OperationError::from)?;
        let text = from_utf8(&error.body).unwrap_or_default();
        let headers = header_map(&error.headers);
        post_error(runtime, &call.call, text, Some(&headers))?;
        return Err(provider_error(error.status, error.headers, error.body));
    }
    if stream {
        return Ok(Upstream::Streaming(response));
    }
    let mut buffered = response
        .buffered(client.limits.body_bytes)
        .await
        .map_err(OperationError::from)?;
    // GigaChatConfig.transform_response builds its reply without the response headers, so LiteLLM forwards none.
    buffered.headers.clear();
    Ok(Upstream::Buffered(buffered))
}

// GigaChat's post_call fires only on an error, so execute builds the state the arm would have posted with.
fn post_error(
    runtime: &RegionalRuntime,
    call: &CompletionCall,
    message: &str,
    headers: Option<&Headers>,
) -> Result<(), OperationError> {
    post_call(
        runtime,
        &call.model,
        &call.messages,
        LogJson::Text(message.to_owned()),
        headers,
    )
}

fn post_call(
    runtime: &RegionalRuntime,
    model: &str,
    messages: &[Message],
    original: LogJson,
    headers: Option<&Headers>,
) -> Result<(), OperationError> {
    let (mut state, env) = call_logging::state(
        &TracingSink,
        &runtime.redactor,
        model,
        &Uuid::new_v4().to_string(),
        Utc::now().fixed_offset(),
    )
    .map_err(|source| failure(format!("the call logging could not start: {source}")))?;
    let mut log = CallLogging {
        state: &mut state,
        env: &env,
    };
    regional_logging::post(&mut log, messages, original, headers).map_err(dispatch_error)
}

// A GigaChatError carries the status, headers and text LiteLLM raises as the provider's answer.
pub(super) fn gigachat_error(error: GigaChatError) -> OperationError {
    let headers = error
        .headers
        .as_ref()
        .map_or_else(HeaderMap::new, |headers| {
            compatible_wire::header_map(headers).unwrap_or_default()
        });
    provider_error(error.status_code, headers, error.message.into_bytes())
}
