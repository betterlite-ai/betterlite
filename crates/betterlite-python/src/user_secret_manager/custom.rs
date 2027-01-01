use std::error::Error;
use std::io;
use std::sync::Arc;

use betterlite_pyhost::json_values::{JsonValue, to_object};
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

#[derive(Clone, Copy)]
enum ReadKind {
    Sync,
    Async,
}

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
        let params = optional_params.cloned();
        Box::pin(async move {
            let runtime = Handle::try_current()
                .map_err(|source| host_failure(CustomSecretOperation::AsyncRead, source))?;
            let read = runtime.spawn_blocking(move || {
                read_answer(&object, ReadKind::Async, &name, params.as_ref())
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
        read_answer(&self.object, ReadKind::Sync, secret_name, optional_params)
            .map_err(|error| custom_failure(CustomSecretOperation::ReadSynchronously, error))
    }
}

fn read_answer(
    object: &Py<PyAny>,
    read: ReadKind,
    secret_name: &str,
    params: Option<&CustomParams>,
) -> Result<Option<SecretString>, UserManagerError> {
    let method = match read {
        ReadKind::Sync => SYNC_READ,
        ReadKind::Async => ASYNC_READ,
    };
    Python::attach(|py| {
        let called = read_call(py, object.bind(py), method, secret_name, params);
        // async_read_secret returns a coroutine, run to its end under its own asyncio loop on this blocking thread
        let answer = match read {
            ReadKind::Sync => called,
            ReadKind::Async => {
                called.and_then(|pending| py.import("asyncio")?.call_method1("run", (pending,)))
            }
        };
        answer_text(method, &raised(py, method, answer)?)
    })
}

fn read_call<'py>(
    py: Python<'py>,
    object: &Bound<'py, PyAny>,
    method: &'static str,
    secret_name: &str,
    params: Option<&CustomParams>,
) -> PyResult<Bound<'py, PyAny>> {
    let keywords = PyDict::new(py);
    keywords.set_item("secret_name", secret_name)?;
    // B10461's conversion of each value, so the manager gets the settings' model_dump as a dict
    let loaded = match params {
        Some(entries) => {
            let fields = PyDict::new(py);
            for (field, value) in entries {
                fields.set_item(field, to_object(py, &JsonValue::from(value))?)?;
            }
            fields.into_any()
        }
        None => py.None().into_bound(py),
    };
    keywords.set_item("optional_params", loaded)?;
    object.call_method(method, (), Some(&keywords))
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
        UserManagerError::Raised { source, .. } => {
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
        | UserManagerError::Answer { .. }
        | UserManagerError::Task { .. }
        | UserManagerError::TaskMissing) => host_failure(operation, other),
    }
}
