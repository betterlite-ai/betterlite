pub(crate) mod convert;
pub(crate) mod error;
mod native;
mod port;
pub(crate) mod session;
mod stream;

use error::NativeMessagesError;
use native::NativeMessagesSession;
use pyo3::prelude::*;
use stream::NativeMessagesStream;

// The messages family: one session, its streams and the exception every failure carries.
#[cfg_attr(test, mutants::skip)]
pub(crate) fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add_class::<NativeMessagesSession>()?;
    module.add_class::<NativeMessagesStream>()?;
    module.add(
        "NativeMessagesError",
        module.py().get_type::<NativeMessagesError>(),
    )?;
    Ok(())
}
