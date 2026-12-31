use std::collections::BTreeMap;
use std::error::Error;
use std::io;
use std::sync::Arc;

use betterlite_pyhost::json_values::JsonValue;
use betterlite_secret_managers::custom_interface::{
    CustomOperationFailure, CustomParams, CustomSecretError, CustomSecretFuture,
    CustomSecretManager, CustomSecretOperation,
};
use pyo3::types::{PyAnyMethods as _, PyDict, PyDictMethods as _};
use pyo3::{Bound, Py, PyAny, PyResult, Python};
use secrecy::SecretString;
use tokio::runtime::Handle;

use super::clients::{answer_text, raised};
use super::error::UserManagerError;

const SYNC_READ: &str = "sync_read_secret";
const ASYNC_READ: &str = "async_read_secret";

// an instance of the package's CustomSecretManager, read with the settings' model_dump as its optional_params
pub(crate) struct PythonCustomManager {
    pub(crate) object: Arc<Py<PyAny>>,
    pub(crate) name: String,
}

impl CustomSecretManager for PythonCustomManager {
    fn secret_manager_name(&self) -> &str {
        &self.name
    }

    fn async_read_secret<'borrowed>(
        &'borrowed self,
        secret_name: &'borrowed str,
        optional_params: Option<&'borrowed CustomParams>,
    ) -> CustomSecretFuture<'borrowed, Option<SecretString>> {
        let object = Arc::clone(&self.object);
        let name = secret_name.to_owned();
        let params_text = params_json(CustomSecretOperation::AsyncRead, optional_params);
        Box::pin(async move {
            let params = params_text?;
            let runtime = Handle::try_current()
                .map_err(|source| host_failure(CustomSecretOperation::AsyncRead, source))?;
            let read = runtime.spawn_blocking(move || {
                Python::attach(|py| {
                    let coroutine = read_call(py, object.bind(py), ASYNC_READ, &name, params);
                    let answer = coroutine
                        .and_then(|pending| py.import("asyncio")?.call_method1("run", (pending,)));
                    answer_text(ASYNC_READ, &raised(py, ASYNC_READ, answer)?)
                })
            });
            read.await
                .map_err(|source| host_failure(CustomSecretOperation::AsyncRead, source))?
                .map_err(|error| custom_failure(CustomSecretOperation::AsyncRead, error))
        })
    }

    // the dispatch already runs this read on the blocking pool, so it takes the GIL on the calling thread
    fn sync_read_secret(
        &self,
        secret_name: &str,
        optional_params: Option<&CustomParams>,
    ) -> Result<Option<SecretString>, CustomSecretError> {
        let params = params_json(CustomSecretOperation::SyncRead, optional_params)?;
        Python::attach(|py| {
            let answer = read_call(py, self.object.bind(py), SYNC_READ, secret_name, params);
            answer_text(SYNC_READ, &raised(py, SYNC_READ, answer)?)
        })
        .map_err(|error| custom_failure(CustomSecretOperation::SyncRead, error))
    }
}

fn read_call<'py>(
    py: Python<'py>,
    object: &Bound<'py, PyAny>,
    method: &'static str,
    secret_name: &str,
    params: Option<String>,
) -> PyResult<Bound<'py, PyAny>> {
    let keywords = PyDict::new(py);
    keywords.set_item("secret_name", secret_name)?;
    let loaded = match params {
        Some(text) => py.import("json")?.call_method1("loads", (text,))?,
        None => py.None().into_bound(py),
    };
    keywords.set_item("optional_params", loaded)?;
    object.call_method(method, (), Some(&keywords))
}

// B10461's conversion, then json.loads on the Python side
fn params_json(
    operation: CustomSecretOperation,
    optional_params: Option<&CustomParams>,
) -> Result<Option<String>, CustomSecretError> {
    let Some(params) = optional_params else {
        return Ok(None);
    };
    let entries: BTreeMap<&str, JsonValue> = params
        .iter()
        .map(|(name, value)| (name.as_str(), JsonValue::from(value)))
        .collect();
    serde_json::to_string(&entries)
        .map(Some)
        .map_err(|source| host_failure(operation, source))
}

fn host_failure<Source>(operation: CustomSecretOperation, source: Source) -> CustomSecretError
where
    Source: Error + Send + Sync + 'static,
{
    CustomSecretError::Host {
        operation,
        source: io::Error::other(source),
    }
}

fn custom_failure(operation: CustomSecretOperation, error: UserManagerError) -> CustomSecretError {
    match error {
        UserManagerError::Raised { method: _, source } => {
            CustomSecretError::Operation(CustomOperationFailure {
                operation,
                exception_type: source.type_name,
                message: source.message,
            })
        }
        other @ (UserManagerError::Attribute { .. }
        | UserManagerError::System { .. }
        | UserManagerError::Settings { .. }
        | UserManagerError::Client { .. }
        | UserManagerError::Answer { .. }) => host_failure(operation, other),
    }
}
