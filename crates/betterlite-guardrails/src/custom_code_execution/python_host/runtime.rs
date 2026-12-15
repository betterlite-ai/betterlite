use std::sync::Arc;

use betterlite_pyhost::host::PythonHost;
use betterlite_pyhost::optional_library::OptionalLibrary;
use pyo3::exceptions::PyBaseException;
use pyo3::types::{PyAny, PyAnyMethods as _, PyDict, PyModule, PyType};
use pyo3::{Bound, Py, PyErr, Python};

use crate::custom_code_execution::sandbox::globals::Guard;

use super::error::{Raised, failure, python};
use super::guards::{RustGuards, build_rust_guards};
use super::policy;
use super::primitives::PrimitiveCaller;
use super::source::InterpreterSource;

const RESTRICTED_PYTHON_HINT: &str = "pip install 'RestrictedPython>=8.5,<9.0'";
const RESTRICTED_MODULES: [&str; 4] = [
    "RestrictedPython",
    "RestrictedPython.Eval",
    "RestrictedPython.Guards",
    "RestrictedPython.transformer",
];

pub(crate) struct LibraryParts {
    pub(crate) compile_restricted: Py<PyAny>,
    pub(crate) safe_builtins: Py<PyDict>,
    pub(crate) limited_builtins: Py<PyDict>,
    pub(crate) utility_builtins: Py<PyDict>,
    pub(crate) getattr: Py<PyAny>,
    pub(crate) getitem: Py<PyAny>,
    pub(crate) iter_unpack_sequence: Py<PyAny>,
    pub(crate) write: Py<PyAny>,
    pub(crate) base_class: Py<PyAny>,
    pub(crate) copy_locations: Py<PyAny>,
}

pub(crate) struct Runtime {
    pub(crate) host: PythonHost,
    pub(crate) caller: Arc<dyn PrimitiveCaller>,
    pub(crate) policy: Py<PyAny>,
    pub(crate) iscoroutine: Py<PyAny>,
    pub(crate) interrupted: Py<PyType>,
    pub(crate) builtins: Py<PyModule>,
    pub(crate) library: LibraryParts,
    pub(crate) rust_guards: RustGuards,
}

impl Runtime {
    #[must_use]
    pub(crate) fn guard(&self, py: Python<'_>, guard: Guard) -> Py<PyAny> {
        match guard {
            Guard::Getattr => self.library.getattr.clone_ref(py),
            Guard::Getitem => self.library.getitem.clone_ref(py),
            Guard::Getiter => self.rust_guards.getiter.clone_ref(py),
            Guard::IterUnpackSequence => self.library.iter_unpack_sequence.clone_ref(py),
            Guard::Write => self.library.write.clone_ref(py),
            Guard::Inplacevar => self.rust_guards.inplacevar.clone_ref(py),
            Guard::BudgetOk => self.rust_guards.budget_ok.clone_ref(py),
        }
    }
}

pub(crate) fn build_runtime(
    source: &dyn InterpreterSource,
    library: &OptionalLibrary,
    caller: Arc<dyn PrimitiveCaller>,
) -> Result<Runtime, Raised> {
    let host = source
        .interpreter()
        .map_err(|error| Raised::Failed(error.to_string()))?;
    for module in RESTRICTED_MODULES {
        drop(
            library
                .import(&host, module, RESTRICTED_PYTHON_HINT)
                .map_err(|error| Raised::Failed(error.to_string()))?,
        );
    }
    host.attach(|py| build_runtime_objects(py, &host, caller))
}

fn build_runtime_objects(
    py: Python<'_>,
    host: &PythonHost,
    caller: Arc<dyn PrimitiveCaller>,
) -> Result<Runtime, Raised> {
    let interrupted = new_interrupted(py)?;
    let library = load_library(py, &interrupted)?;
    let policy = build_policy_class(py, &interrupted, &library)?;
    let inspect = python(py, &interrupted, py.import("inspect"))?;
    let iscoroutine = attribute(py, &interrupted, &inspect, "iscoroutine")?;
    let builtins = python(py, &interrupted, py.import("builtins"))?.unbind();
    let rust_guards = python(py, &interrupted, build_rust_guards(py, &interrupted))?;
    Ok(Runtime {
        host: host.clone(),
        caller,
        policy,
        iscoroutine,
        interrupted,
        builtins,
        library,
        rust_guards,
    })
}

fn new_interrupted(py: Python<'_>) -> Result<Py<PyType>, Raised> {
    let base = py.get_type::<PyBaseException>();
    PyErr::new_type(
        py,
        c"betterlite_guardrails.ExecutionInterrupted",
        None,
        Some(&base),
        None,
    )
    .map_err(|error| failure(py, &error))
}

fn load_library(py: Python<'_>, interrupted: &Py<PyType>) -> Result<LibraryParts, Raised> {
    let restricted = python(py, interrupted, py.import("RestrictedPython"))?;
    let eval = python(py, interrupted, py.import("RestrictedPython.Eval"))?;
    let guards = python(py, interrupted, py.import("RestrictedPython.Guards"))?;
    let transformer = python(py, interrupted, py.import("RestrictedPython.transformer"))?;
    Ok(LibraryParts {
        compile_restricted: attribute(py, interrupted, &restricted, "compile_restricted")?,
        safe_builtins: builtin_dict(py, interrupted, &restricted, "safe_builtins")?,
        limited_builtins: builtin_dict(py, interrupted, &restricted, "limited_builtins")?,
        utility_builtins: builtin_dict(py, interrupted, &restricted, "utility_builtins")?,
        getattr: attribute(py, interrupted, &guards, "safer_getattr")?,
        getitem: attribute(py, interrupted, &eval, "default_guarded_getitem")?,
        iter_unpack_sequence: attribute(py, interrupted, &guards, "guarded_iter_unpack_sequence")?,
        write: attribute(py, interrupted, &guards, "full_write_guard")?,
        base_class: attribute(py, interrupted, &transformer, "RestrictingNodeTransformer")?,
        copy_locations: attribute(py, interrupted, &transformer, "copy_locations")?,
    })
}

fn attribute(
    py: Python<'_>,
    interrupted: &Py<PyType>,
    module: &Bound<'_, PyModule>,
    name: &str,
) -> Result<Py<PyAny>, Raised> {
    python(py, interrupted, module.getattr(name)).map(Bound::unbind)
}

fn builtin_dict(
    py: Python<'_>,
    interrupted: &Py<PyType>,
    restricted: &Bound<'_, PyModule>,
    name: &str,
) -> Result<Py<PyDict>, Raised> {
    let value = python(py, interrupted, restricted.getattr(name))?;
    let dict = value.cast::<PyDict>().map_err(|error| {
        Raised::Failed(format!("RestrictedPython's {name} is not a dict: {error}"))
    })?;
    Ok(dict.clone().unbind())
}

fn build_policy_class(
    py: Python<'_>,
    interrupted: &Py<PyType>,
    library: &LibraryParts,
) -> Result<Py<PyAny>, Raised> {
    let ast = python(py, interrupted, py.import("ast"))?
        .into_any()
        .unbind();
    python(
        py,
        interrupted,
        policy::build_policy(py, &library.base_class, &ast, &library.copy_locations),
    )
}
