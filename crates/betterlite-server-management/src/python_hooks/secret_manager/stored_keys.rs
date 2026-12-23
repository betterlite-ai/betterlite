use betterlite_pyhost::call_error::CallError;
use betterlite_pyhost::callable_handle::CallableHandle;
use betterlite_pyhost::json_values::{JsonObject, JsonValue};
use betterlite_secret_managers::custom_interface::{
    CustomOperationFailure, CustomSecretError, CustomSecretOperation,
};
use betterlite_secret_managers::secret_contracts::options::{
    DeleteOptions, SecretOptions, SecretRotation, SecretWrite,
};
use betterlite_secret_managers::secret_contracts::stored_keys::error::StoredKeyError;
use betterlite_secret_managers::secret_contracts::stored_keys::{StoredKeyMap, StoredKeyWriter};
use betterlite_secret_managers::secret_contracts::{RotationError, SecretFuture};
use pyo3::Bound;
use pyo3::types::PyAnyMethods as _;
use secrecy::SecretString;

use self::keywords::{named_keywords, rotate_keywords, write_keywords};
use super::PythonSecretManager;
use super::calls::{call_error, operation_failure};

fn invalid_answer(
    operation: CustomSecretOperation,
    method: &str,
    answer: &JsonValue,
    expected: &str,
) -> CustomSecretError {
    let type_name = match answer {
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
    };
    CustomSecretError::Operation(CustomOperationFailure {
        operation,
        exception_type: String::from("TypeError"),
        message: format!("{method} returned {type_name}, expected {expected}"),
    })
}

fn answer_error(operation: CustomSecretOperation, error: CallError) -> CustomSecretError {
    match error {
        CallError::Value(source) => CustomSecretError::Operation(CustomOperationFailure {
            operation,
            exception_type: String::from("TypeError"),
            message: source.to_string(),
        }),
        other @ (CallError::TimedOut { .. } | CallError::Python(_) | CallError::Work(_)) => {
            call_error(operation, other)
        }
    }
}

async fn call_custom_method(
    manager: &PythonSecretManager,
    operation: CustomSecretOperation,
    method: &str,
    keywords: JsonObject,
) -> Result<JsonValue, CustomSecretError> {
    let function = manager.host.attach(|py| {
        manager
            .object
            .bind(py)
            .getattr(method)
            .map(Bound::unbind)
            .map_err(|error| operation_failure(py, operation, &error))
    })?;
    let handle = CallableHandle::new(&manager.host, function)
        .map_err(|error| answer_error(operation, error))?;
    handle
        .call(
            &manager.host,
            &manager.tracker,
            manager.deadline,
            Vec::new(),
            keywords,
        )
        .await
        .map_err(|error| answer_error(operation, error))
}

fn read_answer(
    operation: CustomSecretOperation,
    method: &str,
    answer: JsonValue,
) -> Result<Option<SecretString>, CustomSecretError> {
    let JsonValue::String(text) = match answer {
        JsonValue::Null => return Ok(None),
        JsonValue::String(text) => text,
        other @ (JsonValue::Bool(_)
        | JsonValue::Number(_)
        | JsonValue::Array(_)
        | JsonValue::Object(_)) => {
            return Err(invalid_answer(operation, method, &other, "str or None"));
        }
    };
    Ok(Some(SecretString::from(text)))
}

fn map_answer(
    operation: CustomSecretOperation,
    method: &str,
    answer: JsonValue,
) -> Result<StoredKeyMap, CustomSecretError> {
    match answer {
        JsonValue::Object(map) => Ok(map),
        other @ (JsonValue::Null
        | JsonValue::Bool(_)
        | JsonValue::Number(_)
        | JsonValue::String(_)
        | JsonValue::Array(_)) => Err(invalid_answer(operation, method, &other, "dict")),
    }
}

enum Call<'borrowed> {
    Read(&'borrowed str, SecretOptions<'borrowed, StoredKeyMap>),
    Write(SecretWrite<'borrowed, StoredKeyMap>),
    Delete(&'borrowed str, DeleteOptions<'borrowed, StoredKeyMap>),
    Rotate(SecretRotation<'borrowed, StoredKeyMap>),
}

async fn run<T>(
    manager: &PythonSecretManager,
    request: Call<'_>,
    decode: fn(CustomSecretOperation, &str, JsonValue) -> Result<T, CustomSecretError>,
) -> Result<T, StoredKeyError> {
    let (operation, method, keywords) = match request {
        Call::Read(name, options) => (
            CustomSecretOperation::AsyncRead,
            "async_read_secret",
            named_keywords(name, options.optional_params),
        ),
        Call::Write(write) => (
            CustomSecretOperation::AsyncWrite,
            "async_write_secret",
            write_keywords(&write),
        ),
        // LiteLLM omits recovery_window_in_days so the class's own default applies
        Call::Delete(name, options) => (
            CustomSecretOperation::AsyncDelete,
            "async_delete_secret",
            named_keywords(name, options.operation.optional_params),
        ),
        Call::Rotate(rotation) => (
            CustomSecretOperation::AsyncRotate,
            "async_rotate_secret",
            rotate_keywords(&rotation),
        ),
    };
    let answer = call_custom_method(manager, operation, method, keywords)
        .await
        .map_err(StoredKeyError::Custom)?;
    decode(operation, method, answer).map_err(StoredKeyError::Custom)
}

async fn read_request(
    manager: &PythonSecretManager,
    name: &str,
    options: SecretOptions<'_, StoredKeyMap>,
) -> Result<Option<SecretString>, StoredKeyError> {
    run(manager, Call::Read(name, options), read_answer).await
}

async fn write_request(
    manager: &PythonSecretManager,
    write: SecretWrite<'_, StoredKeyMap>,
) -> Result<StoredKeyMap, StoredKeyError> {
    run(manager, Call::Write(write), map_answer).await
}

async fn delete_request(
    manager: &PythonSecretManager,
    name: &str,
    options: DeleteOptions<'_, StoredKeyMap>,
) -> Result<StoredKeyMap, StoredKeyError> {
    run(manager, Call::Delete(name, options), map_answer).await
}

async fn rotate_request(
    manager: &PythonSecretManager,
    rotation: SecretRotation<'_, StoredKeyMap>,
) -> Result<StoredKeyMap, RotationError<StoredKeyError>> {
    run(manager, Call::Rotate(rotation), map_answer)
        .await
        .map_err(|source| RotationError::Operation { source })
}

impl StoredKeyWriter for PythonSecretManager {
    fn async_read_secret<'borrowed>(
        &'borrowed self,
        secret_name: &'borrowed str,
        options: SecretOptions<'borrowed, StoredKeyMap>,
    ) -> SecretFuture<'borrowed, Option<SecretString>, StoredKeyError> {
        Box::pin(read_request(self, secret_name, options))
    }

    fn async_write_secret<'borrowed>(
        &'borrowed self,
        write: SecretWrite<'borrowed, StoredKeyMap>,
    ) -> SecretFuture<'borrowed, StoredKeyMap, StoredKeyError> {
        Box::pin(write_request(self, write))
    }

    fn async_delete_secret<'borrowed>(
        &'borrowed self,
        secret_name: &'borrowed str,
        options: DeleteOptions<'borrowed, StoredKeyMap>,
    ) -> SecretFuture<'borrowed, StoredKeyMap, StoredKeyError> {
        Box::pin(delete_request(self, secret_name, options))
    }

    fn async_rotate_secret<'borrowed>(
        &'borrowed self,
        rotation: SecretRotation<'borrowed, StoredKeyMap>,
    ) -> SecretFuture<'borrowed, StoredKeyMap, RotationError<StoredKeyError>> {
        Box::pin(rotate_request(self, rotation))
    }
}

mod keywords;
mod tests;
