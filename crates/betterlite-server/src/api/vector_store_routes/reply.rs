use axum::response::Response;
use betterlite_core::api::vector_store_http_create_read::error::CreateReadError;
use betterlite_core::api::vector_store_http_write::error::{HeaderMap, WriteError};
use betterlite_core::api::vector_store_read::error::{
    VectorStoreReadError, VectorStoreReadFailure,
};
use betterlite_core::api::vector_store_write::error::{
    VectorStoreWriteError, VectorStoreWriteFailure,
};
use betterlite_error::envelope::WireField;
use betterlite_error::error::ErrorClass;
use betterlite_models::decisions::Json as Field;
use thiserror::Error;

use super::Call;
use super::projection::{self, FailureReply};
use crate::api::responses_read_routes::processor::ProviderFailure;
use crate::api::vector_file_routes::failure::{detail_response, internal_error};
use crate::pre_call::route_type::RouteType;
use crate::pre_call::step_port::PreCallOutput;
use crate::sse_error_frames::ErrorFields;

#[derive(Debug, Error)]
pub(super) enum Failure {
    #[error("vector_store_id must be a string")]
    MissingId,
    #[error("provider resolution is unavailable")]
    Unavailable,
    #[error(transparent)]
    Read(#[from] VectorStoreReadFailure),
    #[error(transparent)]
    Write(#[from] VectorStoreWriteFailure),
}

pub(super) fn respond(
    call: &Call<'_>,
    route: RouteType,
    prepared: &PreCallOutput,
    result: Result<Field, Failure>,
) -> Response {
    match result {
        Ok(body) => projection::success(call.state, call.key, route, prepared, body),
        Err(Failure::MissingId) => detail_response(400, &Failure::MissingId.to_string()),
        Err(Failure::Unavailable) => internal_error(),
        Err(Failure::Read(error)) => {
            let headers = if let VectorStoreReadError::Read(CreateReadError::Write(
                WriteError::Provider(provider),
            )) = &error.error
            {
                Some(&provider.headers)
            } else {
                None
            };
            sdk_failure(call, prepared, &error.class, headers)
        }
        Err(Failure::Write(error)) => {
            let headers = if let VectorStoreWriteError::Write(WriteError::Provider(provider)) =
                &error.error
            {
                Some(&provider.headers)
            } else {
                None
            };
            sdk_failure(call, prepared, &error.class, headers)
        }
    }
}

fn sdk_failure(
    call: &Call<'_>,
    prepared: &PreCallOutput,
    class: &ErrorClass,
    headers: Option<&HeaderMap>,
) -> Response {
    let reply = FailureReply {
        state: call.state,
        key: call.key,
        id: &prepared.logging.litellm_call_id,
    };
    let facts = class.metadata();
    let provider = ProviderFailure {
        status: facts.status_code,
        message: "the vector store provider request failed".to_owned(),
        error_type: facts.error_type,
        param: facts.param,
        code: facts.openai_code.map_or(WireField::Null, WireField::Text),
    };
    projection::error_response(&reply, call.request, &provider, headers, ErrorFields::new())
}
