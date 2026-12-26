use indexmap::IndexMap;
use pyo3::types::{PyAny, PyAnyMethods as _, PyDict, PyDictMethods as _};
use pyo3::{Bound, Py, Python};

use crate::custom_code_execution::sandbox::globals::{BuiltinKind, Global, SandboxGlobals};

use super::error::{Raised, checked, classify};
use super::primitives::primitive_function;
use super::runtime::Runtime;

pub(crate) fn build_globals<'py>(
    py: Python<'py>,
    runtime: &Runtime,
    globals: &SandboxGlobals,
) -> Result<Bound<'py, PyDict>, Raised> {
    let namespace = PyDict::new(py);
    for (name, entry) in &globals.entries {
        let key = *name;
        let value = global_object(py, runtime, key, *entry, globals)?;
        namespace
            .set_item(key, value)
            .map_err(|error| classify(py, &runtime.interrupted, &error))?;
    }
    Ok(namespace)
}

fn global_object(
    py: Python<'_>,
    runtime: &Runtime,
    name: &'static str,
    entry: Global,
    globals: &SandboxGlobals,
) -> Result<Py<PyAny>, Raised> {
    match entry {
        Global::Primitive(primitive) => primitive_function(py, primitive, &runtime.caller)
            .map_err(|error| classify(py, &runtime.interrupted, &error)),
        Global::Builtin(kind) => builtin_object(py, runtime, kind, name).map(Bound::unbind),
        Global::Guard(guard) => Ok(runtime.guard(py, guard)),
        Global::Builtins => build_builtins(py, runtime, &globals.builtins),
    }
}

fn build_builtins(
    py: Python<'_>,
    runtime: &Runtime,
    builtins: &IndexMap<&'static str, BuiltinKind>,
) -> Result<Py<PyAny>, Raised> {
    let namespace = PyDict::new(py);
    for (name, kind) in builtins {
        let key = *name;
        let value = builtin_object(py, runtime, *kind, key)?;
        namespace
            .set_item(key, value)
            .map_err(|error| classify(py, &runtime.interrupted, &error))?;
    }
    Ok(namespace.into_any().unbind())
}

fn builtin_object<'py>(
    py: Python<'py>,
    runtime: &Runtime,
    kind: BuiltinKind,
    name: &str,
) -> Result<Bound<'py, PyAny>, Raised> {
    let source = match kind {
        BuiltinKind::Safe => runtime.library.safe_builtins.bind(py),
        BuiltinKind::Limited => runtime.library.limited_builtins.bind(py),
        BuiltinKind::Utility => runtime.library.utility_builtins.bind(py),
    };
    let found = checked(py, &runtime.interrupted, source.get_item(name))?;
    match found {
        Some(value) => Ok(value),
        None if kind == BuiltinKind::Safe => checked(
            py,
            &runtime.interrupted,
            runtime.builtins.bind(py).getattr(name),
        ),
        None => Err(Raised::Failed(format!(
            "RestrictedPython has no builtin named {name:?}"
        ))),
    }
}
