use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use betterlite_error::envelope::DetailBody;
use thiserror::Error;

#[derive(Debug, Error)]
pub(super) enum PipelineForwardError {
    // app::start installs the executor before the listener accepts, so only a request served without that start sees this
    #[error("the guardrail pipeline executor is not installed")]
    NotInstalled,
}

// LiteLLM answers what escapes test_pipeline as a logged 500 detail
impl IntoResponse for PipelineForwardError {
    fn into_response(self) -> Response {
        let detail = self.to_string();
        tracing::error!("Error testing pipeline: {detail}");
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(DetailBody { detail }),
        )
            .into_response()
    }
}
