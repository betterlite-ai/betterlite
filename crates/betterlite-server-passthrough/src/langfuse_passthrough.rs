pub mod basic_auth;
pub mod credentials;
mod error;
pub mod route;
pub mod target;

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use axum::extract::Request;
use axum::http::HeaderMap;
use axum::response::Response;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::loader::EnvironmentLookup;
use betterlite_core::api::request_setup_options::error::RequestSetupOptionsError;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_http::user_url::error::UserUrlError;
use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use indexmap::IndexMap;
use thiserror::Error;

// the proxy key check, user_api_key_auth, called with the Bearer key the Langfuse Basic header carried
#[async_trait]
pub trait KeyAuthPort: Send + Sync {
    async fn authenticate(
        &self,
        bearer_key: &str,
        request: &mut Request,
    ) -> Result<UserAPIKeyAuth, ProxyException>;
}

// _get_dynamic_logging_metadata raises before the route reads a callback var, so the request ends as the unhandled 500
#[derive(Debug, Error)]
pub enum LoggingSettingsError {
    #[error("the authenticated key cannot be read for its logging settings: {0}")]
    Principal(#[source] serde_json::Error),
    #[error(transparent)]
    Setup(#[from] RequestSetupOptionsError),
}

// _get_dynamic_logging_metadata reduced to the callback_vars the route reads
pub trait LoggingSettingsPort: Send + Sync {
    fn callback_vars(
        &self,
        key: &UserAPIKeyAuth,
    ) -> Result<Option<HashMap<String, String>>, LoggingSettingsError>;
}

// litellm.utils.get_secret, whose lookup error must reach the caller instead of reading as None
pub trait SecretPort: Send + Sync {
    fn get_secret(&self, name: &str) -> Result<Option<String>, SecretLookupError>;
}

// validate_url under user_url_validation: the URL to call and its Host header, or B5082's typed refusal
#[async_trait]
pub trait UrlGuardPort: Send + Sync {
    async fn validate_url(&self, url: &str) -> Result<(String, String), UserUrlError>;
}

pub struct LangfuseRelayCall<'call> {
    pub endpoint: &'call str,
    pub target: &'call str,
    pub custom_headers: HeaderMap,
    pub query_params: IndexMap<String, String>,
    pub request: &'call mut Request,
    pub response: Response,
    pub auth: &'call UserAPIKeyAuth,
}

// create_pass_through_route(endpoint=..., target=..., custom_headers=..., query_params=...) and the call on it
#[async_trait]
pub trait LangfuseRelay: Send + Sync {
    async fn relay(&self, call: LangfuseRelayCall<'_>) -> Result<Response, Box<ProxyException>>;
}

// the route's outside dependencies, handed in by the app that mounts langfuse_router
pub struct LangfuseDeps {
    pub relay: Arc<dyn LangfuseRelay>,
    pub user_url_validation: bool,
    pub environment: Arc<dyn EnvironmentLookup>,
    pub key_auth: Arc<dyn KeyAuthPort>,
    pub logging_settings: Arc<dyn LoggingSettingsPort>,
    pub secrets: Arc<dyn SecretPort>,
    pub url_guard: Arc<dyn UrlGuardPort>,
}
