use betterlite_core::api::riva::call::error::RivaCallError;
use betterlite_core::api::soniox::pipeline::error::PipelineError;
use betterlite_core::api::transcription_call::error::{
    TranscriptionDispatchError, TranscriptionError,
};
use betterlite_core::api::vector_store_http_write::error::BaseLlmException;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_pyhost::host::HostError;
use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use std::collections::BTreeMap;
use thiserror::Error;

use super::super::super::calls::{AudioFailure, generic_failure};

#[derive(Debug, Error)]
pub(super) enum DispatchFailure {
    #[error(transparent)]
    Http(BaseLlmException),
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
            Self::Http(source) => Some(source.status_code),
            Self::Provider { status, .. } => *status,
            Self::Unsupported => None,
        }
    }
}

pub(super) fn riva_failure(error: &RivaCallError) -> DispatchFailure {
    DispatchFailure::Provider {
        status: error.status_code(),
        message: error.to_string(),
    }
}

pub(super) fn soniox_failure(error: &PipelineError) -> DispatchFailure {
    let status = error
        .provider()
        .and_then(|provider| u16::try_from(provider.status_code).ok());
    DispatchFailure::Provider {
        status,
        message: error.to_string(),
    }
}

pub(super) fn host_failure(error: &HostError) -> DispatchFailure {
    DispatchFailure::Provider {
        status: None,
        message: error.to_string(),
    }
}

// the lookup error names the variable and never its value
pub(super) fn lookup_failure(error: &SecretLookupError) -> DispatchFailure {
    DispatchFailure::Provider {
        status: None,
        message: error.to_string(),
    }
}

pub(super) fn dispatch_encode(error: &serde_json::Error) -> DispatchFailure {
    DispatchFailure::Provider {
        status: None,
        message: error.to_string(),
    }
}

pub(super) fn failure(error: &TranscriptionError<DispatchFailure>) -> AudioFailure {
    let message = error.to_string();
    let exception = if let TranscriptionError::Params(source) = error {
        Some((source.status_code(), "None"))
    } else if let TranscriptionError::Dispatch(source) = error {
        let synthesized =
            matches!(source, DispatchFailure::Http(http) if http.status_code_is_synthesized);
        source
            .status_code()
            .map(|status| match (status, synthesized) {
                (429, false) => (status, "throttling_error"),
                (500, false) => (status, "internal_server_error"),
                _ => (status, ""),
            })
    } else {
        None
    };
    // These exceptions carry a null param, distinct from the fallback for a missing attribute.
    if let Some((status, error_type)) = exception {
        return AudioFailure::Other(Box::new(ProxyException::new(ProxyExceptionInit {
            message,
            error_type: String::from(error_type),
            param: None,
            code: ExceptionCode::Status(i64::from(status)),
            headers: BTreeMap::new(),
            openai_code: None,
            provider_specific_fields: BTreeMap::new(),
        })));
    }
    let status = if matches!(
        error,
        TranscriptionError::Resolution(_) | TranscriptionError::Audio(_)
    ) {
        400
    } else {
        500
    };
    AudioFailure::Other(generic_failure(message, None, None, Some(status), None))
}
