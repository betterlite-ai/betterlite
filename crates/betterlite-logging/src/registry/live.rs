mod tests;

use std::sync::Arc;

use super::CallbackRegistry;
use super::phases::CallbackPhase;
use super::sink::CallbackSink;
use crate::callback_logger::CallbackLogger;

// the guardrails the proxy adds and removes while it runs, each answering as one logger
pub trait LiveLoggers: Send + Sync {
    fn loggers(&self) -> Vec<Arc<dyn CallbackLogger>>;
}

// the configured loggers alone, which the legacy failure check counts against the registered identities
#[must_use]
pub fn registered_loggers(
    registry: &CallbackRegistry,
    phase: CallbackPhase,
) -> Vec<Arc<dyn CallbackLogger>> {
    registry
        .entries
        .iter()
        .filter(|entry| entry.phases.contains(&phase))
        .filter_map(|entry| match &entry.sink {
            CallbackSink::Logger(logger) => Some(Arc::clone(logger)),
            CallbackSink::Tracing | CallbackSink::Channel(_) => None,
        })
        .collect()
}
