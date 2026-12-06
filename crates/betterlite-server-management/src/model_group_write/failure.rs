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
    match error {
        GroupDataError::Http(failure) => WriteFailure::Answer(failure),
        other @ GroupDataError::ValueError { .. }
        | other @ GroupDataError::Runtime { .. }
        | other @ GroupDataError::Database(_)
        | other @ GroupDataError::Catalog(_)
        | other @ GroupDataError::Row(_) => {
            tracing::error!(
                "Error {} access group '{}': {}",
                operation.gerund(),
                access_group,
                other
            );
            let reason = format!("Failed to {} access group: {}", operation.verb(), other);
            internal_failure(reason)
        }
    }
}
// The existence try block: an HTTPException passes through, while any other exception becomes the 500 with no error log of its own.
pub(crate) fn existence_error(error: GroupDataError) -> WriteFailure {
    match error {
        GroupDataError::Http(failure) => WriteFailure::Answer(failure),
        other @ GroupDataError::ValueError { .. }
        | other @ GroupDataError::Runtime { .. }
        | other @ GroupDataError::Database(_)
        | other @ GroupDataError::Catalog(_)
        | other @ GroupDataError::Row(_) => {
            internal_failure(format!("Failed to check access group existence: {other}"))
        }
    }
}
