pub(crate) mod convert;
pub(crate) mod error;
pub(crate) mod payload;
pub(crate) mod session;
mod tests;

use self::error::NativeBatchError;
use self::session::NativeBatchSession;
use pyo3::prelude::*;

// The batch classes litellm.batches reaches for: one session and the exception every failure carries.
pub(crate) fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add_class::<NativeBatchSession>()?;
    module.add(
        "NativeBatchError",
        module.py().get_type::<NativeBatchError>(),
    )?;
    Ok(())
}
