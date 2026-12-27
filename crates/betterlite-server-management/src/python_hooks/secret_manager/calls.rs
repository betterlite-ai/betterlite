use std::collections::BTreeMap;
use std::io;

use betterlite_pyhost::call_error::{CallError, PythonError};
use betterlite_pyhost::instance_loader::local_file::load_module_file;
use betterlite_pyhost::json_values::{JsonObject, JsonValue, to_object};
use betterlite_secret_managers::custom_interface::{
    CustomOperationFailure, CustomParams, CustomSecretError, CustomSecretOperation,
};
use pyo3::exceptions::PyTypeError;
use pyo3::types::{PyAnyMethods as _, PyDict, PyDictMethods as _, PyTypeMethods as _};
use pyo3::{Bound, IntoPyObjectExt as _, Py, PyAny, PyErr, PyResult, Python};
use secrecy::SecretString;

const CUSTOM_MANAGER_MODULE: &str = "betterlite.integrations.custom_secret_manager";
const CUSTOM_MANAGER_CLASS: &str = "CustomSecretManager";

pub(super) type PreparedAsyncCall = (Py<PyAny>, BTreeMap<String, Py<PyAny>>);

pub(super) fn load_manager_class(
    py: Python<'_>,
    location: &str,
    class_name: &str,
) -> PyResult<(Py<PyAny>, bool)> {
    let module = load_module_file(py, class_name, location)?;
    let class = module.getattr(class_name)?;
    let base = py
        .import(CUSTOM_MANAGER_MODULE)?
        .getattr(CUSTOM_MANAGER_CLASS)?;
    let is_subclass = py
        .import("builtins")?
        .getattr("issubclass")?
        .call1((&class, &base))?
        .extract::<bool>()?;
    Ok((class.unbind(), is_subclass))
}

pub(super) fn instantiate_manager(
    py: Python<'_>,
    class: &Py<PyAny>,
) -> PyResult<(Py<PyAny>, String)> {
    let object = class.bind(py).call0()?.unbind();
    let name = object
        .bind(py)
        .getattr("secret_manager_name")?
        .extract::<String>()?;
    Ok((object, name))
}

pub(super) fn prepare_async_call(
    py: Python<'_>,
    object: &Py<PyAny>,
    secret_name: &str,
    optional_params: &JsonValue,
) -> PyResult<PreparedAsyncCall> {
    let method = object.bind(py).getattr("async_read_secret")?;
    let mut keywords: BTreeMap<String, Py<PyAny>> = BTreeMap::new();
    keywords.insert(
        "secret_name".to_owned(),
        secret_name.into_bound_py_any(py)?.unbind(),
    );
    keywords.insert(
        "optional_params".to_owned(),
        to_object(py, optional_params)?.unbind(),
    );
    Ok((method.unbind(), keywords))
}

pub(super) fn sync_read_in_hooks(
    py: Python<'_>,
    object: &Bound<'_, PyAny>,
    secret_name: &str,
    optional_params: &JsonValue,
) -> PyResult<Option<SecretString>> {
    let keywords = PyDict::new(py);
    keywords.set_item("secret_name", secret_name)?;
    keywords.set_item("optional_params", to_object(py, optional_params)?)?;
    let returned = object
        .getattr("sync_read_secret")?
        .call((), Some(&keywords))?;
    decode_secret_answer("sync_read_secret", &returned)
}

pub(super) fn decode_secret_answer(
    method: &str,
    returned: &Bound<'_, PyAny>,
) -> PyResult<Option<SecretString>> {
    if returned.is_none() {
        return Ok(None);
    }
    if let Ok(text) = returned.extract::<String>() {
        return Ok(Some(SecretString::from(text)));
    }
    let type_name = returned
        .get_type()
        .name()
        .and_then(|name| name.extract::<String>())
        .unwrap_or_default();
    Err(PyTypeError::new_err(format!(
        "{method} returned {type_name}, expected str or None"
    )))
}

pub(super) fn decode_async_answer(
    py: Python<'_>,
    returned: &Py<PyAny>,
) -> Result<Option<SecretString>, CustomSecretError> {
    decode_secret_answer("async_read_secret", returned.bind(py))
        .map_err(|error| operation_failure(py, CustomSecretOperation::AsyncRead, &error))
}

pub(super) fn optional_params_json(optional_params: Option<&CustomParams>) -> JsonValue {
    optional_params.map_or(JsonValue::Null, |params| {
        JsonValue::Object(
            params
                .iter()
                .map(|(name, value)| (name.clone(), JsonValue::from(value)))
                .collect::<JsonObject>(),
        )
    })
}

pub(super) fn operation_failure(
    py: Python<'_>,
    operation: CustomSecretOperation,
    error: &PyErr,
) -> CustomSecretError {
    let failure = PythonError::from_pyerr(py, error);
    CustomSecretError::Operation(CustomOperationFailure {
        operation,
        exception_type: failure.type_name,
        message: failure.message,
    })
}

pub(super) fn call_error(operation: CustomSecretOperation, error: CallError) -> CustomSecretError {
    match error {
        CallError::Python(source) => CustomSecretError::Operation(CustomOperationFailure {
            operation,
            exception_type: source.type_name,
            message: source.message,
        }),
        other @ (CallError::TimedOut { .. } | CallError::Value(_) | CallError::Work(_)) => {
            CustomSecretError::Host {
                operation,
                source: io::Error::other(other),
            }
        }
    }
}
