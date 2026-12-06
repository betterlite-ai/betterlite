use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use thiserror::Error;

pub const MAX_CALLBACK_LOG_RECORDS: usize = 1000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallbackLogStatus {
    Success,
    Failure,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CallbackLogRecord {
    pub status: CallbackLogStatus,
    pub standard_logging_payload: IndexMap<String, Json>,
    pub error: Option<String>,
}

// The batch is decoded by hand so every field error names the record it came from, the way Pydantic does.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum CallbackLogsError {
    #[error("the request body is not valid JSON")]
    Json,
    #[error("the request body must be a JSON object")]
    RootShape,
    #[error("the records field is required")]
    MissingRecords,
    #[error("the records field must be a list")]
    RecordsShape,
    #[error("the batch holds {count} records, over the {MAX_CALLBACK_LOG_RECORDS}-record limit")]
    TooMany { count: usize },
    #[error("record {index} is not a JSON object")]
    RecordShape { index: usize },
    #[error("{message}")]
    Field { kind: &'static str, message: String },
}

impl CallbackLogsError {
    // public_validation_errors keeps Pydantic's type for the rejected value.
    #[must_use]
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::Json => "json_invalid",
            Self::RootShape | Self::RecordShape { .. } => "dict_type",
            Self::MissingRecords => "missing",
            Self::RecordsShape => "list_type",
            Self::TooMany { .. } => "too_long",
            Self::Field { kind, .. } => *kind,
        }
    }
}

#[must_use]
pub fn decode_callback_logs(body: &[u8]) -> Result<Vec<CallbackLogRecord>, CallbackLogsError> {
    let document: Json = serde_json::from_slice(body).map_err(|_source| CallbackLogsError::Json)?;
    let Json::Object(root) = document else {
        return Err(CallbackLogsError::RootShape);
    };
    let Some(records) = root.get("records") else {
        return Err(CallbackLogsError::MissingRecords);
    };
    let Json::List(items) = records else {
        return Err(CallbackLogsError::RecordsShape);
    };
    if items.len() > MAX_CALLBACK_LOG_RECORDS {
        return Err(CallbackLogsError::TooMany { count: items.len() });
    }
    items
        .iter()
        .enumerate()
        .map(|(index, item)| decode_record(index, item))
        .collect()
}

fn invalid(index: usize, field: &str, kind: &'static str, message: &str) -> CallbackLogsError {
    CallbackLogsError::Field {
        kind,
        message: format!("record {index}: {field} {message}"),
    }
}

fn decode_record(index: usize, item: &Json) -> Result<CallbackLogRecord, CallbackLogsError> {
    let Json::Object(fields) = item else {
        return Err(CallbackLogsError::RecordShape { index });
    };
    let Some(raw_status) = fields.get("status") else {
        return Err(invalid(index, "status", "missing", "Field required"));
    };
    let status = match raw_status {
        Json::Text(text) if text == "success" => CallbackLogStatus::Success,
        Json::Text(text) if text == "failure" => CallbackLogStatus::Failure,
        _ => {
            return Err(invalid(
                index,
                "status",
                "literal_error",
                "Input should be 'success' or 'failure'",
            ));
        }
    };
    let Some(raw_payload) = fields.get("standard_logging_payload") else {
        return Err(invalid(
            index,
            "standard_logging_payload",
            "missing",
            "Field required",
        ));
    };
    let standard_logging_payload = match raw_payload {
        Json::Object(payload) => payload.clone(),
        _ => {
            return Err(invalid(
                index,
                "standard_logging_payload",
                "dict_type",
                "Input should be a valid dictionary or object",
            ));
        }
    };
    let error = match fields.get("error") {
        None | Some(Json::Null) => None,
        Some(Json::Text(text)) => Some(text.clone()),
        Some(_) => {
            return Err(invalid(
                index,
                "error",
                "string_type",
                "Input should be a valid string",
            ));
        }
    };
    Ok(CallbackLogRecord {
        status,
        standard_logging_payload,
        error,
    })
}
