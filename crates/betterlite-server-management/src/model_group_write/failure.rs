use axum::http::StatusCode;

use crate::model_group_data::errors::{GroupDataError, HttpFailure};

// The write handlers answer with an HTTPException they raised, or escape with an error FastAPI's server middleware turns into a plain 500.
#[derive(Debug)]
pub enum WriteFailure {
    Answer(HttpFailure),
    Escaped(GroupDataError),
}

// The verb each handler logs and wraps its unexpected failures with.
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

// The main try block: an HTTPException passes through unchanged, while any other exception is logged and wrapped as this handler's 500.
pub(crate) fn operation_error(
    operation: Operation,
    access_group: &str,
    error: GroupDataError,
) -> WriteFailure {
    match error {
        GroupDataError::Http(failure) => WriteFailure::Answer(failure),
        other => {
            tracing::error!(
                "Error {} access group '{}': {}",
                operation.gerund(),
                access_group,
                other
            );
            WriteFailure::Answer(HttpFailure {
                status: StatusCode::INTERNAL_SERVER_ERROR,
                message: format!("Failed to {} access group: {}", operation.verb(), other),
            })
        }
    }
}

// The existence try block: an HTTPException passes through, while any other exception becomes the 500 with no error log of its own.
pub(crate) fn existence_error(error: GroupDataError) -> WriteFailure {
    match error {
        GroupDataError::Http(failure) => WriteFailure::Answer(failure),
        other => WriteFailure::Answer(HttpFailure {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: format!("Failed to check access group existence: {other}"),
        }),
    }
}
