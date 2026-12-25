use betterlite_config::sections::settings::JsonValue;
use betterlite_error::envelope::WireField;
use betterlite_logging::analytics::python::{number_text, repr};
use betterlite_openai::thread_runs::error::ThreadRunsError;

use super::ExceptionView;

const STREAM_ERROR_FALLBACK: &str = "An error occurred during streaming";
const CONNECTION_ERROR: &str = "Connection error.";
const TIMEOUT_ERROR: &str = "Request timed out.";

// The openai SDK exception the run generator's iterator raised, as its attributes reach getattr.
pub(crate) fn provider_exception(error: &ThreadRunsError) -> ExceptionView {
    match error {
        ThreadRunsError::Status(status, body) => status_exception(*status, body),
        ThreadRunsError::ProviderError { body } => stream_error_exception(body),
        // APITimeoutError and APIConnectionError carry the SDK's fixed messages and no attributes
        ThreadRunsError::Timeout => connection_view(TIMEOUT_ERROR),
        ThreadRunsError::Transport(_) => connection_view(CONNECTION_ERROR),
        // the remaining failures are the decoder's own plain exceptions
        ThreadRunsError::MissingApiKey
        | ThreadRunsError::BaseUrl(_)
        | ThreadRunsError::Header(_)
        | ThreadRunsError::EmptyThreadId
        | ThreadRunsError::EmptyRunId
        | ThreadRunsError::DotSegment(_)
        | ThreadRunsError::Malformed(_)
        | ThreadRunsError::Truncated(_)
        | ThreadRunsError::Shape(_)
        | ThreadRunsError::PollAfter(_)
        | ThreadRunsError::StreamTooLarge => ExceptionView::plain(error.to_string()),
    }
}

fn connection_view(message: &str) -> ExceptionView {
    ExceptionView {
        message: message.to_owned(),
        error_type: WireField::Null,
        param: WireField::Null,
        code: WireField::Null,
        status: None,
        detail: None,
    }
}

// openai's _make_status_error_from_response: str(e) is "Error code: {status} - {str(body)}"
fn status_exception(status: u16, body: &[u8]) -> ExceptionView {
    match serde_json::from_slice::<JsonValue>(body) {
        Ok(value) => {
            let (error_type, param, code) = sdk_attributes(&value);
            ExceptionView {
                message: format!("Error code: {status} - {}", value_text(&value)),
                error_type,
                param,
                code,
                status: Some(status),
                detail: None,
            }
        }
        Err(_error) => {
            let text = String::from_utf8(body.to_vec()).unwrap_or_default();
            let trimmed = text.trim();
            let message = if trimmed.is_empty() {
                format!("Error code: {status}")
            } else {
                trimmed.to_owned()
            };
            ExceptionView {
                message,
                error_type: WireField::Null,
                param: WireField::Null,
                code: WireField::Null,
                status: Some(status),
                detail: None,
            }
        }
    }
}

// openai's APIError with body=data["error"]: a mapping fills code, param and type, anything else leaves all three null
fn stream_error_exception(body: &[u8]) -> ExceptionView {
    let value = serde_json::from_slice::<JsonValue>(body).unwrap_or(JsonValue::Null);
    let message = match &value {
        JsonValue::Object(fields) => match fields.get("message") {
            Some(JsonValue::String(text)) if !text.is_empty() => text.clone(),
            _ => String::from(STREAM_ERROR_FALLBACK),
        },
        JsonValue::Null
        | JsonValue::Bool(_)
        | JsonValue::Number(_)
        | JsonValue::String(_)
        | JsonValue::Array(_) => String::from(STREAM_ERROR_FALLBACK),
    };
    let (error_type, param, code) = object_attributes(&value);
    ExceptionView {
        message,
        error_type,
        param,
        code,
        status: None,
        detail: None,
    }
}

// f"{body}" calls str(): a string is bare and every other JSON value is its own text
fn value_text(value: &JsonValue) -> String {
    match value {
        JsonValue::String(text) => text.clone(),
        JsonValue::Bool(flag) => String::from(if *flag { "True" } else { "False" }),
        JsonValue::Number(number) => number_text(number),
        JsonValue::Null => String::from("None"),
        JsonValue::Array(_) | JsonValue::Object(_) => repr(value).unwrap_or_default(),
    }
}

// _make_status_error unwraps a top-level "error" key before APIError reads its attributes
fn sdk_attributes(value: &JsonValue) -> (WireField, WireField, WireField) {
    match value {
        JsonValue::Object(fields) => {
            let data = fields.get("error").unwrap_or(value);
            object_attributes(data)
        }
        JsonValue::Null
        | JsonValue::Bool(_)
        | JsonValue::Number(_)
        | JsonValue::String(_)
        | JsonValue::Array(_) => (WireField::Null, WireField::Null, WireField::Null),
    }
}

fn object_attributes(value: &JsonValue) -> (WireField, WireField, WireField) {
    let JsonValue::Object(fields) = value else {
        return (WireField::Null, WireField::Null, WireField::Null);
    };
    let text = |name: &str| match fields.get(name) {
        Some(JsonValue::String(field)) => WireField::Text(field.clone()),
        _ => WireField::Null,
    };
    // ProxyException stringifies a numeric code too
    let code = match fields.get("code") {
        Some(JsonValue::String(field)) => WireField::Text(field.clone()),
        Some(JsonValue::Number(number)) => WireField::Text(number_text(number)),
        _ => WireField::Null,
    };
    (text("type"), text("param"), code)
}
