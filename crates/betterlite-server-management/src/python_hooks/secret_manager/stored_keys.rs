use betterlite_pyhost::call_error::CallError;
use betterlite_pyhost::callable_handle::CallableHandle;
use betterlite_pyhost::json_values::{JsonObject, JsonValue};
use betterlite_secret_managers::custom_interface::{
    CustomOperationFailure, CustomSecretError, CustomSecretOperation,
};
use betterlite_secret_managers::secret_contracts::options::{
    DeleteOptions, SecretOptions, SecretRotation, SecretTags, SecretWrite,
};
use betterlite_secret_managers::secret_contracts::stored_keys::error::StoredKeyError;
use betterlite_secret_managers::secret_contracts::stored_keys::{StoredKeyMap, StoredKeyWriter};
use betterlite_secret_managers::secret_contracts::{RotationError, SecretFuture};
use pyo3::Bound;
use pyo3::types::PyAnyMethods as _;
use secrecy::{ExposeSecret as _, SecretString};

use super::PythonSecretManager;
use super::calls::{call_error, operation_failure};

fn stored_params(optional_params: Option<&StoredKeyMap>) -> JsonValue {
    match optional_params {
        Some(map) => JsonValue::Object(map.clone()),
        None => JsonValue::Null,
    }
}

fn tags_json(tags: Option<&SecretTags>) -> JsonValue {
    match tags {
        None => JsonValue::Null,
        Some(SecretTags::Mapping(entries)) => JsonValue::Object(
            entries
                .iter()
                .map(|(name, value)| (name.clone(), JsonValue::String(value.clone())))
                .collect(),
        ),
        Some(SecretTags::List(items)) => JsonValue::Array(
            items
                .iter()
                .map(|tag| {
                    let mut entry = JsonObject::new();
                    entry.insert(String::from("Key"), JsonValue::String(tag.key.clone()));
                    entry.insert(String::from("Value"), JsonValue::String(tag.value.clone()));
                    JsonValue::Object(entry)
                })
                .collect(),
        ),
    }
}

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

async fn call_python(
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

fn named_keywords(secret_name: &str, optional_params: Option<&StoredKeyMap>) -> JsonObject {
    let mut keywords = JsonObject::new();
    keywords.insert(
        String::from("secret_name"),
        JsonValue::String(secret_name.to_owned()),
    );
    keywords.insert(
        String::from("optional_params"),
        stored_params(optional_params),
    );
    keywords
}

fn write_keywords(write: &SecretWrite<'_, StoredKeyMap>) -> JsonObject {
    let mut keywords = named_keywords(write.secret_name, write.options.optional_params);
    keywords.insert(
        String::from("secret_value"),
        JsonValue::String(write.secret_value.expose_secret().to_owned()),
    );
    keywords.insert(
        String::from("description"),
        write
            .description
            .map_or(JsonValue::Null, |text| JsonValue::String(text.to_owned())),
    );
    keywords.insert(String::from("tags"), tags_json(write.tags));
    keywords
}

fn rotate_keywords(rotation: &SecretRotation<'_, StoredKeyMap>) -> JsonObject {
    let mut keywords = JsonObject::new();
    keywords.insert(
        String::from("current_secret_name"),
        JsonValue::String(rotation.current_secret_name.to_owned()),
    );
    keywords.insert(
        String::from("new_secret_name"),
        JsonValue::String(rotation.new_secret_name.to_owned()),
    );
    keywords.insert(
        String::from("new_secret_value"),
        JsonValue::String(rotation.new_secret_value.expose_secret().to_owned()),
    );
    keywords.insert(
        String::from("optional_params"),
        stored_params(rotation.options.optional_params),
    );
    keywords
}

fn decode_secret(answer: JsonValue) -> Result<Option<SecretString>, CustomSecretError> {
    match answer {
        JsonValue::Null => Ok(None),
        JsonValue::String(text) => Ok(Some(SecretString::from(text))),
        other @ (JsonValue::Bool(_)
        | JsonValue::Number(_)
        | JsonValue::Array(_)
        | JsonValue::Object(_)) => Err(invalid_answer(
            CustomSecretOperation::AsyncRead,
            "async_read_secret",
            &other,
            "str or None",
        )),
    }
}

fn decode_map(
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

async fn read_secret(
    manager: &PythonSecretManager,
    secret_name: &str,
    options: SecretOptions<'_, StoredKeyMap>,
) -> Result<Option<SecretString>, StoredKeyError> {
    let keywords = named_keywords(secret_name, options.optional_params);
    let answer = call_python(
        manager,
        CustomSecretOperation::AsyncRead,
        "async_read_secret",
        keywords,
    )
    .await
    .map_err(StoredKeyError::Custom)?;
    decode_secret(answer).map_err(StoredKeyError::Custom)
}

async fn write_secret(
    manager: &PythonSecretManager,
    write: SecretWrite<'_, StoredKeyMap>,
) -> Result<StoredKeyMap, StoredKeyError> {
    let keywords = write_keywords(&write);
    let answer = call_python(
        manager,
        CustomSecretOperation::AsyncWrite,
        "async_write_secret",
        keywords,
    )
    .await
    .map_err(StoredKeyError::Custom)?;
    decode_map(
        CustomSecretOperation::AsyncWrite,
        "async_write_secret",
        answer,
    )
    .map_err(StoredKeyError::Custom)
}

async fn delete_secret(
    manager: &PythonSecretManager,
    secret_name: &str,
    options: DeleteOptions<'_, StoredKeyMap>,
) -> Result<StoredKeyMap, StoredKeyError> {
    // LiteLLM omits recovery_window_in_days so the class's own default applies
    let keywords = named_keywords(secret_name, options.operation.optional_params);
    let answer = call_python(
        manager,
        CustomSecretOperation::AsyncDelete,
        "async_delete_secret",
        keywords,
    )
    .await
    .map_err(StoredKeyError::Custom)?;
    decode_map(
        CustomSecretOperation::AsyncDelete,
        "async_delete_secret",
        answer,
    )
    .map_err(StoredKeyError::Custom)
}

async fn rotate_secret(
    manager: &PythonSecretManager,
    rotation: SecretRotation<'_, StoredKeyMap>,
) -> Result<StoredKeyMap, RotationError<StoredKeyError>> {
    let keywords = rotate_keywords(&rotation);
    let answer = call_python(
        manager,
        CustomSecretOperation::AsyncRotate,
        "async_rotate_secret",
        keywords,
    )
    .await
    .map_err(|source| RotationError::Operation {
        source: StoredKeyError::Custom(source),
    })?;
    decode_map(
        CustomSecretOperation::AsyncRotate,
        "async_rotate_secret",
        answer,
    )
    .map_err(|source| RotationError::Operation {
        source: StoredKeyError::Custom(source),
    })
}

impl StoredKeyWriter for PythonSecretManager {
    fn async_read_secret<'borrowed>(
        &'borrowed self,
        secret_name: &'borrowed str,
        options: SecretOptions<'borrowed, StoredKeyMap>,
    ) -> SecretFuture<'borrowed, Option<SecretString>, StoredKeyError> {
        Box::pin(read_secret(self, secret_name, options))
    }

    fn async_write_secret<'borrowed>(
        &'borrowed self,
        write: SecretWrite<'borrowed, StoredKeyMap>,
    ) -> SecretFuture<'borrowed, StoredKeyMap, StoredKeyError> {
        Box::pin(write_secret(self, write))
    }

    fn async_delete_secret<'borrowed>(
        &'borrowed self,
        secret_name: &'borrowed str,
        options: DeleteOptions<'borrowed, StoredKeyMap>,
    ) -> SecretFuture<'borrowed, StoredKeyMap, StoredKeyError> {
        Box::pin(delete_secret(self, secret_name, options))
    }

    fn async_rotate_secret<'borrowed>(
        &'borrowed self,
        rotation: SecretRotation<'borrowed, StoredKeyMap>,
    ) -> SecretFuture<'borrowed, StoredKeyMap, RotationError<StoredKeyError>> {
        Box::pin(rotate_secret(self, rotation))
    }
}

mod tests;
