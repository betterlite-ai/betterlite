#![cfg(test)]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::error::LoggerError;
use betterlite_logging::callback_logger::event::LoggerEvent;
use betterlite_logging::registry::Registration;
use betterlite_logging::registry::identity::CallbackIdentity;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_logging::registry::sink::CallbackSink;
use indexmap::IndexMap;
use tokio::sync::Notify;

use crate::state::ServerState;

#[derive(Default)]
pub(in super::super) struct PendingLogger {
    pub(in super::super) entered: Arc<Notify>,
    pub(in super::super) release: Notify,
    pub(in super::super) asynchronous: AtomicUsize,
    pub(in super::super) synchronous: AtomicUsize,
}

#[async_trait]
impl CallbackLogger for PendingLogger {
    fn callback_name(&self) -> &'static str {
        "pending_failure"
    }

    fn log_failure_event(&self, _event: &LoggerEvent) -> Result<(), LoggerError> {
        self.synchronous.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    async fn async_log_failure_event(&self, _event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        self.asynchronous.fetch_add(1, Ordering::SeqCst);
        self.entered.notify_one();
        self.release.notified().await;
        Ok(())
    }
}

pub(in super::super) fn register_pending(server: &ServerState, legacy: bool) -> Arc<PendingLogger> {
    let logger = Arc::new(PendingLogger::default());
    let sink = CallbackSink::Logger(Arc::<PendingLogger>::clone(&logger));
    {
        let mut registry = server.shared.callbacks.write().unwrap();
        let mut add = |name: &str, callback| {
            let identity = CallbackIdentity {
                class_name: name.to_owned(),
                attributes: IndexMap::new(),
            };
            assert_eq!(
                registry.register(identity, callback, CallbackList::Failure),
                Registration::Registered
            );
        };
        add("PendingLogger", sink);
        if legacy {
            add("Legacy", CallbackSink::Tracing);
        }
    }
    logger
}
