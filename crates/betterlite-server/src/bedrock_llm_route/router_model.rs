use axum::http::HeaderMap;
use axum::http::request::Parts;
use axum::response::Response;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::resource_hints::bedrock::STREAMING_ACTIONS;
use betterlite_core::api::request_body::JsonObject;

use super::{BedrockRouteDeps, passthrough_record};
use crate::passthrough_processor::{PassthroughCall, PassthroughProcessor as _};

// What handle_bedrock_passthrough_router_model reads off the request, before the record is built.
pub struct BedrockRouterModelCall<'call> {
    pub model: &'call str,
    pub endpoint: &'call str,
    pub request: Parts,
    pub body: JsonObject,
    pub auth: &'call UserAPIKeyAuth,
}

// handle_bedrock_passthrough_router_model: the record with model first, then the common pass-through call
pub async fn handle_bedrock_router_model<Router, Failure>(
    call: BedrockRouterModelCall<'_>,
    deps: &BedrockRouteDeps<'_, Router, Failure>,
) -> Result<Response, Failure>
where
    Router: Clone + Send + Sync + 'static,
    Failure: Send,
{
    let BedrockRouterModelCall {
        model,
        endpoint,
        request,
        body,
        auth,
    } = call;
    let streaming = STREAMING_ACTIONS
        .iter()
        .any(|action| endpoint.contains(action));
    tracing::debug!(
        "Bedrock router passthrough: model='{model}', endpoint='{endpoint}', streaming={streaming}"
    );
    let passthrough = PassthroughCall {
        record: passthrough_record(Some(model), request.method.as_str(), endpoint, body),
        request,
        response_headers: HeaderMap::new(),
        key: auth.clone(),
        router: deps.router.clone(),
        model: Some(model.to_owned()),
    };
    deps.processor.process_passthrough(passthrough).await
}
