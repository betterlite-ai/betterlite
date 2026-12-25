use std::sync::Arc;

use axum::extract::Request;
use axum::response::Response;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::route_match::canonical::{RequestRouteSource, is_assistants_api_request};
use betterlite_config::sections::passthrough_websocket::Settings;
use betterlite_http::passthrough::join_base_and_endpoint_path;
use betterlite_models::identity::provider_id::ProviderId;
use indexmap::IndexMap;
use secrecy::ExposeSecret as _;
use secrecy::SecretString;
use url::Url;

pub mod helpers;
pub mod ports;
pub mod router;
pub mod socket;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
pub(crate) mod tests;
pub mod websocket;

use self::helpers::{
    INVALID_BASE_URL, MISSING_OPENAI_KEY, endpoint_path, header_map, internal_error,
    openai_base_target_url,
};
use self::ports::{PassThroughRoutePort, RouteCall, RouteParams};
use self::socket::{AllowlistError, ModelAllowlistPort, RouteSocket};
use crate::pass_through_credentials::PassthroughEndpointRouter;

pub const ALL_ACCESS_MODELS: [&str; 3] = ["all-proxy-models", "all-team-models", "*"];

pub const DISABLED_WS_CLOSE_REASON: &str = "OpenAI websocket passthrough is disabled";
pub const DISABLED_WS_MESSAGE: &str = "OpenAI websocket passthrough is disabled on this gateway. A proxy admin can turn it on by setting general_settings.enable_openai_websocket_passthrough to true.";
pub const RESTRICTED_WS_CLOSE_REASON: &str =
    "Keys with model restrictions cannot use OpenAI websocket passthrough";
pub const RESTRICTED_WS_MESSAGE: &str = "Keys with model restrictions cannot use OpenAI websocket passthrough, because this route relays frames to the provider without reading which model they ask for.";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OpenAiWsRefusal {
    pub close_reason: &'static str,
    pub message: &'static str,
}

const DISABLED_REFUSAL: OpenAiWsRefusal = OpenAiWsRefusal {
    close_reason: DISABLED_WS_CLOSE_REASON,
    message: DISABLED_WS_MESSAGE,
};

const RESTRICTED_REFUSAL: OpenAiWsRefusal = OpenAiWsRefusal {
    close_reason: RESTRICTED_WS_CLOSE_REASON,
    message: RESTRICTED_WS_MESSAGE,
};

pub fn join_url_paths(
    base_url: &str,
    path: &str,
    provider: ProviderId,
) -> Result<String, url::ParseError> {
    let joined_path = join_base_and_endpoint_path(base_url, path);
    let mut url = Url::parse(base_url)?;
    url.set_path(&joined_path);
    let mut joined = url.to_string();
    if provider == ProviderId::Openai && !joined.contains("/v1/") {
        joined = joined.replace("api.openai.com/", "api.openai.com/v1/");
    }
    Ok(joined)
}

pub fn append_openai_beta_header(
    headers: &mut IndexMap<String, String>,
    request: &RequestRouteSource<'_>,
) {
    if is_assistants_api_request(request) && !headers.contains_key("OpenAI-Beta") {
        headers.insert("OpenAI-Beta".to_owned(), "assistants=v2".to_owned());
    }
}

#[must_use]
pub fn assemble_openai_headers(
    api_key: Option<&str>,
    request: &RequestRouteSource<'_>,
    extra_headers: Option<&IndexMap<String, String>>,
) -> IndexMap<String, String> {
    let mut headers: IndexMap<String, String> = IndexMap::new();
    if let Some(key) = api_key {
        headers.insert("authorization".to_owned(), format!("Bearer {key}"));
        headers.insert("api-key".to_owned(), key.to_owned());
    }
    if let Some(extra) = extra_headers {
        for (name, value) in extra {
            headers.insert(name.clone(), value.clone());
        }
    }
    append_openai_beta_header(&mut headers, request);
    headers
}

pub struct OpenAiPassThroughArgs<'args> {
    pub endpoint: &'args str,
    pub request: Request,
    pub response: Response,
    pub key: &'args UserAPIKeyAuth,
    pub handler: Arc<dyn PassThroughRoutePort>,
    pub base_target_url: &'args str,
    pub api_key: Option<&'args SecretString>,
    pub provider: ProviderId,
    pub extra_headers: Option<&'args IndexMap<String, String>>,
}

pub async fn openai_pass_through(args: OpenAiPassThroughArgs<'_>) -> Response {
    let path = endpoint_path(args.endpoint);
    let target = match join_url_paths(args.base_target_url, &path, args.provider) {
        Ok(target) => target,
        Err(_error) => return internal_error(INVALID_BASE_URL),
    };
    let streaming = target.contains("stream");
    let source = RequestRouteSource {
        scope: None,
        url_path: args.request.uri().path(),
    };
    let api_key = args.api_key.map(|key| key.expose_secret().to_owned());
    let assembled = assemble_openai_headers(api_key.as_deref(), &source, args.extra_headers);
    let custom_headers = match header_map(&assembled) {
        Ok(headers) => headers,
        Err(error) => return internal_error(&error.to_string()),
    };
    let params = RouteParams {
        endpoint: args.endpoint.to_owned(),
        target,
        custom_headers,
        is_streaming_request: streaming,
        custom_llm_provider: Some(args.provider.to_string()),
    };
    let mut request = args.request;
    args.handler
        .call_route(
            params,
            RouteCall {
                request: &mut request,
                response: args.response,
                key: args.key,
            },
        )
        .await
}

pub struct OpenAiProxyRouteArgs<'args> {
    pub endpoint: &'args str,
    pub request: Request,
    pub response: Response,
    pub key: &'args UserAPIKeyAuth,
    pub handler: Arc<dyn PassThroughRoutePort>,
    pub credentials: &'args PassthroughEndpointRouter,
}

pub async fn openai_proxy_route(args: OpenAiProxyRouteArgs<'_>) -> Response {
    let environment = args.credentials.secrets.environment.lock().await.clone();
    let base_target_url = openai_base_target_url(&environment);
    let api_key = match args.credentials.get_credentials("openai", None).await {
        Ok(Some(api_key)) => api_key,
        Ok(None) => return internal_error(MISSING_OPENAI_KEY),
        Err(error) => return internal_error(&error.to_string()),
    };
    openai_pass_through(OpenAiPassThroughArgs {
        endpoint: args.endpoint,
        request: args.request,
        response: args.response,
        key: args.key,
        handler: args.handler,
        base_target_url: &base_target_url,
        api_key: Some(&api_key),
        provider: ProviderId::Openai,
        extra_headers: None,
    })
    .await
}

pub async fn openai_ws_refusal(
    settings: &Settings,
    key: &UserAPIKeyAuth,
    allowlists: &dyn ModelAllowlistPort,
) -> Result<Option<OpenAiWsRefusal>, AllowlistError> {
    if !settings.enable_websocket_passthrough {
        return Ok(Some(DISABLED_REFUSAL));
    }
    let lists = allowlists.model_allowlists(key).await?;
    let restricted = lists
        .iter()
        .flat_map(|list| list.iter())
        .any(|model| !ALL_ACCESS_MODELS.contains(&model.as_str()));
    Ok(restricted.then_some(RESTRICTED_REFUSAL))
}

#[must_use]
pub fn negotiated_subprotocol(socket: &dyn RouteSocket) -> Option<String> {
    let headers = socket.headers();
    let header = headers.get("sec-websocket-protocol")?.to_str().ok()?;
    header
        .split(',')
        .map(str::trim)
        .find(|piece| !piece.is_empty())
        .map(str::to_owned)
}

pub fn openai_websocket_target(
    base_url: &str,
    endpoint: &str,
    query: &str,
) -> Result<String, url::ParseError> {
    let target = join_url_paths(base_url, &endpoint_path(endpoint), ProviderId::Openai)?;
    let websocket = target.strip_prefix("https://").map_or_else(
        || {
            target
                .strip_prefix("http://")
                .map_or_else(|| target.clone(), |rest| format!("ws://{rest}"))
        },
        |rest| format!("wss://{rest}"),
    );
    if query.is_empty() {
        return Ok(websocket);
    }
    let separator = if websocket.contains('?') { '&' } else { '?' };
    Ok(format!("{websocket}{separator}{query}"))
}
