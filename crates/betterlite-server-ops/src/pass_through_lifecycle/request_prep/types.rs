use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::request_form::values::FormParts;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::decisions::Json;
use betterlite_models::passthrough_policies::query_merge::QueryParameters;
use betterlite_openai::openai_base_config::Object as JsonMap;
use bytes::Bytes;
use chrono::{DateTime, FixedOffset};
use http::Method;
use http::header::HeaderMap;
use indexmap::IndexMap;
use rust_decimal::Decimal;
use url::Url;

use super::errors::PassThroughError;
use super::logging::PassThroughLoggingObject;
use betterlite_logging::passthrough_stream_logging::types::EndpointType;
use betterlite_server_guardrails::guardrails::callback_caps::errors::{
    HttpException, ModifiedResponseError,
};
use betterlite_server_passthrough::pass_through_logging::success_completion::state::PassThroughRequestState;
use betterlite_server_passthrough::passthrough::request_context::PassThroughKwargs;

#[derive(Clone, Debug, Default)]
pub struct PassThroughArgs {
    pub target: String,
    pub custom_headers: HeaderMap,
    pub custom_body: Option<JsonMap>,
    pub forward_headers: Option<bool>,
    pub merge_query_params: Option<bool>,
    pub query_params: Option<IndexMap<String, String>>,
    pub default_query_params: Option<QueryParameters>,
    pub stream: Option<bool>,
    pub cost_per_request: Option<Decimal>,
    pub custom_llm_provider: Option<String>,
    pub guardrails_config: Option<Json>,
    pub timeout: Option<f64>,
}

#[derive(Clone, Debug)]
pub struct IncomingRequest {
    pub method: Method,
    pub headers: HeaderMap,
    pub query_params: IndexMap<String, String>,
    pub body: IncomingBody,
    pub signed_raw_body: Option<Bytes>,
}

#[derive(Clone, Debug)]
pub struct IncomingBody {
    pub bytes: Bytes,
    pub form: Option<FormParts>,
}

pub struct PreparedRequest {
    pub call_id: String,
    pub url: Url,
    pub logging_url: String,
    pub upstream_headers: HeaderMap,
    pub requested_query: Option<QueryParameters>,
    pub body: JsonMap,
    pub endpoint_type: EndpointType,
    pub is_multipart: bool,
    pub signed_raw_body: Option<Bytes>,
    pub stream: Option<bool>,
    pub start_time: DateTime<FixedOffset>,
    pub logging_obj: Arc<PassThroughLoggingObject>,
    pub kwargs: PassThroughKwargs,
    pub state: PassThroughRequestState,
    pub client: ProxiedClient,
    pub custom_llm_provider: Option<String>,
    pub guardrails_to_run: Vec<String>,
    pub auth: UserAPIKeyAuth,
    pub timeout: Duration,
}

#[derive(Clone)]
pub struct FailureContext {
    pub call_id: String,
    pub url: Option<Url>,
    pub body: Option<JsonMap>,
    pub kwargs: Option<PassThroughKwargs>,
    pub logging_obj: Option<Arc<PassThroughLoggingObject>>,
}

impl fmt::Debug for FailureContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FailureContext")
            .field("call_id", &self.call_id)
            .field("url", &self.url)
            .field("body", &self.body)
            .field("kwargs", &self.kwargs)
            .field("logging_obj", &self.logging_obj.is_some())
            .finish()
    }
}

pub trait ProxyHooks: Send + Sync {
    fn pre_call_hook(&self, input: PreCallInput<'_>) -> Result<JsonMap, PassThroughError>;

    fn post_call_headers_hook(
        &self,
        data: &JsonMap,
        auth: &UserAPIKeyAuth,
        response: &ResponseView,
        request_headers: &HeaderMap,
    ) -> Result<Option<IndexMap<String, String>>, PassThroughError>;

    fn post_call_success_hook(
        &self,
        data: JsonMap,
        auth: &UserAPIKeyAuth,
        response: Json,
    ) -> Result<Json, PassThroughError>;

    fn post_call_failure_hook(
        &self,
        auth: &UserAPIKeyAuth,
        original_exception: &FailureCause,
        request_data: JsonMap,
        traceback: Option<String>,
    ) -> Result<(), PassThroughError>;
}

pub struct PreCallInput<'input> {
    pub auth: &'input UserAPIKeyAuth,
    pub body: &'input JsonMap,
    pub logging_obj: &'input Arc<PassThroughLoggingObject>,
    pub call_type: &'static str,
    pub endpoint_type: EndpointType,
}

#[derive(Clone, Debug)]
pub struct ResponseView {
    pub status: u16,
    pub headers: HeaderMap,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FailureCause {
    ModifyResponse(ModifiedResponseError),
    Http(HttpException),
    Proxy(ProxyException),
    Other(String),
}
