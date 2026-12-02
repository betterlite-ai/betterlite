use betterlite_openai::batches::records::{
    BatchEndpoint as StoredEndpoint, BatchFailure, BatchFailures, BatchObject,
    BatchStatus as StoredStatus, RequestCounts,
};

use crate::api::executed_batch_input::transition::BatchStatus as TransitionStatus;

// the eight status strings the stored row and the source's literals share
#[must_use]
pub(super) const fn status_name(status: StoredStatus) -> &'static str {
    match status {
        StoredStatus::Validating => "validating",
        StoredStatus::Failed => "failed",
        StoredStatus::InProgress => "in_progress",
        StoredStatus::Finalizing => "finalizing",
        StoredStatus::Completed => "completed",
        StoredStatus::Expired => "expired",
        StoredStatus::Cancelling => "cancelling",
        StoredStatus::Cancelled => "cancelled",
    }
}

// _resolve_transition answers with the seven live statuses, and validating is never one of them
impl From<TransitionStatus> for StoredStatus {
    fn from(status: TransitionStatus) -> Self {
        match status {
            TransitionStatus::InProgress => Self::InProgress,
            TransitionStatus::Finalizing => Self::Finalizing,
            TransitionStatus::Completed => Self::Completed,
            TransitionStatus::Failed => Self::Failed,
            TransitionStatus::Cancelling => Self::Cancelling,
            TransitionStatus::Cancelled => Self::Cancelled,
            TransitionStatus::Expired => Self::Expired,
        }
    }
}

const ENDPOINT_PATHS: [&str; 11] = [
    "/v1/chat/completions",
    "/v1/embeddings",
    "/v1/completions",
    "/v1/responses",
    "/v1/ocr",
    "/v1/images/generations",
    "/v1/images/edits",
    "/v1/videos/generations",
    "/v1/videos",
    "/v1/videos/edits",
    "/v1/videos/extensions",
];

#[must_use]
pub(super) const fn endpoint_name(endpoint: StoredEndpoint) -> &'static str {
    let path_index = match endpoint {
        StoredEndpoint::ChatCompletions => 0,
        StoredEndpoint::Embeddings => 1,
        StoredEndpoint::Completions => 2,
        StoredEndpoint::Responses => 3,
        StoredEndpoint::Ocr => 4,
        StoredEndpoint::ImageGenerations => 5,
        StoredEndpoint::ImageEdits => 6,
        StoredEndpoint::VideoGenerations => 7,
        StoredEndpoint::Videos => 8,
        StoredEndpoint::VideoEdits => 9,
        StoredEndpoint::VideoExtensions => 10,
    };
    ENDPOINT_PATHS.get(path_index).copied().unwrap_or_default()
}

// _advance writes "{status}_at" for the resolved status, so a cancelling batch that completes lands in cancelled_at
pub(super) const fn set_status_at(batch: &mut BatchObject, status: TransitionStatus, at: i64) {
    match status {
        TransitionStatus::InProgress => batch.in_progress_at = Some(at),
        TransitionStatus::Finalizing => batch.finalizing_at = Some(at),
        TransitionStatus::Completed => batch.completed_at = Some(at),
        TransitionStatus::Failed => batch.failed_at = Some(at),
        TransitionStatus::Cancelling => batch.cancelling_at = Some(at),
        TransitionStatus::Cancelled => batch.cancelled_at = Some(at),
        TransitionStatus::Expired => batch.expired_at = Some(at),
    }
}

#[derive(Debug, Clone, Default)]
pub(super) struct BatchUpdate {
    pub errors: Option<BatchFailures>,
    pub output_file_id: OptionalFileUpdate,
    pub error_file_id: OptionalFileUpdate,
    pub request_counts: Option<RequestCounts>,
}

#[derive(Debug, Clone, Default)]
pub(super) enum OptionalFileUpdate {
    #[default]
    Keep,
    Set(Option<String>),
}

// OptionalFileUpdate distinguishes keeping a loaded id from writing a null id
pub(super) fn apply_update(batch: &mut BatchObject, update: &BatchUpdate) {
    if let Some(errors) = &update.errors {
        batch.errors = Some(errors.clone());
    }
    if let OptionalFileUpdate::Set(output) = &update.output_file_id {
        batch.output_file_id.clone_from(output);
    }
    if let OptionalFileUpdate::Set(error) = &update.error_file_id {
        batch.error_file_id.clone_from(error);
    }
    if let Some(counts) = update.request_counts {
        batch.request_counts = Some(counts);
    }
}

// Errors(data=[BatchError(message=..., code=...)], object="list") as the failed row stores it
#[must_use]
pub(super) fn failure_errors(code: &str, message: &str) -> BatchFailures {
    BatchFailures {
        data: Some(vec![BatchFailure {
            code: Some(code.to_owned()),
            line: None,
            message: Some(message.to_owned()),
            param: None,
        }]),
        object: Some("list".to_owned()),
    }
}
