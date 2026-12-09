use std::fmt::Write as _;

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

// the mock completion's failure, carrying the text the unhealthy details show
#[derive(Debug, thiserror::Error)]
pub enum HealthProbeError {
    #[error("{message}")]
    Failed { message: String },
}

// B1137/B1103 preparation, then B004/B012's mock completion with the key's callbacks attached
#[async_trait]
pub trait HealthProbe: Send + Sync {
    async fn probe(&self, request: &HealthProbeRequest<'_>) -> Result<(), HealthProbeError>;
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
        return Err(KeyBlockError::HealthFailed {
            message: String::from("'logging'"),
        });
    };
    let callbacks = callback_names(logging)?;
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
        let details = redacted_details(&format!("Logging test failed: {error}"), logging);
        return Ok(health_response("unhealthy", callbacks, details));
    }
    deps.timer.wait(HEALTH_WAIT_SECONDS).await;
    let log_contents = handle.errors();
    handle.detach();
    if log_contents.is_empty() {
        let names: Vec<String> = callbacks.iter().map(json_display).collect();
        let sent_to = names.join(", ");
        let healthy_details = format!(
            "No logger exceptions triggered, system is healthy. Manually check if logs were sent to [{sent_to}] "
        );
        let shown = redacted_details(&healthy_details, logging);
        return Ok(health_response("healthy", callbacks, shown));
    }
    let details = format!("Logger exceptions triggered, system is unhealthy: {log_contents}");
    let shown = redacted_details(&details, logging);
    Ok(health_response("unhealthy", callbacks, shown))
}

const fn healthy_without_logging() -> KeyHealthResponse {
    KeyHealthResponse {
        key: "healthy",
        logging_callbacks: None,
    }
}

const fn health_response(
    verdict: &'static str,
    callbacks: Vec<JsonValue>,
    details: String,
) -> KeyHealthResponse {
    KeyHealthResponse {
        key: verdict,
        logging_callbacks: Some(LoggingCallbackStatus {
            callbacks,
            status: verdict,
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
fn callback_names(logging: &JsonValue) -> Result<Vec<JsonValue>, KeyBlockError> {
    let JsonValue::Array(entries) = logging else {
        return if iterates_nothing(logging) {
            Ok(Vec::new())
        } else {
            Err(KeyBlockError::HealthFailed {
                message: not_iterable(logging),
            })
        };
    };
    let mut names = Vec::with_capacity(entries.len());
    for entry in entries {
        let JsonValue::Object(fields) = entry else {
            return Err(KeyBlockError::HealthFailed {
                message: format!("'{}' object has no attribute 'get'", json_type_name(entry)),
            });
        };
        match fields.get("callback_name") {
            Some(JsonValue::Null) | None => {
                return Err(KeyBlockError::HealthFailed {
                    message: String::from("callback_name is required in key_logging"),
                });
            }
            Some(name) => names.push(name.clone()),
        }
    }
    Ok(names)
}

// `for callback in key_logging` over an empty dict or string runs zero times
fn iterates_nothing(logging: &JsonValue) -> bool {
    match logging {
        JsonValue::Object(fields) => fields.is_empty(),
        JsonValue::String(text) => text.is_empty(),
        JsonValue::Null | JsonValue::Bool(_) | JsonValue::Number(_) | JsonValue::Array(_) => false,
    }
}

fn not_iterable(value: &JsonValue) -> String {
    match value {
        JsonValue::Object(_) | JsonValue::String(_) => {
            String::from("'str' object has no attribute 'get'")
        }
        JsonValue::Null | JsonValue::Bool(_) | JsonValue::Number(_) | JsonValue::Array(_) => {
            format!("'{}' object is not iterable", json_type_name(value))
        }
    }
}

fn json_type_name(value: &JsonValue) -> &'static str {
    if matches!(value, JsonValue::Null) {
        return "NoneType";
    }
    if let JsonValue::Bool(_) = value {
        return "bool";
    }
    if let JsonValue::Number(number) = value {
        return if number.is_i64() || number.is_u64() {
            "int"
        } else {
            "float"
        };
    }
    if let JsonValue::String(_) = value {
        return "str";
    }
    if let JsonValue::Array(_) = value {
        return "list";
    }
    "dict"
}

// the list text the source's f-string interpolates into the details
fn json_display(value: &JsonValue) -> String {
    match value {
        JsonValue::Null => String::from("None"),
        JsonValue::Bool(true) => String::from("True"),
        JsonValue::Bool(false) => String::from("False"),
        JsonValue::Number(number) => number.to_string(),
        JsonValue::String(text) => string_display(text),
        JsonValue::Array(items) => {
            let names: Vec<String> = items.iter().map(json_display).collect();
            let joined = names.join(", ");
            format!("[{joined}]")
        }
        JsonValue::Object(fields) => {
            let entries: Vec<String> = fields
                .iter()
                .map(|(key, item)| format!("{}: {}", string_display(key), json_display(item)))
                .collect();
            format!("{{{}}}", entries.join(", "))
        }
    }
}

fn string_display(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::with_capacity(text.len().saturating_add(2));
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
            current if u32::from(current) < 0x20 || u32::from(current) == 0x7f => {
                let _ignored = write!(out, "\\x{:02x}", u32::from(current));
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
