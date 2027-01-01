use async_trait::async_trait;
use axum::response::Response;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use http::HeaderMap;
use http::request::Parts;

use crate::api::llm_api_exception::LlmApiFailure;
use crate::pre_call::route_type::RouteType;

// The proxy-wide settings base_process_llm_request receives unchanged, beside model=None
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ProcessorSettings {
    pub user_model: Option<String>,
    pub user_temperature: Option<f64>,
    pub user_request_timeout: Option<f64>,
    pub user_max_tokens: Option<i64>,
    pub user_api_base: Option<String>,
    pub version: Option<String>,
}

// One attached-file call: the data the route built, the request, the caller's key and the route type B004 logs
pub struct VectorFileCall<'call> {
    // the processor leaves self.data here as its steps left it, since _handle_llm_api_exception reads that data
    pub data: &'call mut JsonObject,
    pub request: &'call Parts,
    pub key: &'call UserAPIKeyAuth,
    pub route_type: RouteType,
    pub model: Option<&'call str>,
    pub settings: &'call ProcessorSettings,
}

// What the processor answered: the JSON body and the x-litellm-* response headers B004 built
pub struct VectorFileReply {
    pub headers: HeaderMap,
    pub body: Json,
}

// B004's common request processing and its exception handling, supplied when the routes are wired
#[async_trait]
pub trait VectorFileProcessing: Send + Sync {
    async fn process(&self, call: VectorFileCall<'_>) -> Result<VectorFileReply, LlmApiFailure>;

    // the route hands the same settings to both calls, so a failure carries the version a success would
    async fn handle_exception(
        &self,
        failure: LlmApiFailure,
        data: &JsonObject,
        key: &UserAPIKeyAuth,
        settings: &ProcessorSettings,
    ) -> Response;
}
