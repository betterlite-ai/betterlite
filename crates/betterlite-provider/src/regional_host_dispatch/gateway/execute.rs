use std::str::from_utf8;
use std::sync::Arc;
use std::time::Duration;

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
use url::Url;
use uuid::Uuid;

use crate::anthropic_dispatch::gateway::logging as call_logging;
use crate::anthropic_dispatch::gateway::logging::TracingSink;
use crate::hosted_platform_dispatch::call::CompletionCall;
use crate::operation::OperationError;
use crate::prepared::TextHeaders;
use crate::prepared::body;
use crate::prepared::body::headers::insert_sources;
use crate::prepared::deployment::Deployment;
use crate::prepared::{PreparedRequest, Upstream};
use crate::regional_host_dispatch::context::CallLogging;
use crate::regional_host_dispatch::embedding_gateway;
use crate::regional_host_dispatch::gigachat::{
    self, GigachatFilesSettings, GigachatTokenBearer, LiveCall, live_call,
};
use crate::regional_host_dispatch::logging as regional_logging;
use betterlite_openai::request::is_credential_header;

use self::posting::{Posted, logged};
use super::runtime::RegionalRuntime;
use super::{Call, GigachatCall, Regional, dispatch_error, failure, provider_error, unavailable};

mod posting;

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
        Call::NlpCloud(call) => {
            let mut sent = call.chat.send(client, regional_prepared.stream).await?;
            logged(deployment, &sent, &call.model, &call.messages, Posted::Body)?;
            // transform_response builds its reply without the response headers, so LiteLLM forwards none
            if let Upstream::Buffered(response) = &mut sent {
                response.headers.clear();
            }
            Ok(sent)
        }
        Call::Compatible(call) => {
            let sent = call.chat.send(client, regional_prepared.stream).await?;
            logged(
                deployment,
                &sent,
                &call.model,
                &call.messages,
                Posted::Failure,
            )?;
            Ok(sent)
        }
        Call::Embedding(call) => {
            let Some(runtime) = deployment.regional.as_deref() else {
                return Err(unavailable(call.regional));
            };
            embedding_gateway::execute(client, runtime, call, deployment).await
        }
    }
}

async fn gigachat(
    client: &ProxiedClient,
    call: &GigachatCall,
    stream: bool,
    deployment: &Deployment,
) -> Result<Upstream, OperationError> {
    let runtime = deployment
        .regional
        .as_deref()
        .ok_or_else(|| unavailable(Regional::Gigachat))?;
    let request = gigachat_request(runtime, call, deployment).await?;
    let response = client
        .send_following(request)
        .await
        .map_err(OperationError::from)?;
    answer(client, runtime, call, response, stream).await
}

pub(super) async fn gigachat_request(
    runtime: &RegionalRuntime,
    call: &GigachatCall,
    deployment: &Deployment,
) -> Result<OutboundRequest, OperationError> {
    let Some(model_id) = deployment.model_id.as_deref() else {
        return Err(unavailable(Regional::Gigachat));
    };
    let live = live_call(
        &runtime.secrets,
        &runtime.keys,
        call.call.api_key.as_ref(),
        call.call.api_base.as_deref(),
    )
    .await?;
    let settings = GigachatFilesSettings {
        api_base: call.call.api_base.as_deref(),
        api_base_env: live.base.as_deref(),
        credentials: live.key.as_ref(),
    };
    let uploader = runtime.uploader(model_id, &settings);
    let bearer = GigachatTokenBearer {
        tokens: Arc::clone(&runtime.tokens),
    };
    let config = gigachat::chat_config(&bearer, &*uploader);
    let built = build_completion(&config, runtime, call, &live).await?;
    build_outbound(&built, call.text_headers.as_deref(), deployment.timeout)
}

// The completion request B8177 builds from the captured call, with the error posted as the arm's own does.
async fn build_completion(
    config: &GigachatChatConfig<'_>,
    runtime: &RegionalRuntime,
    call: &GigachatCall,
    live: &LiveCall,
) -> Result<CompletionRequest, OperationError> {
    let messages: Vec<ChatMessage> = body::convert(call.call.messages.clone())?;
    let optional: OpenAiObject = body::convert(call.call.optional_params.clone())?;
    let caller_headers: Headers = call.call.headers.clone().unwrap_or_default();
    let input = CompletionInput {
        model: &call.call.model,
        messages: &messages,
        api_base: call.call.api_base.as_deref(),
        env_base: live.base.as_deref(),
        api_key: live.key.as_ref(),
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

pub(super) fn header_map(headers: &HeaderMap) -> Headers {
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

fn build_outbound(
    request: &CompletionRequest,
    text_headers: Option<&TextHeaders>,
    deadline: Duration,
) -> Result<OutboundRequest, OperationError> {
    let url = Url::parse(&request.url).map_err(|source| {
        failure(format!(
            "the GigaChat url {} cannot be read: {source}",
            request.url
        ))
    })?;
    let mut headers = HeaderMap::new();
    if let Some(text) = text_headers {
        insert_sources(&mut headers, text.sources())?;
    }
    // The provider owns Authorization, Accept and Content-Type.
    for (name, value) in &request.headers {
        let header_name = HeaderName::try_from(name.as_str()).map_err(|source| {
            failure(format!("the header name {name} cannot be sent: {source}"))
        })?;
        let mut header_value = HeaderValue::try_from(value.as_str()).map_err(|source| {
            OperationError::InvalidHeader {
                name: name.clone(),
                source,
            }
        })?;
        header_value.set_sensitive(is_credential_header(header_name.as_str()));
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
