use std::collections::BTreeMap;
use std::error::Error;

use betterlite_core::api::file_credentials::routing::AuthorizedCredentialsError;
use betterlite_core::api::file_credentials::team::TeamCredentialError;
use betterlite_core::api::file_read_route::MANAGED_HOOK_MISSING_MESSAGE;
use betterlite_core::api::file_routing_ids::error::FileRoutingIdsError;
use betterlite_core::api::file_upload_options::error::FileUploadOptionsError;
use betterlite_core::api::model_credentials::CredentialLookupError;
use betterlite_error::proxy_exception::{
    ExceptionCode, ProxyException, ProxyExceptionInit, openai_error_type_for,
};
use betterlite_error::rate_limit::ProxyRateLimitError;
use betterlite_openai::files::error::FilesError;

use super::ports::{FileReadFailure, Operation};

const STRINGIFIED_NONE: &str = "None";

fn exception_of(
    status: u16,
    message: String,
    error_type: Option<&str>,
    param: Option<String>,
) -> ProxyException {
    ProxyException::new(ProxyExceptionInit {
        message,
        error_type: error_type
            .filter(|text| *text != STRINGIFIED_NONE)
            .map_or_else(|| openai_error_type_for(status).to_owned(), str::to_owned),
        param: param.filter(|value| value.as_str() != STRINGIFIED_NONE),
        code: ExceptionCode::Status(i64::from(status)),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })
}

pub(super) fn http(status: u16, message: &str) -> FileReadFailure {
    FileReadFailure::Http {
        status,
        detail: String::from(message),
    }
}

pub(super) fn managed(error: FileUploadOptionsError) -> FileReadFailure {
    FileReadFailure::Http {
        status: error.status(),
        detail: error.to_string(),
    }
}

pub(super) fn invalid_limit(error: FileRoutingIdsError) -> FileReadFailure {
    if let FileRoutingIdsError::InvalidLimit(exception) = error {
        return FileReadFailure::Proxy(exception);
    }
    FileReadFailure::Raised(error.to_string())
}

pub(super) fn team<SourceError>(error: TeamCredentialError<SourceError>) -> FileReadFailure
where
    SourceError: Error + 'static,
{
    FileReadFailure::Raised(error.to_string())
}

pub(super) fn routing<SourceError>(
    error: AuthorizedCredentialsError<ProxyException, SourceError>,
) -> FileReadFailure
where
    SourceError: Error + 'static,
{
    let lookup: CredentialLookupError<SourceError> = match error {
        AuthorizedCredentialsError::Unauthorized(exception) => {
            return FileReadFailure::Proxy(Box::new(exception));
        }
        AuthorizedCredentialsError::Credentials(found) => found,
    };
    let Some(detail) = lookup.detail_error() else {
        return FileReadFailure::Raised(lookup.to_string());
    };
    FileReadFailure::Http {
        status: lookup.status().unwrap_or(500),
        detail: format!("{{'error': '{detail}'}}"),
    }
}

pub(super) fn rate_limited_exception(limited: &ProxyRateLimitError) -> ProxyException {
    exception_of(
        429,
        limited.message.clone(),
        Some(openai_error_type_for(429)),
        None,
    )
}

pub(super) fn managed_hook_missing() -> FileReadFailure {
    FileReadFailure::Proxy(Box::new(exception_of(
        500,
        String::from(MANAGED_HOOK_MISSING_MESSAGE),
        Some("internal_server_error"),
        None,
    )))
}

pub(super) fn files_error(error: &FilesError) -> FileReadFailure {
    match error {
        FilesError::Status(status) => FileReadFailure::Status(status.clone()),
        FilesError::NotInitialized
        | FilesError::NotAsync
        | FilesError::EmptyValue { .. }
        | FilesError::DotSegment { .. }
        | FilesError::BaseUrl { .. }
        | FilesError::Header { .. }
        | FilesError::Decode { .. }
        | FilesError::Transport { .. }
        | FilesError::Body { .. } => FileReadFailure::Raised(error.to_string()),
    }
}

pub(super) fn exception(failure: &FileReadFailure, operation: Operation) -> ProxyException {
    match failure {
        FileReadFailure::Proxy(exception) if operation == Operation::List => {
            exception.as_ref().clone()
        }
        FileReadFailure::Proxy(exception) => {
            let status = exception
                .code
                .parse::<u16>()
                .ok()
                .filter(|code| *code != 0)
                .unwrap_or(500);
            exception_of(
                status,
                exception.message.clone(),
                Some(&exception.error_type),
                exception.param.clone(),
            )
        }
        FileReadFailure::Status(status) => exception_of(
            status.status,
            status.message.clone(),
            status.error_type.as_deref(),
            status.param.clone(),
        ),
        FileReadFailure::Http { status, detail } => {
            exception_of(*status, detail.clone(), None, None)
        }
        FileReadFailure::Raised(message) => exception_of(500, message.clone(), None, None),
    }
}
