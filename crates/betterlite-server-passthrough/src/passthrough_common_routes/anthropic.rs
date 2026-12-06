use std::sync::Arc;

use axum::extract::{Path, Request, State};
use axum::response::Response;
use betterlite_anthropic::credentials::{ANTHROPIC_VERSION, AnthropicSettings, get_auth_header};
use betterlite_auth::passthrough::caller_headers::caller_filter::FilterSettings;
use betterlite_auth::passthrough::caller_headers::upstream::anthropic_upstream_headers;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_models::model_registration::JsonObject;
use indexmap::IndexMap;
use secrecy::{ExposeSecret as _, SecretString};

use super::helpers::{DEFAULT_ANTHROPIC_BASE, detail_response, provider_target, secret_header_map};
use super::router::{CommonRoutesDeps, call_route, route_params};
use crate::passthrough_openai_routes::helpers::{MISSING_AUTHENTICATION, internal_error};

// anthropic_proxy_route: the caller's own upstream credential survives only when the proxy has none
pub(super) async fn anthropic_route(
    State(deps): State<Arc<CommonRoutesDeps>>,
    Path(endpoint): Path<String>,
    mut request: Request,
) -> Response {
    let Some(key) = request.extensions().get::<UserAPIKeyAuth>().cloned() else {
        return internal_error(MISSING_AUTHENTICATION);
    };
    let environment = deps.credentials.environment.as_ref();
    let base = environment
        .lookup("ANTHROPIC_API_BASE")
        .filter(|value| !value.is_empty())
        .or_else(|| {
            environment
                .lookup("ANTHROPIC_BASE_URL")
                .filter(|value| !value.is_empty())
        })
        .unwrap_or_else(|| DEFAULT_ANTHROPIC_BASE.to_owned());
    let target = match provider_target(&deps, &base, &endpoint) {
        Ok(target) => target,
        Err(response) => return response,
    };
    let api_key = deps
        .credentials
        .get_credentials("anthropic", None)
        .filter(|secret| !secret.expose_secret().is_empty());
    let streaming = match deps.streaming.is_streaming(&mut request).await {
        Ok(streaming) => streaming,
        Err(response) => return response,
    };
    let settings = AnthropicSettings {
        api_key: environment
            .lookup("ANTHROPIC_API_KEY")
            .map(SecretString::from),
        auth_token: environment
            .lookup("ANTHROPIC_AUTH_TOKEN")
            .map(SecretString::from),
        api_base: base,
        use_bearer_for_custom_base: false,
        anthropic_version: ANTHROPIC_VERSION.to_owned(),
    };
    let proxy_header = get_auth_header(api_key.as_ref(), None, false, &settings).map(|header| {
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
    let upstream = match anthropic_upstream_headers(
        request.headers(),
        &key,
        proxy_header.as_ref(),
        &filters,
    ) {
        Ok(headers) => headers,
        Err(error) => return detail_response(error.status(), &error.to_string()),
    };
    let headers = match secret_header_map(&upstream) {
        Ok(headers) => headers,
        Err(error) => return internal_error(&error.to_string()),
    };
    let params = route_params(endpoint, target, headers, streaming, None);
    call_route(deps.handler.as_ref(), params, request, &key).await
}
