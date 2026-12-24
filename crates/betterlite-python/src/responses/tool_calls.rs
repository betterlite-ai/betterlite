use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use betterlite_context::local_ttl_cache::dual::DualLocalCache;
use pyo3::prelude::*;

use super::error::SessionError;

mod tests;

// LiteLLM's module-level TOOL_CALLS_CACHE: Python builds one and hands it to every session, guardrail and router.
#[pyclass(module = "betterlite._native", frozen)]
pub(crate) struct NativeToolCalls {
    pub(crate) cache: Arc<DualLocalCache>,
}

#[pymethods]
impl NativeToolCalls {
    #[new]
    pub(crate) fn new() -> PyResult<Self> {
        let clock: Arc<dyn Fn() -> f64 + Send + Sync> = Arc::new(|| {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|elapsed| elapsed.as_secs_f64())
                .unwrap_or_default()
        });
        let cache = DualLocalCache::with_clock(clock).map_err(SessionError::Redaction)?;
        Ok(Self {
            cache: Arc::new(cache),
        })
    }
}
