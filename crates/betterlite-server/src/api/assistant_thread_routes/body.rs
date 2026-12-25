use std::str;

use betterlite_core::api::api_boundaries::{ApiLimitError, ApiLimits};
use betterlite_models::decisions::Json;
use serde_json::error::Category;

use crate::api::assistant_dispatch::body::{AssistantBodyError, decode_assistant_body};

use super::error::CallFailure;

pub(crate) enum BodyFailure {
    Plain(CallFailure),
    Limited(ApiLimitError),
}

// B2489's one strict parse; the two messages the handlers must reproduce are orjson's own.
pub(crate) fn decode(bytes: &[u8], limits: &ApiLimits) -> Result<Json, BodyFailure> {
    decode_assistant_body(bytes, limits).map_err(|error| match error {
        AssistantBodyError::Limits(limit) => BodyFailure::Limited(limit),
        AssistantBodyError::Invalid(source) => {
            BodyFailure::Plain(CallFailure::plain(orjson_message(bytes, &source)))
        }
        AssistantBodyError::NonFiniteNumber => BodyFailure::Plain(CallFailure::plain(
            String::from("unexpected number: line 1 column 1 (char 0)"),
        )),
    })
}

// orjson reports the 0-based byte offset as char and the 1-based one inside its line as column
fn orjson_message(bytes: &[u8], error: &serde_json::Error) -> String {
    if bytes.is_empty() {
        return String::from("Input is a zero-length, empty document: line 1 column 1 (char 0)");
    }
    if str::from_utf8(bytes).is_err() {
        return String::from(
            "str is not valid UTF-8: surrogates not allowed: line 1 column 1 (char 0)",
        );
    }
    let line = error.line();
    let column = error.column();
    let start = line_start(bytes, line);
    if matches!(error.classify(), Category::Eof) {
        // serde counts the bytes consumed, orjson prints the offset one past the last byte
        let position = start.saturating_add(column);
        let eof_column = column.saturating_add(1);
        return format!(
            "unexpected end of data: line {line} column {eof_column} (char {position})"
        );
    }
    let position = start.saturating_add(column).saturating_sub(1);
    let description = detail(&error.to_string());
    format!("{description}: line {line} column {column} (char {position})")
}

fn detail(message: &str) -> &'static str {
    if message.contains("key must be a string") {
        "unexpected character, expected a string key"
    } else if message.contains("expected value") {
        "unexpected character, expected a JSON value"
    } else {
        "unexpected character"
    }
}

// the byte offset where the 1-based error line begins, so char counts from the document start
fn line_start(bytes: &[u8], line: usize) -> usize {
    if line <= 1 {
        return 0;
    }
    let mut start = 0_usize;
    let mut current = 1_usize;
    for (index, byte) in bytes.iter().enumerate() {
        if *byte == b'\n' {
            current = current.saturating_add(1);
            start = index.saturating_add(1);
            if current == line {
                break;
            }
        }
    }
    start
}
