use async_trait::async_trait;
use axum::extract::Request;
use axum::http::HeaderMap;
use axum::response::Response;
use betterlite_auth::dev_auth_mode::AuthModeFlags;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_models::model_registration::JsonObject;
use indexmap::IndexMap;
use secrecy::SecretString;

use crate::passthrough_openai_routes::ports::RouteCall;

// create_pass_through_route's arguments for the Gemini route, which alone passes query_params
pub struct QueryRouteParams {
    pub endpoint: String,
    pub target: String,
    pub custom_headers: HeaderMap,
    pub is_streaming_request: bool,
    pub custom_llm_provider: Option<String>,
    pub query_params: Option<IndexMap<String, String>>,
}

#[async_trait]
pub trait QueryRoutePort: Send + Sync {
    async fn call_route(&self, params: QueryRouteParams, call: RouteCall<'_>) -> Response;
}

// user_api_key_auth(request=request, api_key=...): the key is the explicit one the Gemini route builds
#[async_trait]
pub trait KeyAuthPort: Send + Sync {
    async fn authenticate(
        &self,
        api_key: &SecretString,
        request: &mut Request,
    ) -> Result<UserAPIKeyAuth, Response>;
}

// B3618's provider_target_url failures, carrying the setting that could not be read
#[derive(Debug, thiserror::Error)]
pub enum TargetUrlError {
    #[error("the provider api base {base} is not a valid URL")]
    InvalidBase { base: String },
    #[error("the provider endpoint {endpoint} is not a valid URL")]
    InvalidEndpoint { endpoint: String },
}

// provider_target_url(base, endpoint): B3618 owns the path join behind this seam
pub trait ProviderTargetUrl: Send + Sync {
    fn target_url(&self, base: &str, endpoint: &str) -> Result<String, TargetUrlError>;
}

// request_is_streaming(request): a failed body read keeps B3618's own answer
#[async_trait]
pub trait RequestStreaming: Send + Sync {
    async fn is_streaming(&self, request: &mut Request) -> Result<bool, Response>;
}

// B3603's FilterSettings, owned here because the route holds the values for the server's lifetime
#[derive(Clone, Default)]
pub struct CallerHeaderSettings {
    pub master_key: Option<SecretString>,
    pub auth_mode: AuthModeFlags,
    pub custom_auth_configured: bool,
    pub litellm_key_header_name: Option<String>,
    pub endpoint_headers: Vec<JsonObject>,
}
