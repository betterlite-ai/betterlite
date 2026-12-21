use std::error::Error as StdError;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use betterlite_pyhost::blocking_work::WorkTracker;
use betterlite_pyhost::call_error::PythonError;
use betterlite_pyhost::callable_handle::CallableHandle;
use betterlite_pyhost::host::PythonHost;
use betterlite_pyhost::instance_loader::LoadError;
use betterlite_secret_managers::custom_interface::{
    CustomParams, CustomSecretError, CustomSecretFuture, CustomSecretManager, CustomSecretOperation,
};
use betterlite_secret_managers::custom_loader::{
    CustomSecretManagerRuntime, load_custom_secret_manager,
};
use pyo3::types::PyAnyMethods as _;
use pyo3::{Py, PyAny};
use secrecy::SecretString;

use self::calls::{
    call_error, decode_secret_answer, load_manager_class, operation_failure, optional_params_json,
    prepare_async_call, sync_read_in_python,
};
use super::deadline::HOOK_DEADLINE;
use super::{HooksError, HooksRuntime, PythonHooks, StartClaim, runtime_starting_error};

mod calls;

#[derive(Debug, thiserror::Error)]
pub enum PythonManagerRuntimeError {
    #[error("the custom secret manager module path is not valid UTF-8: {path:?}")]
    PathNotUtf8 { path: PathBuf },
    #[error("the custom secret manager class was not loaded before instantiation")]
    ClassNotLoaded,
    #[error(transparent)]
    Python(#[from] PythonError),
}

pub struct PythonManagerRuntime {
    host: PythonHost,
    tracker: Arc<WorkTracker>,
    deadline: Duration,
    class: Option<Py<PyAny>>,
}

impl PythonManagerRuntime {
    #[must_use]
    pub fn new(host: PythonHost, tracker: Arc<WorkTracker>, deadline: Duration) -> Self {
        Self {
            host,
            tracker,
            deadline,
            class: None,
        }
    }
}

impl CustomSecretManagerRuntime for PythonManagerRuntime {
    type Error = PythonManagerRuntimeError;
    type Manager = PythonSecretManager;

    fn is_custom_subclass(&mut self, module: &Path, class_name: &str) -> Result<bool, Self::Error> {
        let location = module
            .to_str()
            .ok_or_else(|| PythonManagerRuntimeError::PathNotUtf8 {
                path: module.to_path_buf(),
            })?;
        let (class, is_subclass) = self.host.attach(|py| {
            load_manager_class(py, location, class_name).map_err(|error| {
                PythonManagerRuntimeError::Python(PythonError::from_pyerr(py, &error))
            })
        })?;
        self.class = Some(class);
        Ok(is_subclass)
    }

    fn instantiate_without_arguments(
        &mut self,
        _module: &Path,
        _class_name: &str,
    ) -> Result<Self::Manager, Self::Error> {
        let class = self
            .class
            .as_ref()
            .ok_or(PythonManagerRuntimeError::ClassNotLoaded)?;
        let (object, name) = self.host.attach(
            |py| -> Result<(Py<PyAny>, String), PythonManagerRuntimeError> {
                let instance = class.bind(py).call0().map_err(|error| {
                    PythonManagerRuntimeError::Python(PythonError::from_pyerr(py, &error))
                })?;
                let name = instance
                    .getattr("secret_manager_name")
                    .and_then(|value| value.extract::<String>())
                    .map_err(|error| {
                        PythonManagerRuntimeError::Python(PythonError::from_pyerr(py, &error))
                    })?;
                Ok((instance.unbind(), name))
            },
        )?;
        Ok(PythonSecretManager {
            object,
            name,
            host: self.host.clone(),
            tracker: Arc::clone(&self.tracker),
            deadline: self.deadline,
        })
    }
}

pub struct PythonSecretManager {
    pub object: Py<PyAny>,
    pub name: String,
    pub host: PythonHost,
    pub tracker: Arc<WorkTracker>,
    pub deadline: Duration,
}

impl CustomSecretManager for PythonSecretManager {
    fn secret_manager_name(&self) -> &str {
        &self.name
    }

    fn async_read_secret<'borrowed>(
        &'borrowed self,
        secret_name: &'borrowed str,
        optional_params: Option<&'borrowed CustomParams>,
    ) -> CustomSecretFuture<'borrowed, Option<SecretString>> {
        let params = optional_params_json(optional_params);
        let prepared = self.host.attach(|py| {
            prepare_async_call(py, &self.object, secret_name, &params)
                .map_err(|error| operation_failure(py, CustomSecretOperation::AsyncRead, &error))
        });
        Box::pin(async move {
            let (method, keywords) = prepared?;
            let handle = CallableHandle::new(&self.host, method)
                .map_err(|error| call_error(CustomSecretOperation::AsyncRead, error))?;
            let returned = handle
                .call_raw(
                    &self.host,
                    &self.tracker,
                    self.deadline,
                    Vec::new(),
                    keywords,
                )
                .await
                .map_err(|error| call_error(CustomSecretOperation::AsyncRead, error))?;
            self.host.attach(|py| {
                decode_secret_answer("async_read_secret", returned.bind(py)).map_err(|error| {
                    operation_failure(py, CustomSecretOperation::AsyncRead, &error)
                })
            })
        })
    }

    fn sync_read_secret(
        &self,
        secret_name: &str,
        optional_params: Option<&CustomParams>,
    ) -> Result<Option<SecretString>, CustomSecretError> {
        let params = optional_params_json(optional_params);
        self.host.attach(|py| {
            sync_read_in_python(py, self.object.bind(py), secret_name, &params)
                .map_err(|error| operation_failure(py, CustomSecretOperation::SyncRead, &error))
        })
    }
}

impl PythonHooks {
    pub fn load_secret_manager(
        &self,
        config_file_path: Option<&Path>,
        class_path: Option<&str>,
    ) -> Result<PythonSecretManager, HooksError> {
        let runtime = self.ensure_runtime()?;
        let mut python_runtime = PythonManagerRuntime::new(
            runtime.host.clone(),
            Arc::clone(&runtime.tracker),
            HOOK_DEADLINE,
        );
        load_custom_secret_manager(config_file_path, class_path, &mut python_runtime).map_err(
            |error| {
                let source: Box<dyn StdError + Send + Sync> = Box::new(error);
                HooksError::Load {
                    slot: "custom_secret_manager",
                    value: class_path.unwrap_or_default().to_owned(),
                    source: Box::new(LoadError::External(source)),
                }
            },
        )
    }

    fn ensure_runtime(&self) -> Result<&HooksRuntime, HooksError> {
        if let Some(existing) = self.inner.get() {
            return Ok(existing);
        }
        let Some(claim) = StartClaim::acquire(&self.starting) else {
            return Err(runtime_starting_error());
        };
        if let Some(installed) = self.inner.get() {
            return Ok(installed);
        }
        let host = PythonHost::start(&self.host_config())
            .map_err(|source| HooksError::Interpreter { source })?;
        let runtime = self.runtime_with_host(host);
        match self.inner.set(runtime) {
            Ok(()) => self.inner.get().ok_or_else(runtime_starting_error),
            Err(_runtime) => {
                if let Some(started) = self.inner.get() {
                    return Ok(started);
                }
                Err(runtime_starting_error())
            }
        }
    }
}

mod tests;
