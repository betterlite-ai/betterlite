use axum::extract::Request;
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::responses_input_content::is_truthy;
use betterlite_openai::compatible_wire::header_map;

use super::body::{BodyReadError, read_form_body, request_json_body};
use super::provider_info::{ProviderInfo, ProviderInfoLookup};
use super::routes::PassThroughRoutes;
use super::streaming::{content_type, form_body_value};
use super::target_url::provider_target_url;
use crate::error_body::json_error;
use crate::guardrails::callback_caps::errors::ProxyException;
use crate::mcp::oauth_routes::body_failure;
use crate::pass_through_credentials::PassthroughEndpointRouter;
use crate::passthrough_route_factory::{EndpointCall, PassThroughRouteParams};
use crate::saml_entrypoints::error::internal_error;
use crate::sso_login_entry::response::detail;

pub struct ProviderRouteDeps<'deps> {
    pub providers: &'deps dyn ProviderInfoLookup,
    pub credentials: &'deps PassthroughEndpointRouter,
    pub routes: &'deps dyn PassThroughRoutes,
}

pub struct ProviderRouteCall<'call> {
    pub custom_llm_provider: &'call str,
    pub endpoint: &'call str,
    pub request: &'call mut Request,
    pub response: Response,
    pub auth: &'call UserAPIKeyAuth,
}

// llm_passthrough_factory_proxy_route: provider config, target, key, headers, stream flag, then B3615's endpoint
pub async fn provider_factory_route(
    deps: ProviderRouteDeps<'_>,
    mut call: ProviderRouteCall<'_>,
) -> Result<Response, ProxyException> {
    let provider = call.custom_llm_provider;
    let prepared = match prepare_route(&deps, provider, call.endpoint) {
        Ok(prepared) => prepared,
        Err(response) => return Ok(response),
    };
    let streaming = match request_streams(&mut *call.request).await {
        Ok(streaming) => streaming,
        Err(response) => return Ok(response),
    };
    let params = route_params(
        call.endpoint,
        prepared.target,
        prepared.custom_headers,
        streaming,
    );
    deps.routes
        .call_route(
            params,
            EndpointCall {
                request: call.request,
                response: call.response,
                auth: call.auth,
                subpath: None,
            },
        )
        .await
}

// the provider's target and headers, resolved in the factory's order before the body decides the stream flag
struct PreparedRoute {
    target: String,
    custom_headers: HeaderMap,
}

fn prepare_route(
    deps: &ProviderRouteDeps<'_>,
    provider: &str,
    endpoint: &str,
) -> Result<PreparedRoute, Response> {
    let info = lookup_provider(deps.providers, provider)?;
    let target = provider_target(&info, endpoint, provider)?;
    let provider_api_key = deps.credentials.get_credentials(provider, None);
    match header_map(&info.validate_environment(provider_api_key.as_ref())) {
        Ok(custom_headers) => Ok(PreparedRoute {
            target,
            custom_headers,
        }),
        Err(error) => {
            tracing::error!(%error, "the provider headers are not valid HTTP headers");
            Err(internal_error())
        }
    }
}

// ProviderConfigManager.get_provider_model_info(model=None): a provider without a config answers 404, an unknown name 500
fn lookup_provider<'providers>(
    providers: &'providers dyn ProviderInfoLookup,
    provider: &str,
) -> Result<Box<dyn ProviderInfo + 'providers>, Response> {
    match providers.provider_info(provider) {
        Ok(Some(info)) => Ok(info),
        Ok(None) => Err(detail(
            StatusCode::NOT_FOUND,
            &format!("Provider {provider} not found"),
        )),
        Err(error) => {
            tracing::error!(%error, "the pass-through provider is not a known provider");
            Err(internal_error())
        }
    }
}

// BaseLLMModelInfo.get_api_base(None), then the join the factory makes of it and the endpoint
fn provider_target(
    info: &dyn ProviderInfo,
    endpoint: &str,
    provider: &str,
) -> Result<String, Response> {
    let Some(base_target_url) = info.get_api_base() else {
        return Err(detail(
            StatusCode::NOT_FOUND,
            &format!("Provider {provider} api base not found"),
        ));
    };
    match provider_target_url(&base_target_url, endpoint) {
        Ok(target) => Ok(target),
        Err(error) => {
            tracing::error!(%error, "the provider api base could not be joined to the endpoint");
            Err(internal_error())
        }
    }
}

// the POST body decides the flag with a plain truthiness test; every other method leaves the body unread
async fn request_streams(request: &mut Request) -> Result<bool, Response> {
    if request.method().as_str() != "POST" {
        return Ok(false);
    }
    if content_type(request).contains("multipart/form-data") {
        let fields = match read_form_body(request).await {
            Ok(fields) => fields,
            Err(error) => return Err(read_failure(error)),
        };
        return Ok(is_truthy(form_body_value(&fields).get("stream")));
    }
    let body = match request_json_body(request).await {
        Ok(body) => body,
        Err(error) => return Err(read_failure(error)),
    };
    Ok(is_truthy(body.get("stream")))
}

fn read_failure(error: BodyReadError) -> Response {
    match error {
        BodyReadError::Json(source) => body_failure(&source),
        BodyReadError::Form(source) => detail(
            StatusCode::BAD_REQUEST,
            &format!("Invalid form payload: {source}"),
        ),
        BodyReadError::Unreadable(message) => json_error(
            StatusCode::BAD_REQUEST,
            &message,
            "invalid_request_error",
            "400",
        ),
    }
}

fn route_params(
    endpoint: &str,
    target: String,
    custom_headers: HeaderMap,
    streaming: bool,
) -> PassThroughRouteParams {
    PassThroughRouteParams {
        endpoint: endpoint.to_owned(),
        target,
        custom_headers,
        forward_headers: None,
        merge_query_params: None,
        include_subpath: None,
        cost_per_request: None,
        custom_llm_provider: None,
        is_streaming_request: Some(streaming),
        query_params: None,
        default_query_params: None,
        guardrails: None,
        config_file_path: None,
        timeout: None,
    }
}
