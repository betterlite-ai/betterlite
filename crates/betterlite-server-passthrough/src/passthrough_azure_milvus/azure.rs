use axum::Json;
use axum::extract::Request;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_azure::passthrough::endpoint::{
    body_model_inference_endpoint, foreign_azure_deployment,
};
use betterlite_core::api::request_body::{JsonObject, MediaTypeKind, classify_media_type};
use serde::Serialize;

use super::{
    AzureMilvusDeps, AzureRelayCall, AzureRouterPort, VectorRegistryPort, access_response,
    body_error_response,
};

mod fallthrough;
mod managed;

enum AzurePartKind {
    RouterModel,
    Index,
}

struct AzurePart<'endpoint> {
    name: &'endpoint str,
    kind: AzurePartKind,
}

struct AzureRouterPart<'call> {
    deps: &'call AzureMilvusDeps,
    router: &'call dyn AzureRouterPort,
    name: &'call str,
    endpoint: &'call str,
    request: Request,
    key: &'call UserAPIKeyAuth,
}

pub(super) struct AzureIndexPart<'call> {
    pub(super) deps: &'call AzureMilvusDeps,
    pub(super) name: &'call str,
    pub(super) endpoint: &'call str,
    pub(super) request: Request,
    pub(super) response: Response,
    pub(super) key: &'call UserAPIKeyAuth,
}

struct AzureRelay<'call> {
    deps: &'call AzureMilvusDeps,
    router: &'call dyn AzureRouterPort,
    model: &'call str,
    endpoint: &'call str,
    request: Request,
    body: &'call JsonObject,
    streaming: bool,
    key: &'call UserAPIKeyAuth,
}

struct AzurePartRoute<'call> {
    deps: &'call AzureMilvusDeps,
    router: &'call dyn AzureRouterPort,
    part: AzurePart<'call>,
    endpoint: &'call str,
    request: Request,
    response: Response,
    key: &'call UserAPIKeyAuth,
}

pub async fn azure_proxy_route(
    endpoint: &str,
    incoming: Request,
    unanswered: Response,
    key: &UserAPIKeyAuth,
    deps: &AzureMilvusDeps,
) -> Response {
    if let Some(refusal) = index_create_refusal(incoming.method().as_str(), endpoint, key, deps) {
        return refusal;
    }
    if let Some(router) = deps.router.as_deref()
        && let Some(part) = find_azure_part(router, deps.registry.as_ref(), endpoint)
    {
        return azure_part_route(AzurePartRoute {
            deps,
            router,
            part,
            endpoint,
            request: incoming,
            response: unanswered,
            key,
        })
        .await;
    }
    azure_continue(endpoint, incoming, unanswered, key, deps).await
}

fn index_create_refusal(
    method: &str,
    endpoint: &str,
    key: &UserAPIKeyAuth,
    deps: &AzureMilvusDeps,
) -> Option<Response> {
    if !is_azure_index_create(method, endpoint) {
        return None;
    }
    let Err(error) = deps.access.assert_admin_for_index_create(key) else {
        return None;
    };
    Some(access_response(&error))
}

async fn azure_part_route(route: AzurePartRoute<'_>) -> Response {
    match route.part.kind {
        AzurePartKind::RouterModel => {
            azure_router_part(AzureRouterPart {
                deps: route.deps,
                router: route.router,
                name: route.part.name,
                endpoint: route.endpoint,
                request: route.request,
                key: route.key,
            })
            .await
        }
        AzurePartKind::Index => {
            managed::azure_index_part(AzureIndexPart {
                deps: route.deps,
                name: route.part.name,
                endpoint: route.endpoint,
                request: route.request,
                response: route.response,
                key: route.key,
            })
            .await
        }
    }
}

async fn azure_continue(
    endpoint: &str,
    request: Request,
    response: Response,
    key: &UserAPIKeyAuth,
    deps: &AzureMilvusDeps,
) -> Response {
    match relay_azure_body_group(deps, endpoint, request, key).await {
        Ok(relayed) => relayed,
        Err(handback) => {
            fallthrough::azure_fallthrough(endpoint, *handback, response, key, deps).await
        }
    }
}

#[must_use]
pub fn is_azure_index_create(method: &str, endpoint: &str) -> bool {
    if method != "POST" {
        return false;
    }
    let path = endpoint
        .split('?')
        .next()
        .unwrap_or(endpoint)
        .trim_matches('/');
    path == "indexes" || path.ends_with("/indexes")
}

#[must_use]
pub fn azure_index_from_endpoint(endpoint: &str) -> Option<&str> {
    let path = endpoint
        .split('?')
        .next()
        .unwrap_or(endpoint)
        .trim_matches('/');
    let mut segments = path.split('/');
    while let Some(segment) = segments.next() {
        if segment == "indexes" {
            return segments.next().filter(|next| !next.is_empty());
        }
    }
    None
}

fn find_azure_part<'endpoint>(
    router: &dyn AzureRouterPort,
    registry: &dyn VectorRegistryPort,
    endpoint: &'endpoint str,
) -> Option<AzurePart<'endpoint>> {
    let parts: Vec<&str> = endpoint.split('/').collect();
    if parts.len() <= 1 {
        return None;
    }
    let index = azure_index_from_endpoint(endpoint);
    for part in &parts {
        if router.uses_router_model(part) {
            return Some(AzurePart {
                name: *part,
                kind: AzurePartKind::RouterModel,
            });
        }
        if index == Some(*part) && registry.has_index_registry() && registry.is_index(*part) {
            return Some(AzurePart {
                name: *part,
                kind: AzurePartKind::Index,
            });
        }
    }
    None
}

async fn azure_router_part(call: AzureRouterPart<'_>) -> Response {
    let mut request = call.request;
    let body = match call.deps.body.request_body(&mut request).await {
        Ok(body) => body,
        Err(error) => return body_error_response(&error),
    };
    let streaming = call.router.is_streaming(&body);
    relay_azure_router_model(AzureRelay {
        deps: call.deps,
        router: call.router,
        model: call.name,
        endpoint: call.endpoint,
        request,
        body: &body,
        streaming,
        key: call.key,
    })
    .await
}

async fn relay_azure_router_model(relay: AzureRelay<'_>) -> Response {
    let router = relay.router;
    let model = relay.model;
    let served = || router.models_served_by_group(model);
    if let Some(deployment) = foreign_azure_deployment(relay.endpoint, model, served) {
        return foreign_deployment(&deployment, model);
    }
    let ping_interval_seconds = if relay.streaming {
        relay.deps.ping_interval_seconds.clone()
    } else {
        None
    };
    router
        .relay(AzureRelayCall {
            model: model.to_owned(),
            endpoint: relay.endpoint.to_owned(),
            request: relay.request,
            body: relay.body.clone(),
            streaming: relay.streaming,
            ping_interval_seconds,
            key: relay.key.clone(),
        })
        .await
}

#[derive(Serialize)]
struct ForeignBody {
    detail: ForeignDetail,
}

#[derive(Serialize)]
struct ForeignDetail {
    error: String,
}

fn foreign_deployment(deployment: &str, model: &str) -> Response {
    let error = format!(
        "deployment '{deployment}' in the path is not served by model group '{model}'; put the model group name in the deployments segment"
    );
    let body = ForeignBody {
        detail: ForeignDetail { error },
    };
    (StatusCode::BAD_REQUEST, Json(body)).into_response()
}

async fn relay_azure_body_group(
    deps: &AzureMilvusDeps,
    endpoint: &str,
    mut request: Request,
    key: &UserAPIKeyAuth,
) -> Result<Response, Box<Request>> {
    let Some(router) = deps.router.as_deref() else {
        return Err(Box::new(request));
    };
    if !body_model_inference_endpoint(endpoint) {
        return Err(Box::new(request));
    }
    if classify_media_type(request_content_type(&request)) != MediaTypeKind::Json {
        return Err(Box::new(request));
    }
    let body = match deps.body.request_body(&mut request).await {
        Ok(body) => body,
        Err(error) => return Ok(body_error_response(&error)),
    };
    let Some(model) = body.get("model").and_then(|value| value.as_str()) else {
        return Err(Box::new(request));
    };
    if !router.uses_router_model(model) {
        return Err(Box::new(request));
    }
    let streaming = router.is_streaming(&body);
    let relayed = relay_azure_router_model(AzureRelay {
        deps,
        router,
        model,
        endpoint,
        request,
        body: &body,
        streaming,
        key,
    })
    .await;
    Ok(relayed)
}

fn request_content_type(request: &Request) -> &str {
    request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
}
