use std::sync::Arc;

use async_trait::async_trait;
use axum::Json;
use axum::Router;
use axum::body::Body;
use axum::extract::{Path, Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use axum::routing::get;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::resource_hints::nvidia::{DeploymentHint, model_group_in_path};
use betterlite_config::sections::assistant_keepalive::PingSetting;
use betterlite_core::api::request_body::JsonObject;
use betterlite_server_base::first_byte_sse::{ProducedResponse, open_sse_before_first_byte};
use betterlite_server_base::sse_error_frames::SseFailure;
use serde::Serialize;

use crate::passthrough_openai_routes::helpers::{MISSING_AUTHENTICATION, internal_error};

const MEDIA_TYPE: &str = "text/event-stream";
const REJECTION: &str = "no NVIDIA NIM model group in the path; call /nvidia_nim/{model_group}/v1/infer with a model group from your `model_list` whose deployments all use `nvidia_nim/` models";

#[derive(Clone, Debug)]
pub struct NvidiaDeployment {
    pub model_name: String,
    pub custom_llm_provider: Option<String>,
    pub model: Option<String>,
}

pub trait ModelListPort: Send + Sync {
    fn model_list(&self) -> Vec<NvidiaDeployment>;
}

#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct RequestBodyError {
    pub message: String,
}

#[async_trait]
pub trait RequestBodyPort: Send + Sync {
    async fn request_body(&self, request: &mut Request) -> Result<JsonObject, RequestBodyError>;
}

pub struct NvidiaRelayCall {
    pub model_group: String,
    pub endpoint: String,
    pub request: Request,
    pub body: JsonObject,
    pub streaming: bool,
    pub key: UserAPIKeyAuth,
}

#[async_trait]
pub trait NvidiaRelayPort: Send + Sync {
    fn is_streaming(&self, body: &JsonObject) -> bool;
    async fn relay(&self, call: NvidiaRelayCall) -> Response;
}

pub struct NvidiaRouteDeps {
    pub router: Option<Arc<dyn ModelListPort>>,
    pub body: Arc<dyn RequestBodyPort>,
    pub relay: Arc<dyn NvidiaRelayPort>,
    pub ping_interval_seconds: Option<PingSetting>,
}

pub fn nvidia_nim_router(deps: Arc<NvidiaRouteDeps>) -> Router {
    Router::new()
        .route(
            "/nvidia_nim/{*endpoint}",
            get(proxy).post(proxy).put(proxy).delete(proxy).patch(proxy),
        )
        .with_state(deps)
}

async fn proxy(
    State(deps): State<Arc<NvidiaRouteDeps>>,
    Path(endpoint): Path<String>,
    request: Request,
) -> Response {
    let Some(key) = request.extensions().get::<UserAPIKeyAuth>().cloned() else {
        return internal_error(MISSING_AUTHENTICATION);
    };
    nvidia_nim_proxy_route(&endpoint, request, &key, &deps).await
}

pub async fn nvidia_nim_proxy_route(
    endpoint: &str,
    mut request: Request,
    key: &UserAPIKeyAuth,
    deps: &NvidiaRouteDeps,
) -> Response {
    let body = match deps.body.request_body(&mut request).await {
        Ok(body) => body,
        Err(error) => return internal_error(&error.to_string()),
    };
    relay_nvidia_nim_request(deps, endpoint, request, &body, key).await
}

pub async fn relay_nvidia_nim_request(
    deps: &NvidiaRouteDeps,
    endpoint: &str,
    request: Request,
    body: &JsonObject,
    key: &UserAPIKeyAuth,
) -> Response {
    let Some(model_group) = model_group(deps.router.as_deref(), endpoint) else {
        return rejection();
    };
    let streaming = deps.relay.is_streaming(body);
    let ping_interval = if streaming {
        deps.ping_interval_seconds.clone()
    } else {
        None
    };
    let relay = Arc::clone(&deps.relay);
    let call = NvidiaRelayCall {
        model_group,
        endpoint: endpoint.to_owned(),
        request,
        body: body.clone(),
        streaming,
        key: key.clone(),
    };
    let produce = async move {
        let response = relay.relay(call).await;
        Ok::<ProducedResponse, SseFailure>(ProducedResponse::Plain(response))
    };
    open_sse_before_first_byte(produce, ping_interval, MEDIA_TYPE, None)
        .await
        .unwrap_or_else(|_failure| internal_error("the SSE relay could not be opened"))
}

fn model_group(router: Option<&dyn ModelListPort>, endpoint: &str) -> Option<String> {
    let deployments = router?.model_list();
    let hints: Vec<DeploymentHint<'_>> = deployments
        .iter()
        .map(|deployment| DeploymentHint {
            model_name: &deployment.model_name,
            custom_llm_provider: deployment.custom_llm_provider.as_deref(),
            model: deployment.model.as_deref(),
        })
        .collect();
    model_group_in_path(endpoint, &hints)
}

#[derive(Serialize)]
struct RejectionBody {
    detail: RejectionDetail,
}

#[derive(Serialize)]
struct RejectionDetail {
    error: &'static str,
}

fn rejection() -> Response {
    let body = RejectionBody {
        detail: RejectionDetail { error: REJECTION },
    };
    (StatusCode::BAD_REQUEST, Json(body)).into_response()
}

#[cfg(test)]
mod tests;
