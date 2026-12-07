use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Path, Request, State};
use axum::http::HeaderMap;
use axum::response::Response;
use betterlite_anthropic::credentials::{ANTHROPIC_VERSION, AnthropicSettings, get_auth_header};
use betterlite_auth::passthrough::caller_headers::caller_filter::FilterSettings;
use betterlite_auth::passthrough::caller_headers::upstream::anthropic_upstream_headers;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::loader::EnvironmentLookup;
use betterlite_models::model_registration::JsonObject;
use indexmap::IndexMap;
use secrecy::{ExposeSecret as _, SecretString};

use super::helpers::{
    DEFAULT_ANTHROPIC_BASE, RouteResult, detail_response, provider_target, secret_header_map,
};
use super::router::CommonRoutesDeps;
use crate::passthrough_openai_routes::helpers::{MISSING_AUTHENTICATION, internal_error};
use crate::passthrough_openai_routes::ports::{RouteCall, RouteParams};

// anthropic_proxy_route: the caller's own upstream credential survives only when the proxy has none
pub(super) async fn anthropic_route(
    State(deps): State<Arc<CommonRoutesDeps>>,
    Path(endpoint): Path<String>,
    mut request: Request,
) -> Response {
    let Some(key) = request.extensions().get::<UserAPIKeyAuth>().cloned() else {
        return internal_error(MISSING_AUTHENTICATION);
    };
    let base = anthropic_base(deps.credentials.environment.as_ref());
    let target = match provider_target(&deps, &base, &endpoint) {
        Ok(target) => target,
        Err(response) => return *response,
    };
    let api_key = deps
        .credentials
        .get_credentials("anthropic", None)
        .filter(|secret| !secret.expose_secret().is_empty());
    let streaming = match deps.streaming.is_streaming(&mut request).await {
        Ok(streaming) => streaming,
        Err(response) => return response,
    };
    let headers = match upstream_headers(&deps, &request, &key, api_key.as_ref(), &base) {
        Ok(headers) => headers,
        Err(response) => return *response,
    };
    deps.handler
        .call_route(
            RouteParams {
                endpoint,
                target,
                custom_headers: headers,
                is_streaming_request: streaming,
                custom_llm_provider: None,
            },
            RouteCall {
                request: &mut request,
                response: Response::new(Body::empty()),
                key: &key,
            },
        )
        .await
}

// ANTHROPIC_API_BASE, then ANTHROPIC_BASE_URL, then the default; an empty value counts as unset
fn anthropic_base(environment: &dyn EnvironmentLookup) -> String {
    environment
        .lookup("ANTHROPIC_API_BASE")
        .filter(|value| !value.is_empty())
        .or_else(|| {
            environment
                .lookup("ANTHROPIC_BASE_URL")
                .filter(|value| !value.is_empty())
        })
        .unwrap_or_else(|| DEFAULT_ANTHROPIC_BASE.to_owned())
}

// get_auth_header's proxy header, then the caller merge that refuses a request with no credential
fn upstream_headers(
    deps: &CommonRoutesDeps,
    request: &Request,
    key: &UserAPIKeyAuth,
    api_key: Option<&SecretString>,
    base: &str,
) -> RouteResult<HeaderMap> {
    let environment = deps.credentials.environment.as_ref();
    let settings = AnthropicSettings {
        api_key: environment
            .lookup("ANTHROPIC_API_KEY")
            .map(SecretString::from),
        auth_token: environment
            .lookup("ANTHROPIC_AUTH_TOKEN")
            .map(SecretString::from),
        api_base: base.to_owned(),
        use_bearer_for_custom_base: false,
        anthropic_version: ANTHROPIC_VERSION.to_owned(),
    };
    let proxy_header = get_auth_header(api_key, None, false, &settings).map(|header| {
        let mut headers = IndexMap::new();
        headers.insert(header.name.to_owned(), header.value);
        headers
    });
    let endpoint_headers: Vec<&JsonObject> = deps.caller_headers.endpoint_headers.iter().collect();
    let filters = FilterSettings {
        master_key: deps.caller_headers.master_key.as_ref(),
        auth_mode: deps.caller_headers.auth_mode,
        custom_auth_configured: deps.caller_headers.custom_auth_configured,
        litellm_key_header_name: deps.caller_headers.litellm_key_header_name.as_deref(),
        endpoint_headers: &endpoint_headers,
    };
    let upstream =
        match anthropic_upstream_headers(request.headers(), key, proxy_header.as_ref(), &filters) {
            Ok(headers) => headers,
            Err(error) => {
                return Err(Box::new(detail_response(
                    error.status(),
                    &error.to_string(),
                )));
            }
        };
    secret_header_map(&upstream).map_err(|error| Box::new(internal_error(&error.to_string())))
}
