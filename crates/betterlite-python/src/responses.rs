mod bridge;
mod convert;
mod dispatch;
mod error;
mod gateway;
mod native;
mod search;
mod session;
mod stream;

use error::NativeResponsesError;
use native::NativeResponsesSession;
use pyo3::prelude::*;
use stream::NativeResponsesStream;

// The responses family: one session, its streams and the exception every failure carries.
#[cfg_attr(test, mutants::skip)]
pub(crate) fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add_class::<NativeResponsesSession>()?;
    module.add_class::<NativeResponsesStream>()?;
    module.add(
        "NativeResponsesError",
        module.py().get_type::<NativeResponsesError>(),
    )?;
    Ok(())
}
