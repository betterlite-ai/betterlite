use std::sync::Arc;

use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::image_generation::reply::ImageGenerationReply;
use indexmap::IndexMap;

use crate::dispatch::Dispatch;
use crate::dispatch::error::DispatchError;

pub struct ImageGenerationRequest {
    pub call_id: String,
    pub model_id: String,
    pub prompt: String,
    pub optional_params: IndexMap<String, Json>,
    // the dispatch arm B014 registered takes no Dispatch, so the request hands its entry the pipeline it belongs to
    pub dispatch: Arc<Dispatch>,
    pub calls: Arc<dyn ImageGenerationCall>,
}

// the provider call sits behind this seam, so the pipeline stays in betterlite-core
#[async_trait]
pub trait ImageGenerationCall: Send + Sync {
    async fn generate(
        &self,
        deployment: ChatDeployment,
        prompt: &str,
        optional_params: &IndexMap<String, Json>,
    ) -> Result<ImageGenerationResult, ImageRouteFailure>;
}

pub struct ImageGenerationResult {
    pub reply: ImageGenerationReply,
    // the provider's own response body, which is what LiteLLM answers the client with
    pub body: Json,
}

// the status, type, param, code and message the route answers with, shared by both image routes
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageRouteFailure {
    pub status: u16,
    pub error_type: Option<String>,
    pub param: Option<String>,
    pub code: Option<String>,
    pub message: String,
}

impl ImageRouteFailure {
    pub fn plain(status: u16, error_type: Option<&str>, message: &str) -> Self {
        Self {
            status,
            error_type: error_type.map(str::to_owned),
            param: None,
            code: None,
            message: message.to_owned(),
        }
    }
}

// Rejected carries its type as text, so a null type travels to the route as an empty string
impl From<ImageRouteFailure> for DispatchError {
    fn from(failure: ImageRouteFailure) -> Self {
        Self::Rejected {
            status: failure.status,
            error_type: failure.error_type.unwrap_or_default(),
            param: failure.param,
            code: failure.code.unwrap_or_else(|| failure.status.to_string()),
            message: failure.message,
        }
    }
}
