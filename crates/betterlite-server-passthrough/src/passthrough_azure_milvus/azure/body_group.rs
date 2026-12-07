use axum::extract::Request;
use axum::http::header;
use axum::response::Response;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_azure::passthrough::endpoint::body_model_inference_endpoint;
use betterlite_core::api::request_body::{MediaTypeKind, classify_media_type};

use super::{AzureRelay, relay_azure_router_model};
use crate::passthrough_azure_milvus::{AzureMilvusDeps, body_error_response};

// only a JSON body on a body-model inference endpoint relays through the router
pub(super) async fn relay_azure_body_group(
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
