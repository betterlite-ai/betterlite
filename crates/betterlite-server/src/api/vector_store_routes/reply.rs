use axum::response::Response;
use betterlite_core::api::vector_store_http_create_read::error::CreateReadError;
use betterlite_core::api::vector_store_http_write::error::{HeaderMap, WriteError};
use betterlite_core::api::vector_store_read::error::{
    VectorStoreReadError, VectorStoreReadFailure,
};
use betterlite_core::api::vector_store_write::error::{
    VectorStoreWriteError, VectorStoreWriteFailure,
};
use betterlite_error::error::ErrorClass;
use betterlite_error::error::details::ResponseDetails;
use betterlite_models::decisions::Json as Field;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::error::GenericError;
use serde_path_to_error::Segment;
use thiserror::Error;

use super::Call;
use super::projection::{self, FailureReply};
use crate::api::responses_read_routes::processor::ProviderFailure;
use crate::api::vector_file_routes::failure::{detail_response, internal_error};
use crate::api::vector_search_routes::router_port::generic_failure;
use crate::pre_call::route_type::RouteType;
use crate::pre_call::step_port::PreCallOutput;
use crate::sse_error_frames::ErrorFields;

#[derive(Debug, Error)]
pub(super) enum Failure {
    #[error("invalid vector store field: {field}")]
    InvalidField {
        field: String,
        #[source]
        source: serde_path_to_error::Error<serde_json::Error>,
    },
    #[error("{0} must be a string")]
    RequiredString(&'static str),
    #[error("provider resolution is unavailable")]
    Unavailable,
    #[error(transparent)]
    Read(#[from] VectorStoreReadFailure),
    #[error(transparent)]
    Write(#[from] VectorStoreWriteFailure),
}

impl From<serde_path_to_error::Error<serde_json::Error>> for Failure {
    fn from(source: serde_path_to_error::Error<serde_json::Error>) -> Self {
        let field = source
            .path()
            .iter()
            .find_map(|part| match part {
                Segment::Map { key } => Some(key.as_str()),
                Segment::Seq { .. } | Segment::Enum { .. } | Segment::Unknown => None,
            })
            .unwrap_or("request")
            .to_owned();
        Self::InvalidField { field, source }
    }
}

impl From<Failure> for GenericError {
    fn from(error: Failure) -> Self {
        match error {
            Failure::RequiredString(_) | Failure::InvalidField { .. } => {
                let details = ResponseDetails::for_provider(error.to_string(), None, "");
                Self::from(ErrorClass::BadRequest(Box::new(details)))
            }
            Failure::Unavailable => Self::from(plain_error(&error.to_string())),
            Failure::Read(read) => {
                let headers = if let VectorStoreReadError::Read(CreateReadError::Write(
                    WriteError::Provider(provider),
                )) = &read.error
                {
                    Some(&provider.headers)
                } else {
                    None
                };
                generic_failure(read.class, headers)
            }
            Failure::Write(write) => {
                let headers = if let VectorStoreWriteError::Write(WriteError::Provider(provider)) =
                    &write.error
                {
                    Some(&provider.headers)
                } else {
                    None
                };
                generic_failure(write.class, headers)
            }
        }
    }
}

pub(super) enum Reply {
    Direct(Result<Field, Failure>),
    Routed(Result<Field, GenericError>),
}

impl Reply {
    pub(super) fn respond(
        self,
        call: &Call<'_>,
        route: RouteType,
        prepared: &PreCallOutput,
    ) -> Response {
        let (error, routed) = match self {
            Self::Direct(Ok(body)) | Self::Routed(Ok(body)) => {
                return projection::success(call.state, call.key, route, prepared, body);
            }
            Self::Direct(Err(
                error @ (Failure::RequiredString(_) | Failure::InvalidField { .. }),
            )) => {
                return detail_response(400, &error.to_string());
            }
            Self::Direct(Err(Failure::Unavailable)) => return internal_error(),
            Self::Direct(Err(error @ (Failure::Read(_) | Failure::Write(_)))) => {
                (GenericError::from(error), false)
            }
            Self::Routed(Err(error)) => (error, true),
        };
        let mut provider = ProviderFailure::from_class(&error.class());
        provider.message = if routed {
            let redactor = &call.state.server.executor.redactor;
            redactor.redact_string(&provider.message)
        } else {
            "the vector store provider request failed".to_owned()
        };
        failed(call, prepared, &provider, error)
    }
}

fn failed(
    call: &Call<'_>,
    prepared: &PreCallOutput,
    provider: &ProviderFailure,
    error: GenericError,
) -> Response {
    let reply = FailureReply {
        state: call.state,
        key: call.key,
        id: &prepared.logging.litellm_call_id,
    };
    let headers: Option<HeaderMap> = match error {
        GenericError::Failed(failure) => failure.response_headers.map(|headers| {
            headers
                .0
                .into_iter()
                .map(|(name, value)| (name, Field::Text(value)))
                .collect()
        }),
        GenericError::UnknownCallType(_) => None,
    };
    projection::error_response(
        &reply,
        call.request,
        provider,
        headers.as_ref(),
        ErrorFields::new(),
    )
}
