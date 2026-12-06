use std::fmt::Write as _;

use betterlite_config::sections::settings::settings_rules::JsonValue;
use betterlite_config::ui_settings::{ALLOWED_UI_SETTINGS_FIELDS, UiSettingsDict};
use serde::Serialize;
use serde_json::error::Category;
use thiserror::Error;

use crate::ui_settings_state::decode::{StoredUiSettingsError, decode_stored_ui_settings};
use crate::ui_settings_state::record::{UiSettingErrorKind, UiSettingsError};

// FastAPI's RequestValidationError over dict[str, object], after public_validation_errors
#[derive(Debug, Error, PartialEq, Eq)]
pub enum PatchBodyError {
    #[error("Field required")]
    Missing,
    #[error("JSON decode error")]
    JsonInvalid { position: usize },
    #[error("Input should be a valid dictionary")]
    NotAnObject,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum LocationPart {
    Field(&'static str),
    Index(usize),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ValidationIssue {
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub loc: Vec<LocationPart>,
    pub msg: &'static str,
}

impl PatchBodyError {
    #[must_use]
    pub fn issue(&self) -> ValidationIssue {
        let location = vec![LocationPart::Field("body")];
        match self {
            Self::Missing => ValidationIssue {
                kind: "missing",
                loc: location,
                msg: "Field required",
            },
            Self::JsonInvalid { position } => ValidationIssue {
                kind: "json_invalid",
                loc: vec![LocationPart::Field("body"), LocationPart::Index(*position)],
                msg: "JSON decode error",
            },
            Self::NotAnObject => ValidationIssue {
                kind: "dict_type",
                loc: location,
                msg: "Input should be a valid dictionary",
            },
        }
    }
}

// decode_ui_settings_patch: the handler reads a JSON object and leaves field typing to pydantic.
pub fn decode_ui_settings_patch(bytes: &[u8]) -> Result<UiSettingsDict, PatchBodyError> {
    if bytes.is_empty() {
        return Err(PatchBodyError::Missing);
    }
    let value: JsonValue =
        serde_json::from_slice(bytes).map_err(|error| PatchBodyError::JsonInvalid {
            position: json_error_position(bytes, &error),
        })?;
    match value {
        JsonValue::Object(entries) => Ok(entries.into_iter().collect()),
        JsonValue::Null
        | JsonValue::Bool(_)
        | JsonValue::Number(_)
        | JsonValue::String(_)
        | JsonValue::Array(_) => Err(PatchBodyError::NotAnObject),
    }
}

pub fn decode_stored_row(stored: Option<String>) -> Result<UiSettingsDict, StoredUiSettingsError> {
    match stored {
        None => Ok(UiSettingsDict::new()),
        // LiteLLM's `or "{}"` turns an empty JSON string into the empty settings
        Some(text) if text == "\"\"" => Ok(UiSettingsDict::new()),
        Some(text) => decode_stored_ui_settings(text.as_bytes()),
    }
}

// LiteLLM filters the stored and returned row to ALLOWED_UI_SETTINGS_FIELDS, so an unknown key never leaves.
#[must_use]
pub fn allowlisted(settings: &UiSettingsDict) -> UiSettingsDict {
    settings
        .iter()
        .filter(|(key, _)| ALLOWED_UI_SETTINGS_FIELDS.contains(&key.as_str()))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

#[must_use]
pub fn validation_issue(error: &UiSettingsError) -> ValidationIssue {
    let (kind, msg) = match error.kind {
        UiSettingErrorKind::BoolParsing => (
            "bool_parsing",
            "Input should be a valid boolean, unable to interpret input",
        ),
        UiSettingErrorKind::BoolType => ("bool_type", "Input should be a valid boolean"),
        UiSettingErrorKind::ListType => ("list_type", "Input should be a valid list"),
        UiSettingErrorKind::StringType => ("string_type", "Input should be a valid string"),
        UiSettingErrorKind::IsInstanceOf => {
            ("is_instance_of", "Input should be an instance of Sequence")
        }
        UiSettingErrorKind::SequenceStr => (
            "sequence_str",
            "'str' instances are not allowed as a Sequence value",
        ),
    };
    let mut loc = vec![LocationPart::Field(error.field)];
    if let Some(index) = error.index {
        loc.push(LocationPart::Index(index));
    }
    ValidationIssue { kind, loc, msg }
}

// Python's json.JSONDecodeError.pos, which serde reports as a line and a one-based byte column:
// an unfinished document points past its last line, and an offending character points at itself.
fn json_error_position(bytes: &[u8], error: &serde_json::Error) -> usize {
    let offset = match error.classify() {
        Category::Eof => error.column(),
        Category::Syntax | Category::Data | Category::Io => error.column().saturating_sub(1),
    };
    let Ok(text) = std::str::from_utf8(bytes) else {
        return offset;
    };
    let mut line = 1;
    let mut line_start = 0;
    for (index, byte) in bytes.iter().enumerate() {
        if line == error.line() {
            break;
        }
        if *byte == b'\n' {
            line = line.saturating_add(1);
            line_start = index.saturating_add(1);
        }
    }
    let target = line_start.saturating_add(offset).min(bytes.len());
    match text.get(..target) {
        Some(prefix) => prefix.chars().count(),
        None => offset,
    }
}

// The HTTPException detail renders Python's list repr of the sorted names.
#[must_use]
pub fn list_repr(names: &[String]) -> String {
    let rendered: Vec<String> = names.iter().map(|name| quoted_name(name)).collect();
    format!("[{}]", rendered.join(", "))
}

fn quoted_name(name: &str) -> String {
    let quote = if name.contains('\'') && !name.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut rendered = String::with_capacity(name.len().saturating_add(2));
    rendered.push(quote);
    for character in name.chars() {
        match character {
            '\\' => rendered.push_str("\\\\"),
            '\n' => rendered.push_str("\\n"),
            '\r' => rendered.push_str("\\r"),
            '\t' => rendered.push_str("\\t"),
            escaped if escaped == quote => {
                rendered.push('\\');
                rendered.push(escaped);
            }
            control if control.is_control() => {
                let _ignored = write!(rendered, "\\x{:02x}", u32::from(control));
            }
            plain => rendered.push(plain),
        }
    }
    rendered.push(quote);
    rendered
}
