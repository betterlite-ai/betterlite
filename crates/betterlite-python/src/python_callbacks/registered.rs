use std::sync::Arc;

use pyo3::intern;
use pyo3::prelude::*;
use pyo3_async_runtimes::tokio::get_current_locals;
use tokio_util::task::TaskTracker;

use super::registry::CallbackLists;
use super::target::PythonShared;

// What one call hands the bridge: function_setup's lists, the CustomLogger class that tells a logger from a function, and what the loggers share
pub(crate) struct RegisteredCallbacks {
    pub(crate) lists: CallbackLists,
    pub(crate) custom_logger: Py<PyAny>,
    pub(crate) shared: Arc<PythonShared>,
}

impl RegisteredCallbacks {
    // function_setup reads litellm's module globals at the call, so a list assigned after import is the one read
    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn read(py: Python<'_>, dynamic: Vec<Py<PyAny>>) -> PyResult<Self> {
        let module = py.import(intern!(py, "betterlite"))?;
        let mut callbacks: Vec<Py<PyAny>> = module.getattr(intern!(py, "callbacks"))?.extract()?;
        callbacks.extend(dynamic);
        let custom_logger = py
            .import(intern!(py, "betterlite.integrations.custom_logger"))?
            .getattr(intern!(py, "CustomLogger"))?;
        let print_verbose = py
            .import(intern!(py, "betterlite.caching"))?
            .getattr(intern!(py, "print_verbose"))?;
        Ok(Self {
            lists: CallbackLists {
                callbacks,
                input_callback: module.getattr(intern!(py, "input_callback"))?.extract()?,
                success_callback: module.getattr(intern!(py, "success_callback"))?.extract()?,
                failure_callback: module.getattr(intern!(py, "failure_callback"))?.extract()?,
                async_success_callback: module
                    .getattr(intern!(py, "_async_success_callback"))?
                    .extract()?,
                async_failure_callback: module
                    .getattr(intern!(py, "_async_failure_callback"))?
                    .extract()?,
            },
            shared: Arc::new(PythonShared {
                function_logger: custom_logger.call0()?.unbind(),
                print_verbose: print_verbose.unbind(),
                locals: get_current_locals(py)?,
                tasks: TaskTracker::new(),
            }),
            custom_logger: custom_logger.unbind(),
        })
    }
}
