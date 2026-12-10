use betterlite_core::api::riva::call::error::RivaCallError;
use betterlite_core::api::soniox::pipeline::error::PipelineError;
use betterlite_core::api::transcription_call::error::{
    TranscriptionDispatchError, TranscriptionError,
};
use betterlite_provider::api::transcription_http::error::TranscriptionHttpError;
use betterlite_pyhost::host::HostError;
use thiserror::Error;

use super::super::super::calls::{AudioFailure, generic_failure};

// What a native transcription operation reports: the provider status when it has one.
#[derive(Debug, Error)]
pub(super) enum DispatchFailure {
    #[error("{message}")]
    Provider {
        status: Option<u16>,
        message: String,
    },
    #[error("betterlite does not serve this transcription target yet")]
    Unsupported,
}

impl TranscriptionDispatchError for DispatchFailure {
    fn status_code(&self) -> Option<u16> {
        match self {
            Self::Provider { status, .. } => *status,
            Self::Unsupported => None,
        }
    }
}

pub(super) fn http_failure(error: TranscriptionHttpError) -> DispatchFailure {
    let status = match &error {
        TranscriptionHttpError::Provider(source) => Some(source.status_code),
        TranscriptionHttpError::MissingProviderConfig { .. }
        | TranscriptionHttpError::Contract(_)
        | TranscriptionHttpError::Config(_)
        | TranscriptionHttpError::Logging(_)
        | TranscriptionHttpError::Client(_)
        | TranscriptionHttpError::Params(_)
        | TranscriptionHttpError::Subtitle(_)
        | TranscriptionHttpError::Url { .. }
        | TranscriptionHttpError::HeaderName { .. }
        | TranscriptionHttpError::HeaderValue { .. }
        | TranscriptionHttpError::Encode(_)
        | TranscriptionHttpError::Multipart(_)
        | TranscriptionHttpError::FormField { .. }
        | TranscriptionHttpError::BytesWithFiles => None,
    };
    DispatchFailure::Provider {
        status,
        message: error.to_string(),
    }
}

pub(super) fn riva_failure(error: RivaCallError) -> DispatchFailure {
    DispatchFailure::Provider {
        status: error.status_code(),
        message: error.to_string(),
    }
}

pub(super) fn soniox_failure(error: PipelineError) -> DispatchFailure {
    let status = error
        .provider()
        .and_then(|provider| u16::try_from(provider.status_code).ok());
    DispatchFailure::Provider {
        status,
        message: error.to_string(),
    }
}

pub(super) fn host_failure(error: HostError) -> DispatchFailure {
    DispatchFailure::Provider {
        status: None,
        message: error.to_string(),
    }
}

pub(super) fn dispatch_encode(error: serde_json::Error) -> DispatchFailure {
    DispatchFailure::Provider {
        status: None,
        message: error.to_string(),
    }
}

// The route's failure envelope: provider statuses pass through, the facade's own refusals map to 4xx/5xx.
pub(super) fn failure(error: TranscriptionError<DispatchFailure>) -> AudioFailure {
    let status = match &error {
        TranscriptionError::Resolution(_)
        | TranscriptionError::Audio(_)
        | TranscriptionError::Params(_) => 400,
        TranscriptionError::Dispatch(source) => source.status_code().unwrap_or(500),
        TranscriptionError::UnmappedProvider
        | TranscriptionError::InvalidResponse { .. }
        | TranscriptionError::CachedResponseNotObject
        | TranscriptionError::CachedField { .. }
        | TranscriptionError::CachedValue { .. }
        | TranscriptionError::InvalidTimeout { .. }
        | TranscriptionError::Logging { .. }
        | TranscriptionError::NotBuilt(_) => 500,
    };
    AudioFailure::Other(generic_failure(
        error.to_string(),
        None,
        None,
        Some(status),
        None,
    ))
}
