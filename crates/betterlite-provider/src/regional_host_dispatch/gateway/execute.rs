use std::str::from_utf8;
use std::sync::Arc;

use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::UpstreamResponse;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_models::decisions::Json as LogJson;
use betterlite_openai::chat::ChatMessage;
use betterlite_openai::gigachat_chat::request::{CompletionInput, completion_request};
use betterlite_openai::openai_base_config::{Headers, Object as OpenAiObject};
use chrono::Utc;
use http::{HeaderMap, HeaderName, HeaderValue, Method};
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

use super::prepare::gigachat_error;
use super::runtime::RegionalRuntime;
use super::{Call, GigachatCall, Regional, dispatch_error, failure, provider_error, unavailable};

pub(super) async fn execute(
    _regional: Regional,
    client: &ProxiedClient,
    prepared: &PreparedRequest,
    deployment: &Deployment,
) -> Result<Upstream, OperationError> {
    let PreparedRequest::Regional(prepared) = prepared else {
        return Err(failure(String::from(
            "the regional adapter was given another prepared request",
        )));
    };
    match &prepared.call {
        Call::Gigachat(call) => gigachat(client, call, prepared.stream, deployment).await,
        Call::Minimax(chat) => chat.send(client, prepared.stream).await,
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
    let model_id = deployment
        .model_id
        .as_deref()
        .ok_or_else(|| unavailable(Regional::Gigachat))?;
    let keys = &runtime.keys.environment;
    let files = GigachatFilesSettings {
        api_base: call.call.api_base.as_deref(),
        api_base_env: runtime.gigachat_route.api_base.as_deref(),
        credentials: keys.gigachat_credentials.as_ref(),
    };
    let uploader = runtime.uploader(model_id, &files);
    let bearer = GigachatTokenBearer {
        tokens: Arc::clone(&runtime.tokens),
    };
    let config = gigachat::chat_config(&bearer, &*uploader);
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
    let built = match completion_request(&config, &input).await {
        Ok(built) => built,
        Err(error) => {
            post_error(runtime, &call.call, &error.message, error.headers.as_ref())?;
            return Err(gigachat_error(error));
        }
    };
    let url = Url::parse(&built.url).map_err(|source| {
        failure(format!(
            "the GigaChat url {} cannot be read: {source}",
            built.url
        ))
    })?;
    let headers = header_map(&built.headers)?;
    let body =
        serde_json::to_vec(&built.body).map_err(|source| OperationError::Encode { source })?;
    let request = OutboundRequest {
        method: Method::POST,
        url,
        query: Vec::new(),
        headers,
        body: RequestBody::Json(body),
        deadline: deployment.timeout,
    };
    let response = client
        .send_following(request)
        .await
        .map_err(OperationError::from)?;
    if response.response.status().as_u16() >= 400 {
        let UpstreamResponse {
            status,
            headers,
            body,
        } = response
            .buffered(client.limits.body_bytes)
            .await
            .map_err(OperationError::from)?;
        let text = from_utf8(&body).unwrap_or_default();
        post_error(runtime, &call.call, text, Some(&string_headers(&headers)))?;
        return Err(provider_error(status, headers, body));
    }
    if stream {
        return Ok(Upstream::Streaming(response));
    }
    let buffered = response
        .buffered(client.limits.body_bytes)
        .await
        .map_err(OperationError::from)?;
    Ok(Upstream::Buffered(buffered))
}

// GigaChat's post_call fires only on an error, so execute builds the state the arm would have posted with.
fn post_error(
    runtime: &RegionalRuntime,
    call: &CompletionCall,
    message: &str,
    headers: Option<&Headers>,
) -> Result<(), OperationError> {
    let (mut state, env) = call_logging::state(
        &TracingSink,
        &runtime.redactor,
        &call.model,
        &Uuid::new_v4().to_string(),
        Utc::now().fixed_offset(),
    )
    .map_err(|source| failure(format!("the call logging could not start: {source}")))?;
    let mut log = CallLogging {
        state: &mut state,
        env: &env,
    };
    regional_logging::post(
        &mut log,
        &call.messages,
        LogJson::Text(message.to_owned()),
        headers,
    )
    .map_err(dispatch_error)
}

fn header_map(headers: &Headers) -> Result<HeaderMap, OperationError> {
    let mut map = HeaderMap::new();
    for (name, value) in headers {
        let header_name = HeaderName::try_from(name.as_str()).map_err(|source| {
            failure(format!("the header name {name} cannot be sent: {source}"))
        })?;
        let header_value = HeaderValue::try_from(value.as_str()).map_err(|source| {
            OperationError::InvalidHeader {
                name: name.clone(),
                source,
            }
        })?;
        map.insert(header_name, header_value);
    }
    Ok(map)
}

// The provider headers as LiteLLM's log prints them, one text value per name.
fn string_headers(headers: &HeaderMap) -> Headers {
    headers
        .iter()
        .filter_map(|(name, value)| {
            value
                .to_str()
                .ok()
                .map(|text| (name.as_str().to_owned(), text.to_owned()))
        })
        .collect()
}
