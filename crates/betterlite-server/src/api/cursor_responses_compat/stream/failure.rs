use std::sync::{Mutex, PoisonError};

use betterlite_core::api::decisions_send::error::visible_message;
use betterlite_core::api::messages_stream_split::errors::{
    StreamFailure as EventFailure, error_status_and_message,
};
use betterlite_core::api::response_chat_dispatch::error::BridgeStreamError;
use betterlite_core::api::responses_stream_primitives::error_fields::StreamErrorObject;
use betterlite_core::api::responses_stream_primitives::failure::{
    map_stream_error_to_exception, mid_stream_fallback_eligible,
};
use betterlite_error::envelope::WireField;
use betterlite_error::error::ErrorClass;
use betterlite_error::error::metadata::ErrorMetadata;
use betterlite_error::facts::ErrorCode;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

use super::Translation;
use crate::sse_data_generator::types::{FailureKind, FailureParam, FailureType, StreamFailure};

pub(super) fn event(body: &JsonObject, context: &Translation) -> Option<StreamFailure> {
    let Some(Json::Text(kind)) = body.get("type") else {
        return None;
    };
    let error = match kind.as_str() {
        "error" => body.get("error"),
        "response.failed" => {
            if let Some(Json::Object(response)) = body.get("response") {
                response.get("error")
            } else {
                None
            }
        }
        _ => return None,
    };
    let empty = JsonObject::new();
    let fields = if let Some(Json::Object(mapping)) = error {
        mapping
    } else {
        &empty
    };
    let class = map_stream_error_to_exception(
        StreamErrorObject::Mapping(fields),
        &context.model,
        &context.provider,
        &context.executor.redactor,
    );
    Some(from_exception(&class))
}

fn from_exception(class: &ErrorClass) -> StreamFailure {
    let metadata = class.metadata();
    let status = metadata.status_code;
    let message = visible_message(class);
    if mid_stream_fallback_eligible(class, Some(status)) {
        return StreamFailure {
            message: format!("litellm.MidStreamFallbackError: {message}"),
            error_type: FailureType::Null,
            param: FailureParam::Null,
            status_code: Some(status),
            code: None,
            body: None,
            kind: FailureKind::Other,
        };
    }
    mapped(message, metadata)
}

fn mapped(message: String, metadata: ErrorMetadata) -> StreamFailure {
    let error_type = match metadata.error_type {
        WireField::Missing(_) => FailureType::Missing,
        WireField::Null => FailureType::Null,
        WireField::Text(text) => FailureType::Text(text),
    };
    let param = match metadata.param {
        WireField::Missing(_) => FailureParam::Missing,
        WireField::Null => FailureParam::Null,
        WireField::Text(text) => FailureParam::Text(text),
    };
    StreamFailure {
        message,
        error_type,
        param,
        status_code: Some(metadata.status_code),
        code: metadata
            .openai_code
            .map(|code| Box::new(ErrorCode::Text(code))),
        body: None,
        kind: FailureKind::Other,
    }
}

// B080 marks transport errors with a missing type and null param. APIConnectionError exposes both as null.
pub(super) fn record(
    slot: &Mutex<Option<StreamFailure>>,
    mut error: StreamFailure,
) -> EventFailure {
    if let (FailureKind::Other, FailureType::Missing, FailureParam::Null) =
        (&error.kind, &error.error_type, &error.param)
    {
        error.error_type = FailureType::Null;
    }
    let report = EventFailure::Reported {
        status_code: error.status_code.unwrap_or(500),
        message: error.message.clone(),
    };
    *slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(error);
    report
}

pub(super) fn translated(
    slot: &Mutex<Option<StreamFailure>>,
    error: BridgeStreamError,
) -> StreamFailure {
    let upstream = slot.lock().unwrap_or_else(PoisonError::into_inner).take();
    if let Some(failure) = upstream {
        return failure;
    }
    let (status, message) = error_status_and_message(&EventFailure::from(error));
    StreamFailure {
        message,
        error_type: FailureType::Missing,
        param: FailureParam::Missing,
        status_code: Some(status),
        code: None,
        body: None,
        kind: FailureKind::Other,
    }
}
