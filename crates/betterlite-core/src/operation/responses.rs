use std::sync::Arc;

use async_trait::async_trait;
use betterlite_models::decisions::HiddenParams;
use betterlite_openai::api::responses_objects::ResponsesApiResponse;
use serde_json::value::RawValue;

use crate::api::responses_create::call::ResponsesCreateCall;
use crate::api::responses_create_http::service::{CreateLive, CreateSynthetic};
use crate::dispatch::Dispatch;

// The call and the port to the create pipeline; the route assembles both and the dispatch entry drives them
pub struct ResponsesRequest {
    pub call_id: String,
    pub dispatch: Arc<Dispatch>,
    pub call: ResponsesCreateCall,
    pub calls: Arc<dyn ResponsesCall>,
}

// The create pipeline sits behind this seam, so recursive execution reaches it through the typed port
#[async_trait]
pub trait ResponsesCall: Send + Sync {
    async fn create(&self, call: &ResponsesCreateCall)
    -> Result<ResponsesAnswer, ResponsesFailure>;
}

// What B1078's create returns once the route has unwrapped its own request context
pub enum ResponsesAnswer {
    Response {
        response: Box<ResponsesApiResponse>,
        hidden: HiddenParams,
    },
    Raw(Box<RawValue>),
    Live(Box<CreateLive>),
    Synthetic(Box<CreateSynthetic>),
}

// The route-shaped failure a create answers with; not_built carries the interception entry the route refuses
#[derive(Debug)]
pub struct ResponsesFailure {
    pub status: u16,
    pub error_type: Option<String>,
    pub param: Option<String>,
    pub code: Option<String>,
    pub message: String,
    pub not_built: Option<&'static str>,
}
