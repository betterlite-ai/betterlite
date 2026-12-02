mod convert;
mod error;
mod executors;
mod fallbacks;
mod messages;
mod native;
mod services;
mod settings;
mod streams;

use pyo3::prelude::*;

use self::native::NativeRouter;
use self::streams::{NativeRouterChatStream, NativeRouterMessagesStream};

// The router bridge's classes: the router itself and the two stream shapes it hands out.
pub(crate) fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add_class::<NativeRouter>()?;
    module.add_class::<NativeRouterChatStream>()?;
    module.add_class::<NativeRouterMessagesStream>()?;
    Ok(())
}
