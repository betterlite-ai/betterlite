use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Path, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_http::gigachat_tokens::request::GigachatTokenRequest;
use betterlite_http::gigachat_tokens::tokens::GigachatTokens;
use betterlite_openai::gigachat_utils::{API_BASE_VARIABLE, environment_base, get_api_base};
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use secrecy::ExposeSecret as _;

use super::VgwRouteDeps;
use super::body::route_body;
use super::gigachat_router::{GigaRouterCall, gigachat_router_model};
use super::request::{
    RouteFailure, auth_key, body_read_failure, catalog_view, error_detail, exception_response,
};
use crate::passthrough_processor::PassthroughProcessor;
use crate::passthrough_route_factory::{EndpointCall, PassThroughRouteParams};
use crate::passthrough_route_helpers::router_model::uses_router_model;
use crate::passthrough_route_helpers::router_relay::RouterPassthrough;
use crate::passthrough_route_helpers::streaming::request_is_streaming;
use crate::passthrough_route_helpers::target_url::provider_target_url;

pub(super) async fn gigachat_proxy_route<P>(
    State(deps): State<VgwRouteDeps<P>>,
    path: Option<Path<String>>,
    mut request: Request,
) -> Response
where
    P: PassthroughProcessor<UserAPIKeyAuth, Arc<dyn RouterPassthrough>> + Send + Sync + 'static,
    P::Error: IntoResponse,
{
    let endpoint = path.map_or_else(String::new, |Path(value)| value);
    let key = match auth_key(&request) {
        Ok(key) => key,
        Err(failure) => return failure.into_response(),
    };
    let body = match route_body(&mut request).await {
        Ok(body) => body,
        Err(error) => return body_read_failure(error),
    };
    let body_value = JsonValue::Object(body.clone().into_iter().collect());
    let raw_model = body_value.get("model").and_then(JsonValue::as_str);
    let known_model = raw_model.filter(|model| !model.is_empty());
    let uses_router = known_model.is_some()
        && uses_router_model(&body_value, catalog_view(deps.catalog.as_ref()));
    if uses_router
        && deps.router.is_some()
        && let Some(model) = known_model
    {
        let call = GigaRouterCall {
            model,
            endpoint: &endpoint,
            request: &mut request,
            body: &body,
        };
        return gigachat_router_model(&deps, call, &key, Response::new(Body::empty())).await;
    }
    // the 400 check looks at the endpoint text, so a path that merely contains completions still asks for a model
    if known_model.is_none()
        && (endpoint.contains("completions") || endpoint.contains("embeddings"))
    {
        return error_detail(StatusCode::BAD_REQUEST, "Model is required in request body");
    }
    direct_forward(&deps, &mut request, &key, &endpoint, raw_model).await
}

async fn direct_forward<P>(
    deps: &VgwRouteDeps<P>,
    request: &mut Request,
    auth: &UserAPIKeyAuth,
    endpoint: &str,
    model: Option<&str>,
) -> Response
where
    P: Send + Sync,
{
    tracing::debug!(
        "Gigachat passthrough: Using direct Gigachat model '{}' for endpoint '{}'",
        model.unwrap_or("None"),
        endpoint
    );
    let target = match direct_target(&deps.credentials.secrets, endpoint).await {
        Ok(target) => target,
        Err(failure) => return failure.into_response(),
    };
    let custom_headers = match bearer_headers(deps.tokens.as_ref()).await {
        Ok(headers) => headers,
        Err(failure) => return failure.into_response(),
    };
    let streaming = match request_is_streaming(request).await {
        Ok(streaming) => streaming,
        Err(error) => return body_read_failure(error),
    };
    let params = route_params(endpoint, target, custom_headers, streaming);
    match deps
        .routes
        .call_route(
            params,
            EndpointCall {
                request,
                response: Response::new(Body::empty()),
                auth,
                subpath: None,
            },
        )
        .await
    {
        Ok(response) => response,
        Err(exception) => exception_response(&exception),
    }
}

// get_api_base(None) joined to the endpoint: GIGACHAT_API_BASE through the live reader on every request, then the GigaChat API
async fn direct_target(secrets: &LiveSecrets, endpoint: &str) -> Result<String, RouteFailure> {
    let api_base = environment_base(secrets, None).await.map_err(|_source| {
        tracing::error!("the GigaChat route could not read {API_BASE_VARIABLE}");
        RouteFailure::Internal
    })?;
    let base = get_api_base(None, api_base.as_deref());
    provider_target_url(&base, endpoint).map_err(|error| {
        tracing::error!(%error, "the GigaChat api base could not be joined to the endpoint");
        RouteFailure::Internal
    })
}

// the token is fetched on every request, before the streaming flag is read
async fn bearer_headers(tokens: &dyn GigachatTokens) -> Result<HeaderMap, RouteFailure> {
    let token = match tokens.access_token(&GigachatTokenRequest::default()).await {
        Ok(token) => token,
        Err(error) => {
            return Err(RouteFailure::Detail {
                status: StatusCode::INTERNAL_SERVER_ERROR,
                message: error.to_string(),
            });
        }
    };
    let Ok(mut value) = HeaderValue::try_from(format!("Bearer {}", token.expose_secret())) else {
        tracing::error!("the GigaChat bearer token is not a valid header value");
        return Err(RouteFailure::Internal);
    };
    value.set_sensitive(true);
    let mut headers = HeaderMap::new();
    headers.insert(header::AUTHORIZATION, value);
    Ok(headers)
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
