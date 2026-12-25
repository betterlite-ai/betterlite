use std::collections::BTreeMap;

use betterlite_provider::legacy_dispatch::custom::handler::HandlerArguments;
use betterlite_provider::operation::OperationError;
use betterlite_pyhost::call_error::PythonError;
use betterlite_pyhost::hook_object::HookError;
use betterlite_pyhost::host::PythonHost;
use betterlite_pyhost::json_values::{JsonValue, from_object, to_object};
use pyo3::exceptions::PyValueError;
use pyo3::types::{PyAnyMethods as _, PyDict, PyDictMethods as _};
use pyo3::{Bound, Py, PyAny, PyErr, PyResult, Python};
use secrecy::ExposeSecret;
use serde::Serialize;
use serde::de::DeserializeOwned;

use super::failure;

// the betterlite types a handler fills in, as LiteLLM hands it a fresh ModelResponse or EmbeddingResponse
const RESPONSE_MODULE: &str = "betterlite.types.utils";
// litellm._logging.verbose_logger, the logger LiteLLM's print_verbose writes to
const VERBOSE_LOGGER: &str = "LiteLLM";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Arm {
    Chat,
    Embedding,
}

impl Arm {
    const fn response_class(self) -> &'static str {
        match self {
            Self::Chat => "ModelResponse",
            Self::Embedding => "EmbeddingResponse",
        }
    }

    const fn content(self) -> &'static str {
        match self {
            Self::Chat => "messages",
            Self::Embedding => "input",
        }
    }

    const fn async_flag(self) -> &'static str {
        match self {
            Self::Chat => "acompletion",
            Self::Embedding => "aembedding",
        }
    }
}

// main.py L5016-L5033 for chat and L7284-L7295 for embeddings; logging_obj, logger_fn, client and encoding stay None
pub(super) fn keywords(
    py: Python<'_>,
    arguments: &HandlerArguments,
    provider: &str,
    arm: Arm,
) -> PyResult<BTreeMap<String, Py<PyAny>>> {
    let api_key = arguments.api_key.as_ref().map(ExposeSecret::expose_secret);
    let api_base = arguments.api_base.as_deref();
    let kwargs = PyDict::new(py);
    kwargs.set_item("model", &arguments.model)?;
    kwargs.set_item(arm.content(), serialized_object(py, &arguments.content)?)?;
    kwargs.set_item(
        "optional_params",
        serialized_object(py, &arguments.optional_params)?,
    )?;
    kwargs.set_item("api_key", api_key)?;
    kwargs.set_item("api_base", api_base)?;
    kwargs.set_item("timeout", arguments.timeout.as_secs_f64())?;
    kwargs.set_item("logging_obj", py.None())?;
    let logger = py
        .import("logging")?
        .call_method1("getLogger", (VERBOSE_LOGGER,))?;
    kwargs.set_item("print_verbose", logger.getattr("debug")?)?;
    let response_class = py.import(RESPONSE_MODULE)?.getattr(arm.response_class())?;
    kwargs.set_item("model_response", response_class.call0()?)?;
    let litellm_params = PyDict::new(py);
    litellm_params.set_item(arm.async_flag(), true)?;
    litellm_params.set_item("api_key", api_key)?;
    litellm_params.set_item("api_base", api_base)?;
    litellm_params.set_item("custom_llm_provider", provider)?;
    kwargs.set_item("litellm_params", litellm_params)?;
    if arm == Arm::Chat {
        chat_keywords(py, &kwargs, arguments)?;
    }
    kwargs
        .iter()
        .map(|(name, value)| -> PyResult<(String, Py<PyAny>)> {
            Ok((name.extract::<String>()?, value.unbind()))
        })
        .collect()
}

// the keywords only the chat arm passes
fn chat_keywords(
    py: Python<'_>,
    kwargs: &Bound<'_, PyDict>,
    arguments: &HandlerArguments,
) -> PyResult<()> {
    kwargs.set_item("headers", &arguments.headers)?;
    kwargs.set_item("acompletion", true)?;
    kwargs.set_item("custom_prompt_dict", PyDict::new(py))?;
    for unset in ["logger_fn", "client", "encoding"] {
        kwargs.set_item(unset, py.None())?;
    }
    Ok(())
}

// pyhost carries a JSON tree into Python, so a typed value takes the serde step first
fn serialized_object<'py, Typed>(py: Python<'py>, value: &Typed) -> PyResult<Bound<'py, PyAny>>
where
    Typed: Serialize,
{
    let tree =
        serde_json::to_value(value).map_err(|error| PyValueError::new_err(error.to_string()))?;
    to_object(py, &tree)
}

// a ModelResponse, EmbeddingResponse or ModelResponseStream is a pydantic model, which pyhost reads once model_dump made it a dict
pub(super) fn dumped<Typed>(
    host: &PythonHost,
    returned: &Py<PyAny>,
    requested_model: Option<&str>,
) -> Result<Typed, OperationError>
where
    Typed: DeserializeOwned,
{
    let tree = host
        .attach(|py| {
            plain_tree(returned.bind(py), requested_model)
                .map_err(|error| PythonError::from_pyerr(py, &error))
        })
        .map_err(|raised| failure(host, HookError::Python(raised)))?;
    serde_json::from_value(tree).map_err(|source| OperationError::Decode {
        operation: "custom_provider_map handler",
        source,
    })
}

fn plain_tree(returned: &Bound<'_, PyAny>, requested_model: Option<&str>) -> PyResult<JsonValue> {
    let plain = match returned.getattr_opt("model_dump")? {
        Some(dump) => dump.call0()?,
        None => returned.clone(),
    };
    // the proxy stamps the client's model on the reply before it answers, so a handler may leave model unset
    if let Some(model) = requested_model.filter(|name| !name.is_empty()) {
        plain.set_item("model", model)?;
    }
    from_object(&plain).map_err(PyErr::from)
}
