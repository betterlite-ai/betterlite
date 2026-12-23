mod tests;
use super::bridge::{Failure, Responses, scrub_message};
use super::{invalid, provider};
use betterlite_core::api::agents::item::error::ProviderFailure as _;
use betterlite_core::api::interactions::create::error::operation::{
    ClassScope, OperationFailure as _,
};
use betterlite_core::api::interactions::create::{AsyncAnswer, CreateAnswer};
use betterlite_core::api::interactions::streaming::error::{
    InteractionSourceError, InteractionStreamError,
};
use betterlite_core::api::interactions::utils::selection::{
    InteractionConfigs, InteractionsProvider,
};
use betterlite_core::api::responses_handler::error::InteractionsStreamError;
use betterlite_error::dispatch::{DispatchInput, RawException, dispatch};
use betterlite_error::error::ErrorClass;
use betterlite_redact::secret::Redactor;
use betterlite_vertex::studio_interactions::config::GoogleInteractionsConfig;
use betterlite_vertex::studio_interactions::config::error::GoogleInteractionError;
use pyo3::prelude::*;
use pyo3_async_runtimes::tokio::{future_into_py, get_runtime};
use secrecy::SecretString;
use std::sync::Arc;
use tokio::sync::{Mutex, MutexGuard};
use tokio_util::task::TaskTracker;

type Outcome = AsyncAnswer<InteractionConfigs<GoogleInteractionsConfig>, Responses>;
struct Active {
    outcome: Outcome,
    credential: Option<SecretString>,
}
#[pyclass(module = "betterlite._native")]
pub(super) struct NativeInteractionsStream {
    stream: Shared,
    tasks: TaskTracker,
    redactor: Arc<Redactor>,
}
#[cfg_attr(test, mutants::skip)]
pub(super) fn answer(
    outcome: Outcome,
    tasks: TaskTracker,
    redactor: Arc<Redactor>,
    credential: Option<SecretString>,
) -> PyResult<Py<PyAny>> {
    Python::attach(|py| {
        if let CreateAnswer::Complete(response) = outcome {
            let text = serde_json::to_string(&response).map_err(invalid)?;
            return Ok(("response", text).into_pyobject(py)?.into_any().unbind());
        }
        let active = Active {
            outcome,
            credential,
        };
        let stream = Arc::new(Mutex::new(Some(Box::new(active))));
        let handle = Py::new(
            py,
            NativeInteractionsStream {
                stream,
                tasks,
                redactor,
            },
        )?;
        Ok(("stream", handle).into_pyobject(py)?.into_any().unbind())
    })
}
#[pymethods]
impl NativeInteractionsStream {
    #[cfg_attr(test, mutants::skip)]
    fn next_chunk(&self, py: Python<'_>) -> PyResult<Option<String>> {
        let shared = Arc::clone(&self.stream);
        let tasks = self.tasks.clone();
        let redactor = Arc::clone(&self.redactor);
        py.detach(move || get_runtime().block_on(pull(shared, tasks, redactor)))
    }
    #[cfg_attr(test, mutants::skip)]
    fn anext_chunk<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let shared = Arc::clone(&self.stream);
        let tasks = self.tasks.clone();
        future_into_py(py, pull(shared, tasks, Arc::clone(&self.redactor)))
    }
    fn close(&self, py: Python<'_>) {
        let shared = Arc::clone(&self.stream);
        let tasks = self.tasks.clone();
        py.detach(move || {
            get_runtime().block_on(async move {
                finish(shared.lock().await, tasks).await;
            });
        });
    }
    #[cfg_attr(test, mutants::skip)]
    fn aclose<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let shared = Arc::clone(&self.stream);
        let tasks = self.tasks.clone();
        future_into_py(py, async move {
            finish(shared.lock().await, tasks).await;
            Ok(())
        })
    }
}
type Shared = Arc<Mutex<Option<Box<Active>>>>;
async fn finish(mut guard: MutexGuard<'_, Option<Box<Active>>>, tasks: TaskTracker) {
    *guard = None;
    drop(guard);
    tasks.close();
    tasks.wait().await;
}

fn native_class(
    error: &InteractionStreamError<InteractionSourceError, GoogleInteractionError>,
    backend: InteractionsProvider,
    model: &str,
    redactor: &Redactor,
    credential: Option<&SecretString>,
) -> ErrorClass {
    let provider_name = match backend {
        InteractionsProvider::GoogleAiStudio => "gemini",
        InteractionsProvider::VertexAi => "vertex_ai",
    };
    let (message, status_code) = match error {
        InteractionStreamError::Transform { source } => {
            (source.message(), Some(source.status_code()))
        }
        InteractionStreamError::Source { source } => (source.to_string(), None),
        InteractionStreamError::FieldType(field) => (field.to_string(), None),
    };
    let safe_message = scrub_message(message, credential);
    let raw = RawException {
        model: model.to_owned(),
        custom_llm_provider: provider_name.to_owned(),
        error_str: safe_message.clone(),
        status_code,
        status_code_is_synthesized: false,
        message: Some(safe_message),
        body: None,
        exception_type: String::new(),
    };
    dispatch(&DispatchInput::Raw(Box::new(raw)), redactor)
}

fn bridge_error(error: &InteractionsStreamError<Failure>, scope: &ClassScope<'_>) -> PyErr {
    match error {
        InteractionsStreamError::Upstream(failure) => provider(&failure.operation_class(scope)),
        InteractionsStreamError::State(issue) => invalid(issue),
    }
}

#[cfg_attr(test, mutants::skip)]
async fn pull(
    stream: Shared,
    tasks: TaskTracker,
    redactor: Arc<Redactor>,
) -> PyResult<Option<String>> {
    let mut guard = stream.lock().await;
    let Some(active) = guard.as_deref_mut() else {
        return Ok(None);
    };
    let credential = active.credential.as_ref();
    let item = match &mut active.outcome {
        CreateAnswer::Native(source) => source.next_chunk().await.transpose().map_err(|error| {
            let class = native_class(
                &error,
                source.base.config.provider,
                source.base.model.as_deref().unwrap_or_default(),
                &redactor,
                credential,
            );
            provider(&class)
        }),
        CreateAnswer::Bridge(source) => {
            let result = source.next_event().await.transpose();
            let state = &source.state;
            let scope = ClassScope {
                model: &state.model,
                provider: state.custom_llm_provider.as_deref().unwrap_or_default(),
                redactor: &redactor,
                credential,
            };
            result.map_err(|error| bridge_error(&error, &scope))
        }
        CreateAnswer::Complete(_) => return Ok(None),
    };
    if let Ok(Some(event)) = item {
        return serde_json::to_string(&event).map(Some).map_err(invalid);
    }
    finish(guard, tasks).await;
    item.map(|_| None)
}
