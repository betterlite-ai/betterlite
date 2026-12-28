mod bridge;
pub(crate) mod convert;
pub(crate) mod dispatch;
pub(crate) mod error;
mod gateway;
mod native;
mod search;
pub(crate) mod session;
mod stream;
pub(crate) mod tool_calls;

use error::NativeResponsesError;
use native::NativeResponsesSession;
use pyo3::prelude::*;
use stream::NativeResponsesStream;
use tool_calls::NativeToolCalls;

// The responses family: one session, its streams, the tool-call cache and the exception every failure carries.
#[cfg_attr(test, mutants::skip)]
pub(crate) fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add_class::<NativeResponsesSession>()?;
    module.add_class::<NativeResponsesStream>()?;
    module.add_class::<NativeToolCalls>()?;
    module.add(
        "NativeResponsesError",
        module.py().get_type::<NativeResponsesError>(),
    )?;
    Ok(())
}
