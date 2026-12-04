use async_trait::async_trait;
use betterlite_context::non_default_params::Params;
use betterlite_openai::api::responses_objects::ResponsesApiResponse;

use crate::api::responses_handler::streams::AsyncResponsesEventStream;
use crate::api::responses_provider_selection::ParameterMap;

use super::error::StreamError;

// aresponses as the iterator calls it (_create_initial_response_iterator, L687-L729)
#[async_trait]
pub trait InitialProvider: Send + Sync {
    async fn create_initial(&self, params: &ParameterMap) -> Result<InitialAnswer, StreamError>;
}

pub struct ProviderStream {
    pub stream: Box<dyn AsyncResponsesEventStream<Error = StreamError>>,
    pub model: Option<String>,
    pub litellm_metadata: Option<Params>,
    pub custom_llm_provider: Option<String>,
    pub label: String,
}

pub enum InitialAnswer {
    Stream(ProviderStream),
    Complete(Box<ResponsesApiResponse>),
}
