mod compact;
mod compact_operation;
mod convert;
mod error;
mod input_items_operation;
mod native;
mod operations;
mod ports;
mod retrieve_operation;
mod session;
mod write_operation;

use error::NativeResponseLifecycleError;
use native::NativeResponseLifecycleSession;
use pyo3::prelude::*;

// The response lifecycle family: one session over get, delete, cancel, list and compact.
#[cfg_attr(test, mutants::skip)]
pub(crate) fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add_class::<NativeResponseLifecycleSession>()?;
    module.add(
        "NativeResponseLifecycleError",
        module.py().get_type::<NativeResponseLifecycleError>(),
    )?;
    Ok(())
}
