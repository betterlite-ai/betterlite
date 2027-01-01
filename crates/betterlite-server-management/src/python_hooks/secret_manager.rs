use std::future::{Future, ready};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use betterlite_pyhost::blocking_work::WorkTracker;
use betterlite_pyhost::call_error::{CallError, PythonError};
use betterlite_pyhost::callable_handle::CallableHandle;
use betterlite_pyhost::host::PythonHost;
use betterlite_pyhost::json_values::JsonValue;
use betterlite_secret_managers::custom_interface::{
    CustomParams, CustomSecretError, CustomSecretFuture, CustomSecretManager, CustomSecretOperation,
};
use betterlite_secret_managers::custom_loader::{
    CustomSecretManagerRuntime, load_custom_secret_manager,
};
use futures_util::FutureExt as _;
use futures_util::future::Either;
use pyo3::{Py, PyAny, PyResult, Python};
use secrecy::SecretString;
use tokio::time::Instant;

use self::calls::{
    PreparedAsyncCall, call_error, decode_async_answer, instantiate_manager, load_manager_class,
    operation_failure, optional_params_json, prepare_async_call, sync_read_in_hooks,
};
use super::deadline::HOOK_DEADLINE;
use super::{HooksError, HooksRuntime, PythonHooks, StartClaim};

mod calls;
mod stored_keys;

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
    pub const fn new(host: PythonHost, tracker: Arc<WorkTracker>, deadline: Duration) -> Self {
        Self {
            host,
            tracker,
            deadline,
            class: None,
        }
    }

    fn run<T, F>(&self, body: F) -> Result<T, PythonManagerRuntimeError>
    where
        F: for<'py> FnOnce(Python<'py>) -> PyResult<T>,
    {
        self.host.attach(|py| {
            body(py).map_err(|error| {
                PythonManagerRuntimeError::Python(PythonError::from_pyerr(py, &error))
            })
        })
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
        let loaded = self.run(|py| load_manager_class(py, location, class_name))?;
        self.class = Some(loaded.0);
        Ok(loaded.1)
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
        let (object, name) = self.run(|py| instantiate_manager(py, class))?;
        Ok(PythonSecretManager {
            object: Arc::new(object),
            name,
            host: self.host.clone(),
            tracker: Arc::clone(&self.tracker),
            deadline: self.deadline,
        })
    }
}

pub struct PythonSecretManager {
    pub object: Arc<Py<PyAny>>,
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
        Box::pin(self.read(secret_name, params, self.deadline))
    }

    fn sync_read_secret(
        &self,
        secret_name: &str,
        optional_params: Option<&CustomParams>,
    ) -> Result<Option<SecretString>, CustomSecretError> {
        let params = optional_params_json(optional_params);
        self.host.attach(|py| {
            sync_read_in_hooks(py, self.object.bind(py), secret_name, &params).map_err(|error| {
                operation_failure(py, CustomSecretOperation::ReadSynchronously, &error)
            })
        })
    }
}

impl PythonSecretManager {
    async fn read(
        &self,
        secret_name: &str,
        params: JsonValue,
        budget: Duration,
    ) -> Result<Option<SecretString>, CustomSecretError> {
        let started = Instant::now();
        let object = Arc::clone(&self.object);
        let host = self.host.clone();
        let tracker = Arc::clone(&self.tracker);
        let name = secret_name.to_owned();
        let operation = CustomSecretOperation::AsyncRead;
        let worker_error = |error| call_error(operation, CallError::Work(error));
        let call = self
            .tracker
            .run(&self.host, budget, move |py| {
                let prepared = prepare_async_call(py, &object, &name, &params)
                    .map_err(|error| operation_failure(py, operation, &error))?;
                begin_call(host, tracker, prepared, started, budget)
            })
            .await
            .map_err(worker_error)??;
        let returned = call.await.map_err(|error| call_error(operation, error))?;
        let remaining = budget.saturating_sub(started.elapsed());
        self.tracker
            .run(&self.host, remaining, move |py| {
                decode_async_answer(py, &returned)
            })
            .await
            .map_err(worker_error)?
    }
}

fn begin_call(
    host: PythonHost,
    tracker: Arc<WorkTracker>,
    (method, keywords): PreparedAsyncCall,
    started: Instant,
    budget: Duration,
) -> Result<impl Future<Output = Result<Py<PyAny>, CallError>>, CustomSecretError> {
    let failure = |error| call_error(CustomSecretOperation::AsyncRead, error);
    let handle = CallableHandle::new(&host, method).map_err(failure)?;
    let remaining = budget.saturating_sub(started.elapsed());
    if remaining.is_zero() {
        return Err(failure(CallError::TimedOut { after: budget }));
    }
    // call_raw clones its Python callable on first poll. Keep that GIL acquisition on this worker.
    let mut pending = Box::pin(async move {
        handle
            .call_raw(&host, &tracker, remaining, Vec::new(), keywords)
            .await
    });
    Ok(match pending.as_mut().now_or_never() {
        Some(result) => Either::Left(ready(result)),
        None => Either::Right(pending),
    })
}

pub fn load_secret_manager(
    hooks: &PythonHooks,
    config_file_path: Option<&Path>,
    class_path: Option<&str>,
) -> Result<PythonSecretManager, HooksError> {
    let runtime = ensure_runtime(hooks)?;
    let mut python_runtime = PythonManagerRuntime::new(
        runtime.host.clone(),
        Arc::clone(&runtime.tracker),
        HOOK_DEADLINE,
    );
    load_custom_secret_manager(config_file_path, class_path, &mut python_runtime)
        .map_err(|source| HooksError::SecretManager { source })
}

fn ensure_runtime(hooks: &PythonHooks) -> Result<&HooksRuntime, HooksError> {
    if let Some(existing) = hooks.inner.get() {
        return Ok(existing);
    }
    let Some(_claim) = StartClaim::acquire(&hooks.starting) else {
        return Err(HooksError::RuntimeStarting);
    };
    if let Some(installed) = hooks.inner.get() {
        return Ok(installed);
    }
    let host = PythonHost::start(&hooks.host_config())
        .map_err(|source| HooksError::Interpreter { source })?;
    let runtime = hooks.runtime_with_host(host);
    match hooks.inner.set(runtime) {
        Ok(()) => hooks.inner.get().ok_or(HooksError::RuntimeStarting),
        Err(_runtime) => {
            if let Some(started) = hooks.inner.get() {
                return Ok(started);
            }
            Err(HooksError::RuntimeStarting)
        }
    }
}

mod tests;
