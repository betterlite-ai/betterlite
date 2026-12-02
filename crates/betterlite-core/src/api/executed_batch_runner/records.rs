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

const ENDPOINT_NAMES: [(StoredEndpoint, &str); 11] = [
    (StoredEndpoint::ChatCompletions, "/v1/chat/completions"),
    (StoredEndpoint::Embeddings, "/v1/embeddings"),
    (StoredEndpoint::Completions, "/v1/completions"),
    (StoredEndpoint::Responses, "/v1/responses"),
    (StoredEndpoint::Ocr, "/v1/ocr"),
    (StoredEndpoint::ImageGenerations, "/v1/images/generations"),
    (StoredEndpoint::ImageEdits, "/v1/images/edits"),
    (StoredEndpoint::VideoGenerations, "/v1/videos/generations"),
    (StoredEndpoint::Videos, "/v1/videos"),
    (StoredEndpoint::VideoEdits, "/v1/videos/edits"),
    (StoredEndpoint::VideoExtensions, "/v1/videos/extensions"),
];

// BatchEndpoint accepts eleven routes, so every endpoint the caller sent has a name in the table
#[must_use]
pub(super) fn endpoint_name(endpoint: StoredEndpoint) -> Option<&'static str> {
    ENDPOINT_NAMES
        .iter()
        .find_map(|(known, name)| (*known == endpoint).then_some(*name))
}

// _advance writes "{status}_at" for the resolved status, so a cancelling batch that completes lands in cancelled_at
pub(super) fn set_status_at(batch: &mut BatchObject, status: TransitionStatus, at: i64) {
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
    pub output_file_id: Option<Option<String>>,
    pub error_file_id: Option<Option<String>>,
    pub request_counts: Option<RequestCounts>,
}

// the fields _advance merges into its copy, where None keeps the loaded value and Some(None) writes null
pub(super) fn apply_update(batch: &mut BatchObject, update: &BatchUpdate) {
    if let Some(errors) = &update.errors {
        batch.errors = Some(errors.clone());
    }
    if let Some(output) = &update.output_file_id {
        batch.output_file_id = output.clone();
    }
    if let Some(error) = &update.error_file_id {
        batch.error_file_id = error.clone();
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
