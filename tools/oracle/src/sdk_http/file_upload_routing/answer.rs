use std::convert::Infallible;
use std::error::Error;

use betterlite_core::api::file_credentials::routing::AuthorizedCredentialsError;
use betterlite_core::api::file_storage_service::error::StorageServiceError;
use betterlite_core::api::file_upload_routing::error::{RouteError, UploadPolicyError};
use betterlite_core::api::file_upload_routing::route::RoutedFile;
use betterlite_error::proxy_exception::ProxyException;

use super::{RouteFailure, StepOutcome};

// a stored file and a provider's file both answer their id, which the caller sees
pub(super) fn answer<WriteError>(
    routed: Result<RoutedFile, RouteError<Infallible, Infallible, WriteError, Infallible>>,
) -> StepOutcome
where
    WriteError: Error + 'static,
{
    let file_id = match routed {
        Ok(RoutedFile::Stored(stored)) => stored.file.id,
        Ok(RoutedFile::Provider(file)) => file.id,
        Err(error) => {
            return StepOutcome {
                file_id: None,
                error: Some(failure(error)),
            };
        }
    };
    StepOutcome {
        file_id: Some(file_id),
        error: None,
    }
}

fn failure<WriteError>(
    error: RouteError<Infallible, Infallible, WriteError, Infallible>,
) -> RouteFailure
where
    WriteError: Error + 'static,
{
    match error {
        RouteError::Policy(UploadPolicyError::Proxy(exception))
        | RouteError::Storage(StorageServiceError::Proxy(exception)) => raised(&exception),
        RouteError::Policy(UploadPolicyError::Source { source, .. }) => match source {},
        RouteError::Policy(UploadPolicyError::Unauthorized(never)) | RouteError::Router(never) => {
            match never {}
        }
        RouteError::Credentials(AuthorizedCredentialsError::Unauthorized(never)) => match never {},
        // get_credentials_for_model's HTTPException keeps its status and detail.error
        RouteError::Credentials(AuthorizedCredentialsError::Credentials(lookup)) => RouteFailure {
            status: lookup.status(),
            message: lookup
                .detail_error()
                .map_or_else(|| lookup.to_string(), str::to_owned),
            error_type: None,
            param: None,
        },
        RouteError::RouterMissing => RouteFailure {
            status: Some(500),
            message: error.to_string(),
            error_type: None,
            param: None,
        },
        RouteError::Storage(StorageServiceError::Upload(_))
        | RouteError::Team(_)
        | RouteError::Settings(_)
        | RouteError::Write(_)
        | RouteError::ProviderMissing { .. } => RouteFailure {
            status: None,
            message: error.to_string(),
            error_type: None,
            param: None,
        },
    }
}

pub(super) fn raised(exception: &ProxyException) -> RouteFailure {
    RouteFailure {
        status: exception.code.parse().ok(),
        message: exception.message.clone(),
        error_type: Some(exception.error_type.clone()),
        param: exception.param.clone(),
    }
}
