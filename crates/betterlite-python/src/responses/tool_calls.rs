use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_context::local_ttl_cache::dual::DualLocalCache;
use betterlite_router_ports::completion_ports::routing::ToolCallViews;
use pyo3::prelude::*;

use super::error::SessionError;

mod tests;

// LiteLLM's module-level TOOL_CALLS_CACHE: Python builds one and hands it to every session, guardrail and router.
#[pyclass(module = "betterlite._native", frozen)]
#[derive(Clone)]
pub(crate) struct NativeToolCalls {
    pub(crate) cache: Arc<DualLocalCache>,
}

// The Python SDK shares tool calls across the process, including calls with a router identity.
impl ToolCallViews for NativeToolCalls {
    fn view(&self, _caller: Option<&UserAPIKeyAuth>) -> Arc<DualLocalCache> {
        Arc::clone(&self.cache)
    }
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
