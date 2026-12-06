use super::ports::NameCheck;
use crate::model_group_data::errors::{GroupDataError, HttpFailure};
use axum::http::StatusCode;
#[derive(Debug)]
pub enum WriteFailure {
    Answer(HttpFailure),
    Escaped(GroupDataError),
}
#[derive(Clone, Copy)]
pub(crate) enum Operation {
    Create,
    Update,
    Delete,
}
impl Operation {
    const fn gerund(self) -> &'static str {
        match self {
            Self::Create => "creating",
            Self::Update => "updating",
            Self::Delete => "deleting",
        }
    }
    const fn verb(self) -> &'static str {
        match self {
            Self::Create => "create",
            Self::Update => "update",
            Self::Delete => "delete",
        }
    }
}
const fn internal_failure(message: String) -> WriteFailure {
    WriteFailure::Answer(HttpFailure {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        message,
    })
}
// The main try block: an HTTPException passes through unchanged, while any other exception is logged and wrapped as this handler's 500.
pub(crate) fn operation_error(
    operation: Operation,
    access_group: &str,
    error: GroupDataError,
) -> WriteFailure {
    match split_http(error) {
        Ok(failure) => WriteFailure::Answer(failure),
        Err(other) => {
            tracing::error!(
                "Error {} access group '{}': {}",
                operation.gerund(),
                access_group,
                other
            );
            internal_failure(format!(
                "Failed to {} access group: {}",
                operation.verb(),
                other
            ))
        }
    }
}
// The existence try block: an HTTPException passes through, while any other exception becomes the 500 with no error log of its own.
pub(crate) fn existence_error(error: GroupDataError) -> WriteFailure {
    match split_http(error) {
        Ok(failure) => WriteFailure::Answer(failure),
        Err(other) => internal_failure(format!("Failed to check access group existence: {other}")),
    }
}
// Every GroupDataError variant is either LiteLLM's own HTTPException or an exception the handler's try block has to wrap.
fn split_http(error: GroupDataError) -> Result<HttpFailure, GroupDataError> {
    match error {
        GroupDataError::Http(failure) => Ok(failure),
        other @ GroupDataError::ValueError { .. }
        | other @ GroupDataError::Runtime { .. }
        | other @ GroupDataError::Database(_)
        | other @ GroupDataError::Catalog(_)
        | other @ GroupDataError::Row(_) => Err(other),
    }
}
// The names-only validation create and update share: every missing name in request order, or the 400.
pub(crate) async fn require_names_found(
    model_names: &[String],
    names: NameCheck<'_>,
) -> Result<(), WriteFailure> {
    let missing = names
        .missing(model_names)
        .await
        .map_err(WriteFailure::Escaped)?;
    if missing.is_empty() {
        return Ok(());
    }
    Err(WriteFailure::Answer(HttpFailure {
        status: StatusCode::BAD_REQUEST,
        message: format!("Model(s) not found: {}", missing.join(", ")),
    }))
}
