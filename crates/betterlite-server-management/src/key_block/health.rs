use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use serde::Serialize;

use super::error::KeyBlockError;
use super::ports::CallbackVarDecryptor;

pub const HEALTH_MODEL: &str = "openai/litellm-key-health-test";
pub const HEALTH_MESSAGE: &str =
    "Hello, this is a test from litellm /key/health. No LLM API call was made for this";
pub const HEALTH_MOCK_RESPONSE: &str = "test response";
pub const HEALTH_WAIT_SECONDS: u64 = 2;

// KeyHealthResponse: the key verdict and, when logging ran, its callback status
#[derive(Debug, Clone, Serialize)]
pub struct KeyHealthResponse {
    pub key: &'static str,
    pub logging_callbacks: Option<LoggingCallbackStatus>,
}

#[derive(Debug, Clone, Serialize)]
pub struct LoggingCallbackStatus {
    pub callbacks: Vec<JsonValue>,
    pub status: &'static str,
    pub details: String,
}

// the literal mock completion data test_key_logging builds, plus the key's decrypted logging list
pub struct HealthProbeRequest<'request> {
    pub model: &'static str,
    pub message: &'static str,
    pub mock_response: &'static str,
    pub logging: &'request JsonValue,
}

// B1137/B1103 preparation, then B004/B012's mock completion with the key's callbacks attached
#[async_trait]
pub trait HealthProbe: Send + Sync {
    async fn probe(&self, request: &HealthProbeRequest<'_>) -> Result<(), String>;
}

// the root ERROR capture StreamHandler; the real proxy has no capture layer to install into
pub trait HealthCapture: Send + Sync {
    fn begin(&self) -> Box<dyn HealthCaptureHandle>;
}

pub trait HealthCaptureHandle: Send + Sync {
    fn errors(&self) -> String;
    fn detach(&self);
}

// asyncio.sleep(2) for the batched callbacks
#[async_trait]
pub trait HealthTimer: Send + Sync {
    async fn wait(&self, seconds: u64);
}

pub struct HealthDependencies<'deps> {
    pub decryptor: &'deps dyn CallbackVarDecryptor,
    pub capture: &'deps dyn HealthCapture,
    pub probe: &'deps dyn HealthProbe,
    pub timer: &'deps dyn HealthTimer,
}

// key_health: metadata gate, decrypt, test_key_logging, then the healthy/unhealthy envelope
pub async fn key_health(
    metadata: &JsonValue,
    deps: &HealthDependencies<'_>,
) -> Result<KeyHealthResponse, KeyBlockError> {
    if logging_metadata(metadata).is_none() {
        return Ok(healthy_without_logging());
    }
    let decrypted = deps.decryptor.decrypt(metadata).await;
    let Some(logging) = decrypted.get("logging") else {
        return Err(health_failed(String::from("'logging'")));
    };
    let callbacks = callback_names(logging).map_err(health_failed)?;
    let handle = deps.capture.begin();
    let request = HealthProbeRequest {
        model: HEALTH_MODEL,
        message: HEALTH_MESSAGE,
        mock_response: HEALTH_MOCK_RESPONSE,
        logging,
    };
    if let Err(error) = deps.probe.probe(&request).await {
        // the source leaks its handler here; the deviation detaches it on every path
        handle.detach();
        let details = format!("Logging test failed: {error}");
        return Ok(unhealthy(callbacks, redacted_details(&details, logging)));
    }
    deps.timer.wait(HEALTH_WAIT_SECONDS).await;
    let log_contents = handle.errors();
    handle.detach();
    if log_contents.is_empty() {
        let details = format!(
            "No logger exceptions triggered, system is healthy. Manually check if logs were sent to {} ",
            python_list_repr(&callbacks)
        );
        return Ok(healthy(callbacks, redacted_details(&details, logging)));
    }
    let details = format!("Logger exceptions triggered, system is unhealthy: {log_contents}");
    Ok(unhealthy(callbacks, redacted_details(&details, logging)))
}

fn health_failed(message: String) -> KeyBlockError {
    KeyBlockError::HealthFailed { message }
}

fn healthy_without_logging() -> KeyHealthResponse {
    KeyHealthResponse {
        key: "healthy",
        logging_callbacks: None,
    }
}

fn healthy(callbacks: Vec<JsonValue>, details: String) -> KeyHealthResponse {
    KeyHealthResponse {
        key: "healthy",
        logging_callbacks: Some(LoggingCallbackStatus {
            callbacks,
            status: "healthy",
            details,
        }),
    }
}

fn unhealthy(callbacks: Vec<JsonValue>, details: String) -> KeyHealthResponse {
    KeyHealthResponse {
        key: "unhealthy",
        logging_callbacks: Some(LoggingCallbackStatus {
            callbacks,
            status: "unhealthy",
            details,
        }),
    }
}

// `if key_metadata and "logging" in key_metadata`: an empty object is falsy and skips the check
fn logging_metadata(metadata: &JsonValue) -> Option<()> {
    let JsonValue::Object(fields) = metadata else {
        return None;
    };
    if fields.is_empty() || !fields.contains_key("logging") {
        return None;
    }
    Some(())
}

// for callback in key_logging: callback.get("callback_name") is not None, in source order
fn callback_names(logging: &JsonValue) -> Result<Vec<JsonValue>, String> {
    let JsonValue::Array(entries) = logging else {
        return Err(not_iterable(logging));
    };
    let mut names = Vec::with_capacity(entries.len());
    for entry in entries {
        let JsonValue::Object(fields) = entry else {
            return Err(format!(
                "'{}' object has no attribute 'get'",
                python_type_name(entry)
            ));
        };
        match fields.get("callback_name") {
            Some(JsonValue::Null) | None => {
                return Err(String::from("callback_name is required in key_logging"));
            }
            Some(name) => names.push(name.clone()),
        }
    }
    Ok(names)
}

fn not_iterable(value: &JsonValue) -> String {
    match value {
        JsonValue::Object(_) | JsonValue::String(_) => {
            String::from("'str' object has no attribute 'get'")
        }
        JsonValue::Null | JsonValue::Bool(_) | JsonValue::Number(_) | JsonValue::Array(_) => {
            format!("'{}' object is not iterable", python_type_name(value))
        }
    }
}

fn python_type_name(value: &JsonValue) -> &'static str {
    match value {
        JsonValue::Null => "NoneType",
        JsonValue::Bool(_) => "bool",
        JsonValue::Number(number) => {
            if number.is_i64() || number.is_u64() {
                "int"
            } else {
                "float"
            }
        }
        JsonValue::String(_) => "str",
        JsonValue::Array(_) => "list",
        JsonValue::Object(_) => "dict",
    }
}

// Python's repr of the list of callback names, which the source interpolates into the details
pub fn python_list_repr(values: &[JsonValue]) -> String {
    let rendered: Vec<String> = values.iter().map(python_repr).collect();
    format!("[{}]", rendered.join(", "))
}

fn python_repr(value: &JsonValue) -> String {
    match value {
        JsonValue::Null => String::from("None"),
        JsonValue::Bool(true) => String::from("True"),
        JsonValue::Bool(false) => String::from("False"),
        JsonValue::Number(number) => number.to_string(),
        JsonValue::String(text) => python_string_repr(text),
        JsonValue::Array(items) => python_list_repr(items),
        JsonValue::Object(fields) => {
            let entries: Vec<String> = fields
                .iter()
                .map(|(key, item)| format!("{}: {}", python_string_repr(key), python_repr(item)))
                .collect();
            format!("{{{}}}", entries.join(", "))
        }
    }
}

fn python_string_repr(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::with_capacity(text.len() + 2);
    out.push(quote);
    for character in text.chars() {
        match character {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            current if current == quote => {
                out.push('\\');
                out.push(current);
            }
            current if (current as u32) < 0x20 || current as u32 == 0x7f => {
                out.push_str(&format!("\\x{:02x}", current as u32));
            }
            current => out.push(current),
        }
    }
    out.push(quote);
    out
}

// the source writes exception text verbatim; credential values from callback_vars are masked
fn redacted_details(details: &str, logging: &JsonValue) -> String {
    let mut redacted = details.to_owned();
    for secret in callback_var_values(logging) {
        redacted = redacted.replace(secret.as_str(), "REDACTED");
    }
    match Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH) {
        Ok(redactor) => redactor.redact_string(redacted.as_str()),
        Err(_error) => redacted,
    }
}

fn callback_var_values(logging: &JsonValue) -> Vec<String> {
    let JsonValue::Array(entries) = logging else {
        return Vec::new();
    };
    let mut values = Vec::new();
    for entry in entries {
        let JsonValue::Object(fields) = entry else {
            continue;
        };
        let Some(callback_vars) = fields.get("callback_vars").and_then(JsonValue::as_object) else {
            continue;
        };
        for value in callback_vars.values() {
            if let JsonValue::String(text) = value
                && !text.is_empty()
            {
                values.push(text.clone());
            }
        }
    }
    values
}
