use async_trait::async_trait;
use betterlite_context::non_default_params::Params;
use betterlite_openai::api::responses_event_records::records::ResponsesAPIStreamingResponse;
use betterlite_openai::api::responses_objects::ResponsesApiResponse;

use crate::api::responses_handler::streams::AsyncResponsesEventStream;
use crate::api::responses_provider_selection::ParameterMap;
use crate::api::responses_stream_driver::source::{PayloadSource, SourceFailure};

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

// A provider's SSE payloads as the round's typed events, [DONE] ending the stream.
pub struct PayloadEvents {
    pub source: Box<dyn PayloadSource>,
}

#[async_trait]
impl AsyncResponsesEventStream for PayloadEvents {
    type Error = StreamError;

    async fn next_event(&mut self) -> Option<Result<ResponsesAPIStreamingResponse, StreamError>> {
        let payload = match self.source.next_payload().await? {
            Ok(payload) => payload,
            Err(SourceFailure::Transport(error)) => {
                return Some(Err(stream_failure(error.message)));
            }
            Err(SourceFailure::Decode(text)) => return Some(Err(stream_failure(text))),
        };
        if payload.as_slice() == DONE {
            return None;
        }
        Some(serde_json::from_slice(&payload).map_err(|error| stream_failure(error.to_string())))
    }
}

const DONE: &[u8] = b"[DONE]";

fn stream_failure(message: String) -> StreamError {
    StreamError {
        status_code: None,
        message,
    }
}
