mod tests;

use std::sync::Arc;

use super::CallbackRegistry;
use super::phases::CallbackList;
use super::sink::CallbackSink;
use crate::callback_logger::CallbackLogger;

// _get_all_callbacks walks callbacks, success_callback and failure_callback, never input_callback or service_callback
#[must_use]
pub fn active_loggers(registry: &CallbackRegistry) -> Vec<Arc<dyn CallbackLogger>> {
    registry
        .entries
        .iter()
        .filter(|entry| {
            entry.lists.iter().any(|list| match list {
                CallbackList::Callbacks | CallbackList::Success | CallbackList::Failure => true,
                CallbackList::Input | CallbackList::Service => false,
            })
        })
        .filter_map(|entry| match &entry.sink {
            CallbackSink::Logger(logger) => Some(Arc::clone(logger)),
            CallbackSink::Tracing | CallbackSink::Channel(_) => None,
        })
        .collect()
}
