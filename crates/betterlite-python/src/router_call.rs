mod assembly;
mod catalog;
mod convert;
mod dispatcher;
mod endpoints;
mod error;
mod executors;
mod messages_stream;
mod native;
mod settings;
mod streams;

use pyo3::prelude::*;

use self::messages_stream::NativeRouterMessagesStream;
use self::native::NativeRouter;
use self::streams::NativeRouterChatStream;

pub(crate) fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add_class::<NativeRouter>()?;
    module.add_class::<NativeRouterChatStream>()?;
    module.add_class::<NativeRouterMessagesStream>()?;
    endpoints::register(module)?;
    catalog::register(module)?;
    Ok(())
}

mod tests;
