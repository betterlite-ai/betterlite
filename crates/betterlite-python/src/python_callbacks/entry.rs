use betterlite_logging::registry::identity::{Attribute, CallbackIdentity};
use indexmap::IndexMap;
use pyo3::intern;
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyInt, PyString};

use super::target::Kind;

// What one registered object is to LiteLLM's handlers: an integration's name, a CustomLogger instance or a function
pub(crate) enum Entry {
    Name(String),
    Logger(Py<PyAny>),
    Function(Py<PyAny>, Timing),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Timing {
    Sync,
    Async,
}

// An object that is none of the three stays in LiteLLM's lists, where no handler calls it
pub(crate) fn classify(
    callback: &Bound<'_, PyAny>,
    custom_logger: &Bound<'_, PyAny>,
) -> PyResult<Option<Entry>> {
    if callback.is_instance_of::<PyString>() {
        return Ok(Some(Entry::Name(callback.extract()?)));
    }
    if callback.is_instance(custom_logger)? {
        return Ok(Some(Entry::Logger(callback.clone().unbind())));
    }
    if !callback.is_callable() {
        return Ok(None);
    }
    let timing = if is_async_callable(callback)? {
        Timing::Async
    } else {
        Timing::Sync
    };
    Ok(Some(Entry::Function(callback.clone().unbind(), timing)))
}

// LiteLLM's coroutine checker looks at a function or method itself and at any other callable's __call__
fn is_async_callable(callback: &Bound<'_, PyAny>) -> PyResult<bool> {
    let py = callback.py();
    let inspect = py.import(intern!(py, "inspect"))?;
    let plain = inspect
        .call_method1(intern!(py, "isfunction"), (callback,))?
        .is_truthy()?
        || inspect
            .call_method1(intern!(py, "ismethod"), (callback,))?
            .is_truthy()?;
    let target = if plain {
        callback.clone()
    } else {
        callback.getattr(intern!(py, "__call__"))?
    };
    inspect
        .call_method1(intern!(py, "iscoroutinefunction"), (target,))?
        .is_truthy()
}

// _get_custom_logger_key for a logger and the object itself for a function, as function_setup's `in` compares one
pub(crate) fn identity(callback: &Bound<'_, PyAny>, kind: Kind) -> PyResult<CallbackIdentity> {
    let py = callback.py();
    match kind {
        Kind::Logger => logger_identity(callback),
        Kind::Function => {
            let class_name = match callback.getattr_opt(intern!(py, "__qualname__"))? {
                Some(name) => name.extract::<String>()?,
                None => callback.get_type().name()?.extract::<String>()?,
            };
            Ok(CallbackIdentity {
                class_name,
                attributes: IndexMap::from([(
                    String::from("id"),
                    Attribute::Text(callback.as_ptr().addr().to_string()),
                )]),
            })
        }
    }
}

fn logger_identity(logger: &Bound<'_, PyAny>) -> PyResult<CallbackIdentity> {
    let py = logger.py();
    let mut attributes = IndexMap::new();
    if let Some(fields) = logger.getattr_opt(intern!(py, "__dict__"))? {
        for (name, value) in fields.cast_into::<PyDict>()?.iter() {
            // isinstance(value, (str, bool, int)): a bool is an int, and str() prints both as LiteLLM's f-string does
            if value.is_instance_of::<PyString>() || value.is_instance_of::<PyInt>() {
                attributes.insert(
                    name.extract::<String>()?,
                    Attribute::Text(value.str()?.extract()?),
                );
            }
        }
    }
    Ok(CallbackIdentity {
        class_name: logger.get_type().name()?.extract()?,
        attributes,
    })
}
