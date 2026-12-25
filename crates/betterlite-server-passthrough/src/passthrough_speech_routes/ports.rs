use async_trait::async_trait;
use axum::Error;
use axum::extract::Request;
use axum::response::Response;
use betterlite_core::api::request_body::{JsonObject, RequestBodyError};
use betterlite_transcribe::records::JobLookup;
use bytes::Bytes;

use crate::passthrough_openai_routes::ports::{RouteCall, RouteParams};

// create_pass_through_route's arguments, and the request.state values the route sets before it calls the handler
pub struct SpeechForward {
    pub params: RouteParams,
    // LITELLM_PASS_THROUGH_CUSTOM_BODY_STATE_KEY: the parsed body the hooks and the logging read
    pub custom_body: Option<JsonObject>,
    // LITELLM_PASS_THROUGH_RAW_BODY_STATE_KEY: the exact bytes the upstream receives
    pub raw_body: Bytes,
}

// B3615's handler factory: the mount puts both bodies in the request's pass-through state, builds the handler and calls it
#[async_trait]
pub trait SpeechRelay: Send + Sync {
    async fn relay(&self, forward: SpeechForward, call: RouteCall<'_>) -> Response;
}

#[derive(Debug, thiserror::Error)]
pub enum SpeechBodyError {
    #[error(transparent)]
    Json(#[from] RequestBodyError),
    #[error("the request body could not be read")]
    Unreadable(#[source] Error),
}

// B1100's body reads over the body the auth stage may already hold; each puts the bytes back for the relay
#[async_trait]
pub trait SpeechBodies: Send + Sync {
    async fn raw_body(&self, request: &mut Request) -> Result<Bytes, SpeechBodyError>;
    // the JSON read whatever the content type is, since the AWS SDK sends application/x-amz-json-1.1
    async fn json_body(&self, request: &mut Request) -> Result<JsonObject, SpeechBodyError>;
}

// B3645's TranscribeJobLookup for one region, over the deps' signer and the pooled client
pub trait JobLookups: Send + Sync {
    fn job_lookup(&self, region: &str) -> Box<dyn JobLookup>;
}
