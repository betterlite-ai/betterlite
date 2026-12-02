use std::collections::BTreeMap;
use std::error::Error;

use betterlite_core::api::file_credentials::routing::AuthorizedCredentialsError;
use betterlite_core::api::file_credentials::team::TeamCredentialError;
use betterlite_core::api::file_read_route::{
    MANAGED_HOOK_MISSING_MESSAGE, PROVIDER_OR_TARGET_REQUIRED_MESSAGE,
    ROUTER_NOT_INITIALIZED_MESSAGE, TARGET_NAMES_MESSAGE,
};
use betterlite_core::api::file_routing_ids::error::FileRoutingIdsError;
use betterlite_core::api::file_upload_options::error::FileUploadOptionsError;
use betterlite_core::api::model_credentials::CredentialLookupError;
use betterlite_error::proxy_exception::{
    ExceptionCode, ProxyException, ProxyExceptionInit, openai_error_type_for,
};
use betterlite_error::rate_limit::ProxyRateLimitError;
use betterlite_openai::files::error::{FilesError, StatusError};

use super::ports::{FileReadFailure, Operation};

const STRINGIFIED_NONE: &str = "None";

// LiteLLM's detail for the HTTPException branches it raises from its own dict
pub(super) fn dict_detail(detail: &str) -> String {
    format!("{{'error': '{detail}'}}")
}

fn proxy(
    status: u16,
    message: String,
    error_type: Option<&str>,
    param: Option<String>,
) -> FileReadFailure {
    FileReadFailure::Proxy(Box::new(ProxyException::new(ProxyExceptionInit {
        message,
        error_type: carried_type(error_type, status),
        param: carried_param(param),
        code: ExceptionCode::Status(i64::from(status)),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })))
}

fn carried_type(carried: Option<&str>, status: u16) -> String {
    carried
        .filter(|text| *text != STRINGIFIED_NONE)
        .map_or_else(|| openai_error_type_for(status).to_owned(), str::to_owned)
}

fn carried_param(param: Option<String>) -> Option<String> {
    param.filter(|value| value != STRINGIFIED_NONE)
}

pub(super) fn managed(error: FileUploadOptionsError) -> FileReadFailure {
    FileReadFailure::Http {
        status: error.status(),
        detail: error.to_string(),
    }
}

pub(super) fn invalid_limit(error: FileRoutingIdsError) -> FileReadFailure {
    match &error {
        FileRoutingIdsError::InvalidLimit(exception) => FileReadFailure::Proxy(exception.clone()),
        FileRoutingIdsError::Limit(_)
        | FileRoutingIdsError::NotUtf8 { .. }
        | FileRoutingIdsError::MissingBatchMarker => FileReadFailure::Raised(error.to_string()),
    }
}

// apply_team_provider_credentials raises a plain error, which both catches turn into a 500
pub(super) fn team<SourceError>(error: TeamCredentialError<SourceError>) -> FileReadFailure
where
    SourceError: Error + 'static,
{
    FileReadFailure::Raised(error.to_string())
}

pub(super) fn unauthorized(exception: ProxyException) -> FileReadFailure {
    FileReadFailure::Proxy(Box::new(exception))
}

pub(super) fn credentials<SourceError>(error: CredentialLookupError<SourceError>) -> FileReadFailure
where
    SourceError: Error + 'static,
{
    match error.detail_error() {
        Some(detail) => FileReadFailure::Http {
            status: error.status().unwrap_or(500),
            detail: dict_detail(detail),
        },
        None => FileReadFailure::Raised(error.to_string()),
    }
}

pub(super) fn routing<SourceError>(
    error: AuthorizedCredentialsError<ProxyException, SourceError>,
) -> FileReadFailure
where
    SourceError: Error + 'static,
{
    match error {
        AuthorizedCredentialsError::Unauthorized(exception) => unauthorized(exception),
        AuthorizedCredentialsError::Credentials(lookup) => credentials(lookup),
    }
}

pub(super) fn router_not_initialized() -> FileReadFailure {
    FileReadFailure::Http {
        status: 500,
        detail: String::from(ROUTER_NOT_INITIALIZED_MESSAGE),
    }
}

pub(super) fn target_names_not_single() -> FileReadFailure {
    FileReadFailure::Http {
        status: 400,
        detail: String::from(TARGET_NAMES_MESSAGE),
    }
}

pub(super) fn provider_or_target_required() -> FileReadFailure {
    FileReadFailure::Http {
        status: 500,
        detail: String::from(PROVIDER_OR_TARGET_REQUIRED_MESSAGE),
    }
}

pub(super) fn rate_limited_exception(limited: &ProxyRateLimitError) -> ProxyException {
    ProxyException::new(ProxyExceptionInit {
        message: limited.message.clone(),
        error_type: String::from(openai_error_type_for(429)),
        param: None,
        code: ExceptionCode::Status(429),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })
}

pub(super) fn managed_hook_missing() -> FileReadFailure {
    proxy(
        500,
        String::from(MANAGED_HOOK_MISSING_MESSAGE),
        Some("internal_server_error"),
        None,
    )
}

pub(super) fn unsupported_provider(message: String) -> FileReadFailure {
    FileReadFailure::Http {
        status: 400,
        detail: message,
    }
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

// The catch's rebuild: a ProxyException keeps its message and any real type and param, and the code decides the status
pub(super) fn exception(failure: &FileReadFailure, operation: Operation) -> ProxyException {
    match failure {
        FileReadFailure::Proxy(exception) if operation == Operation::List => {
            exception.as_ref().clone()
        }
        FileReadFailure::Proxy(exception) => {
            let status = exception.code.parse::<u16>().ok().filter(|code| *code != 0);
            let status = status.unwrap_or(500);
            ProxyException::new(ProxyExceptionInit {
                message: exception.message.clone(),
                error_type: carried_type(Some(&exception.error_type), status),
                param: carried_param(exception.param.clone()),
                code: ExceptionCode::Status(i64::from(status)),
                headers: BTreeMap::new(),
                openai_code: None,
                provider_specific_fields: BTreeMap::new(),
            })
        }
        FileReadFailure::Status(status) => status_exception(status),
        FileReadFailure::Http { status, detail } => mapped_exception(*status, detail.clone()),
        FileReadFailure::Raised(message) => mapped_exception(500, message.clone()),
    }
}

fn mapped_exception(status: u16, message: String) -> ProxyException {
    ProxyException::new(ProxyExceptionInit {
        message,
        error_type: openai_error_type_for(status).to_owned(),
        param: None,
        code: ExceptionCode::Status(i64::from(status)),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })
}

// The OpenAI SDK error's own status, type, param and message, with the catch's 500 default for any it lacks
fn status_exception(status: &StatusError) -> ProxyException {
    ProxyException::new(ProxyExceptionInit {
        message: status.message.clone(),
        error_type: carried_type(status.error_type.as_deref(), status.status),
        param: carried_param(status.param.clone()),
        code: ExceptionCode::Status(i64::from(status.status)),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })
}
