use axum::body::Body;
use axum::extract::{Path, Request, State};
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;

use super::VgwRouteDeps;
use super::body::route_body;
use super::request::{
    auth_key, body_read_failure, catalog_view, content_type, exception_response, header_pairs,
    is_json_content_type, status_stream,
};
use crate::mcp::oauth_routes::wire::query_parameters;
use crate::passthrough_route_helpers::factory_route::{
    ProviderRouteCall, ProviderRouteDeps, provider_factory_route,
};
use crate::passthrough_route_helpers::metadata::router_request_metadata;
use crate::passthrough_route_helpers::provider_info::KnownProviderConfigs;
use crate::passthrough_route_helpers::relay::relay_upstream_response;
use crate::passthrough_route_helpers::router_model::uses_router_model;
use crate::passthrough_route_helpers::router_relay::{
    RouterPassthrough, RouterPassthroughCall, RouterPassthroughError, RouterPassthroughReply,
};
use crate::passthrough_route_helpers::streaming::is_streaming_body;
use crate::saml_entrypoints::error::internal_error;

pub(super) async fn vllm_proxy_route<P>(
    State(deps): State<VgwRouteDeps<P>>,
    path: Option<Path<String>>,
    mut request: Request,
) -> Response
where
    P: Send + Sync + 'static,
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
    let body_value = JsonValue::Object(body.into_iter().collect());
    let model = body_value.get("model").and_then(JsonValue::as_str);
    let uses_router = uses_router_model(&body_value, catalog_view(deps.catalog.as_ref()));
    let stream = is_streaming_body(&body_value);
    if uses_router && let Some(router) = deps.router.as_deref() {
        return router_model_reply(VllmRouterCall {
            model: model.unwrap_or_default(),
            endpoint: &endpoint,
            request,
            body: &body_value,
            stream,
            auth: &key,
            router,
        })
        .await;
    }
    factory_forward(&deps, request, &key, &endpoint).await
}

struct VllmRouterCall<'call> {
    model: &'call str,
    endpoint: &'call str,
    // owned: a shared reference to the request is not Send, and the router call is its last reader
    request: Request,
    body: &'call JsonValue,
    stream: bool,
    auth: &'call UserAPIKeyAuth,
    router: &'call dyn RouterPassthrough,
}

// the vllm router branch: allm_passthrough_route with json only for a JSON content type, then the reply's own shape
async fn router_model_reply(call: VllmRouterCall<'_>) -> Response {
    let metadata = match router_request_metadata(call.auth) {
        Ok(metadata) => metadata,
        Err(error) => {
            tracing::error!(%error, "the router passthrough metadata could not be built");
            return internal_error();
        }
    };
    let content = content_type(&call.request);
    let passthrough = RouterPassthroughCall {
        model: call.model.to_owned(),
        method: call.request.method().as_str().to_owned(),
        endpoint: call.endpoint.to_owned(),
        request_query_params: query_parameters(call.request.uri().query()),
        request_headers: header_pairs(call.request.headers()),
        json: is_json_content_type(&content).then_some(call.body.clone()),
        stream: call.stream,
        litellm_metadata: metadata,
    };
    match call.router.passthrough_route(passthrough).await {
        Ok(RouterPassthroughReply::Buffered(upstream))
        | Err(RouterPassthroughError::UpstreamStatus(upstream)) => {
            relay_upstream_response(upstream)
        }
        Ok(RouterPassthroughReply::StatusStream {
            status,
            headers,
            stream,
        }) => status_stream(status, &headers, stream),
        Ok(RouterPassthroughReply::ByteStream(_stream)) => {
            tracing::error!("the router answered the vllm branch with a byte stream");
            internal_error()
        }
        Err(RouterPassthroughError::Other(message)) => {
            tracing::error!(%message, "the router passthrough call failed");
            internal_error()
        }
    }
}

async fn factory_forward<P>(
    deps: &VgwRouteDeps<P>,
    mut request: Request,
    auth: &UserAPIKeyAuth,
    endpoint: &str,
) -> Response
where
    P: Send + Sync,
{
    let environment = deps.credentials.secrets.environment.lock().await.clone();
    let providers = KnownProviderConfigs {
        environment: &environment,
    };
    let route_deps = ProviderRouteDeps {
        providers: &providers,
        credentials: deps.credentials.as_ref(),
        routes: deps.routes.as_ref(),
    };
    let call = ProviderRouteCall {
        custom_llm_provider: "vllm",
        endpoint,
        request: &mut request,
        response: Response::new(Body::empty()),
        auth,
    };
    match provider_factory_route(&route_deps, call).await {
        Ok(response) => response,
        Err(exception) => exception_response(&exception),
    }
}
