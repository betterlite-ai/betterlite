use std::sync::Arc;

use axum::http::request::Parts;
use betterlite_router::compaction_executor::CompactionExecutor;
use betterlite_router_ports::completion_ports::compaction::CompactionAdapter;
use betterlite_sdk::router_completion::ports::{CallCompaction, Compaction};
use opentelemetry::Context;

use crate::app::inference::native_compaction::request::executor_for;

mod tests;

// The executor carries the caller's Authorization header, so this type derives no Debug.
#[derive(Clone, Default)]
pub(crate) struct GatewayCompaction {
    executor: Option<Arc<dyn CompactionExecutor>>,
}

// A child with no target must never inherit an outer request's executor.
impl From<&Parts> for GatewayCompaction {
    fn from(parts: &Parts) -> Self {
        Self {
            executor: executor_for(parts)
                .map(|found| -> Arc<dyn CompactionExecutor> { Arc::new(found) }),
        }
    }
}

impl GatewayCompaction {
    fn current() -> Option<Arc<dyn CompactionExecutor>> {
        Context::map_current(|context| {
            context
                .get::<Self>()
                .and_then(|held| held.executor.as_ref())
                .map(Arc::clone)
        })
    }
}

// The router is shared, but its per-call handle keeps this executor across retries and fallbacks.
pub(super) struct LoopbackCompaction {
    pub(super) adapter: CompactionAdapter,
}

impl Compaction for LoopbackCompaction {
    fn begin(&self, surface: &str) -> Arc<dyn CallCompaction> {
        self.adapter
            .begin_with(surface, GatewayCompaction::current())
    }
}
