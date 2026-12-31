use std::collections::BTreeMap;
use std::future::Future;
use std::io;
use std::pin::Pin;

use betterlite_pyhost::json_values::{JsonObject, JsonValue};
use secrecy::SecretString;

pub type CustomSecretFuture<'borrowed, T> =
    Pin<Box<dyn Future<Output = Result<T, CustomSecretError>> + Send + 'borrowed>>;

pub type CustomParams = BTreeMap<String, CustomValue>;
pub type CustomResponse = BTreeMap<String, CustomValue>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CustomValue {
    Null,
    Bool(bool),
    Integer(i64),
    Number(String),
    String(String),
    Array(Vec<Self>),
    Object(BTreeMap<String, Self>),
}

impl From<&CustomValue> for JsonValue {
    fn from(value: &CustomValue) -> Self {
        match value {
            CustomValue::Null => Self::Null,
            CustomValue::Bool(flag) => Self::Bool(*flag),
            CustomValue::Integer(number) => Self::from(*number),
            CustomValue::Number(text) => serde_json::from_str::<Self>(text)
                .ok()
                .filter(Self::is_number)
                .unwrap_or_else(|| Self::String(text.clone())),
            CustomValue::String(text) => Self::String(text.clone()),
            CustomValue::Array(items) => Self::Array(items.iter().map(Self::from).collect()),
            CustomValue::Object(entries) => Self::Object(
                entries
                    .iter()
                    .map(|(name, item)| (name.clone(), Self::from(item)))
                    .collect(),
            ),
        }
    }
}

// a KeyManagementSettings model_dump, read back into the values a custom manager's optional_params carry
impl From<JsonValue> for CustomValue {
    fn from(value: JsonValue) -> Self {
        match value {
            JsonValue::Null => Self::Null,
            JsonValue::Bool(flag) => Self::Bool(flag),
            JsonValue::Number(number) => number
                .as_i64()
                .map_or_else(|| Self::Number(number.to_string()), Self::Integer),
            JsonValue::String(text) => Self::String(text),
            JsonValue::Array(items) => Self::Array(items.into_iter().map(Self::from).collect()),
            JsonValue::Object(entries) => Self::Object(
                entries
                    .into_iter()
                    .map(|(name, item)| (name, Self::from(item)))
                    .collect(),
            ),
        }
    }
}

// the optional_params a custom manager's read receives: the settings' model_dump, or None without settings
#[must_use]
pub fn optional_params_json(optional_params: Option<&CustomParams>) -> JsonValue {
    optional_params.map_or(JsonValue::Null, |params| {
        JsonValue::Object(
            params
                .iter()
                .map(|(name, value)| (name.clone(), JsonValue::from(value)))
                .collect::<JsonObject>(),
        )
    })
}

#[derive(Debug)]
pub struct CustomSecretWrite<'borrowed> {
    pub secret_name: &'borrowed str,
    pub secret_value: &'borrowed SecretString,
    pub description: Option<&'borrowed str>,
    pub optional_params: Option<&'borrowed CustomParams>,
    pub tags: Option<&'borrowed CustomValue>,
}

#[derive(Debug, thiserror::Error)]
pub enum CustomSecretError {
    #[error("operation is not implemented for {manager}; override {method}() to add support")]
    NotImplemented {
        manager: String,
        method: &'static str,
    },
    #[error("custom secret manager operation failed")]
    Operation(#[source] CustomOperationFailure),
    #[error("custom secret manager host call failed")]
    Host {
        operation: CustomSecretOperation,
        #[source]
        source: io::Error,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CustomSecretOperation {
    AsyncRead,
    SyncRead,
    AsyncWrite,
    AsyncDelete,
    AsyncRotate,
}

#[derive(Debug, thiserror::Error)]
#[error("{operation:?} raised {exception_type}: {message}")]
pub struct CustomOperationFailure {
    pub operation: CustomSecretOperation,
    pub exception_type: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomSecretManagerName(pub String);

impl From<Option<&str>> for CustomSecretManagerName {
    fn from(manager_name: Option<&str>) -> Self {
        manager_name.map_or_else(
            || Self("custom_secret_manager".to_owned()),
            |provided_name| Self(provided_name.to_owned()),
        )
    }
}

pub trait CustomSecretManager: Send + Sync {
    fn secret_manager_name(&self) -> &str;

    fn async_read_secret<'borrowed>(
        &'borrowed self,
        secret_name: &'borrowed str,
        optional_params: Option<&'borrowed CustomParams>,
    ) -> CustomSecretFuture<'borrowed, Option<SecretString>>;

    fn sync_read_secret(
        &self,
        secret_name: &str,
        optional_params: Option<&CustomParams>,
    ) -> Result<Option<SecretString>, CustomSecretError>;

    fn async_write_secret<'borrowed>(
        &'borrowed self,
        _write: CustomSecretWrite<'borrowed>,
    ) -> CustomSecretFuture<'borrowed, CustomResponse> {
        let manager = self.secret_manager_name().to_owned();
        Box::pin(async move {
            Err(CustomSecretError::NotImplemented {
                manager,
                method: "async_write_secret",
            })
        })
    }

    fn async_delete_secret<'borrowed>(
        &'borrowed self,
        _secret_name: &'borrowed str,
        _recovery_window_in_days: Option<u32>,
        _optional_params: Option<&'borrowed CustomParams>,
    ) -> CustomSecretFuture<'borrowed, CustomResponse> {
        let manager = self.secret_manager_name().to_owned();
        Box::pin(async move {
            Err(CustomSecretError::NotImplemented {
                manager,
                method: "async_delete_secret",
            })
        })
    }
}

#[path = "custom_interface/tests.rs"]
mod tests;
