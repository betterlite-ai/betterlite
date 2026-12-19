use async_trait::async_trait;
use axum::extract::Request;
use axum::http::HeaderMap;
use axum::response::Response;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;

pub struct RouteParams {
    pub endpoint: String,
    pub target: String,
    pub custom_headers: HeaderMap,
    pub is_streaming_request: bool,
    pub custom_llm_provider: Option<String>,
}

pub struct RouteCall<'call> {
    pub request: &'call mut Request,
    pub response: Response,
    pub key: &'call UserAPIKeyAuth,
}

#[async_trait]
pub trait PassThroughRoutePort: Send + Sync {
    async fn call_route(&self, params: RouteParams, call: RouteCall<'_>) -> Response;
}
