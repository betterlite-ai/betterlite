use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use http::HeaderMap;
use http::request::Parts;

use crate::pre_call::failure::PreCallFailure;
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

// One attached-file read: the data the route built, the request, the caller's key and the route type B004 logs
pub struct VectorFileCall<'call> {
    pub data: &'call JsonObject,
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
    async fn process(&self, call: VectorFileCall<'_>) -> Result<VectorFileReply, PreCallFailure>;

    async fn handle_exception(
        &self,
        failure: PreCallFailure,
        data: &JsonObject,
        key: &UserAPIKeyAuth,
    ) -> ProxyException;
}
