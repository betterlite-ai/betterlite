use std::sync::Arc;

use axum::http::request::Parts;
use betterlite_router::compaction_executor::CompactionExecutor;
use betterlite_router_ports::completion_ports::compaction::CompactionAdapter;
use betterlite_sdk::router_completion::ports::{CallCompaction, Compaction};
use opentelemetry::Context;

use crate::app::inference::native_compaction::request::executor_for;

mod tests;

// the executor carries the caller's Authorization header, so this type derives no Debug
pub struct GatewayCompaction {
    executor: Arc<dyn CompactionExecutor>,
}

// with_proxy_compaction_executor: the routed call runs in this context, and a loopback child has no target to build one from
#[must_use]
pub fn compaction_context(parts: &Parts) -> Context {
    executor_for(parts).map_or_else(Context::current, |found| {
        Context::current_with_value(GatewayCompaction {
            executor: Arc::new(found),
        })
    })
}

// the router's compaction port: each routed call's state takes the executor its client request set, for every retry and hop
pub struct LoopbackCompaction {
    pub adapter: CompactionAdapter,
}

impl Compaction for LoopbackCompaction {
    fn begin(&self, surface: &str) -> Arc<dyn CallCompaction> {
        let executor = Context::current()
            .get::<GatewayCompaction>()
            .map(|held| Arc::clone(&held.executor));
        self.adapter.begin_with(surface, executor)
    }
}
