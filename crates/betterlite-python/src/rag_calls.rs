use self::error::NativeRagError;
use self::native::NativeRagSession;
use pyo3::prelude::*;
mod convert;
mod cost;
pub(crate) mod deps;
mod embedder;
mod error;
mod ingest;
mod native;
mod query;
// litellm.rag's native sessions: aingest over the ingest ports and aquery over the wheel's own calls.
#[cfg_attr(test, mutants::skip)]
pub(crate) fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add_class::<NativeRagSession>()?;
    module.add("NativeRagError", module.py().get_type::<NativeRagError>())?;
    Ok(())
}
