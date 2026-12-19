use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use axum::http::{HeaderMap, Method, Uri};
use axum::response::Response;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::assistant_keepalive::PingSetting;
use betterlite_config::sections::settings::JsonValue;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_openai::openai_base_config::Object as JsonMap;
use futures_util::future::BoxFuture;

use crate::first_byte_sse::ProducedResponse;
use crate::pass_through_lifecycle::handler::{PassThroughHandler, PassThroughReply};
use crate::pass_through_lifecycle::request_prep::types::{IncomingRequest, PassThroughArgs};
use crate::pre_call::rewrites::CliOverrides;
use crate::proxy_config_state::state::ProxyConfigState;

// the request facts add_litellm_data_to_request reads, without the body the factory already consumed
#[derive(Debug, Clone, Copy)]
pub struct RequestView<'request> {
    pub method: &'request Method,
    pub uri: &'request Uri,
    pub headers: &'request HeaderMap,
}

// add_litellm_data_to_request's arguments, five plus the data it rewrites
pub struct EnrichCall<'enrich> {
    pub data: JsonMap,
    pub request: RequestView<'enrich>,
    pub key: &'enrich UserAPIKeyAuth,
    pub general_settings: &'enrich JsonMap,
    pub version: Option<&'enrich str>,
    pub proxy_config: &'enrich ProxyConfigState,
}

// which adapter entry point the routing decision picked
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdapterRoute {
    Direct,
    Router,
    RouterDeployment,
}

// the llm_router attributes the routing branches read; None when the proxy has no router
#[derive(Debug, Clone, Default)]
pub struct RouterFacts {
    pub model_names: Vec<String>,
    pub has_default_deployment: bool,
    pub pattern_count: usize,
    pub deployment_names: Vec<String>,
}

#[derive(Debug)]
pub struct AdapterCall<'data> {
    pub route: AdapterRoute,
    pub data: &'data JsonMap,
}

// response._hidden_params, and the body FastAPI serializes back to the caller
#[derive(Debug, Clone, Default)]
pub struct AdapterAnswer {
    pub body: JsonValue,
    pub hidden_params: Option<JsonMap>,
}

// ProxyBaseLLMRequestProcessing.get_custom_headers' arguments
pub struct CustomHeaderCall<'headers> {
    pub key: &'headers UserAPIKeyAuth,
    pub model_id: Option<&'headers str>,
    pub cache_key: Option<&'headers str>,
    pub api_base: Option<&'headers str>,
    pub version: Option<&'headers str>,
    pub response_cost: Option<&'headers JsonValue>,
}

// the proxy globals and logging object chat_completion_pass_through_endpoint calls
#[async_trait]
pub trait CompletionRuntime: Send + Sync {
    async fn add_litellm_data(&self, call: EnrichCall<'_>) -> Result<JsonMap, Box<ProxyException>>;
    async fn pre_call_hook(
        &self,
        key: &UserAPIKeyAuth,
        data: JsonMap,
        call_type: &str,
    ) -> Result<JsonMap, Box<ProxyException>>;
    async fn post_call_failure_hook(
        &self,
        key: &UserAPIKeyAuth,
        error: &ProxyException,
        data: &JsonMap,
    );
    async fn update_request_status(&self, litellm_call_id: &str, status: &str);
    fn router(&self) -> Option<RouterFacts>;
    fn is_recognized_model(&self, model: &str) -> bool;
    async fn adapter_completion(
        &self,
        call: AdapterCall<'_>,
    ) -> Result<AdapterAnswer, Box<ProxyException>>;
    fn custom_headers(&self, call: CustomHeaderCall<'_>) -> Result<HeaderMap, Box<ProxyException>>;
}

// a CustomLogger resolved by get_instance_fn or passed as the target itself
pub trait CompletionAdapter: Send + Sync {}

// get_instance_fn and litellm.adapters, which the factory writes the resolved adapter into
pub trait Adapters: Send + Sync {
    fn resolve(
        &self,
        value: &str,
        config_file_path: Option<&str>,
    ) -> Option<Arc<dyn CompletionAdapter>>;
    fn install(&self, adapter_id: &str, adapter: Arc<dyn CompletionAdapter>);
}

// open_sse_before_first_byte, so a test sees the ping interval and the relay result without a socket
#[async_trait]
pub trait SseOpener: Send + Sync {
    async fn open(
        &self,
        produced: BoxFuture<'static, Result<ProducedResponse, Box<ProxyException>>>,
        ping_interval_seconds: Option<PingSetting>,
    ) -> Result<Response, Box<ProxyException>>;
}

// the proxy globals chat_completion_pass_through_endpoint reads, held instead of in module state
pub struct CompletionService {
    pub runtime: Arc<dyn CompletionRuntime>,
    pub general_settings: JsonMap,
    pub proxy_config: Arc<ProxyConfigState>,
    pub cli: CliOverrides,
    pub user_model: Option<String>,
    pub version: Option<String>,
    pub model_alias_map: BTreeMap<String, String>,
}

// pass_through_request behind a port, so the URL branch runs in a test or the oracle without an upstream
#[async_trait]
pub trait PassThroughRelay: Send + Sync {
    async fn relay(
        &self,
        args: &PassThroughArgs,
        req: &IncomingRequest,
        auth: &UserAPIKeyAuth,
    ) -> Result<PassThroughReply, Box<ProxyException>>;
}

#[async_trait]
impl PassThroughRelay for PassThroughHandler {
    async fn relay(
        &self,
        args: &PassThroughArgs,
        req: &IncomingRequest,
        auth: &UserAPIKeyAuth,
    ) -> Result<PassThroughReply, Box<ProxyException>> {
        self.handle(args, req, auth).await
    }
}
