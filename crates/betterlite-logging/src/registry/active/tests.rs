#![cfg(test)]

use std::sync::Arc;

use async_trait::async_trait;
use indexmap::IndexMap;
use tokio::sync::mpsc;

use super::active_loggers;
use crate::callback_logger::CallbackLogger;
use crate::registry::identity::CallbackIdentity;
use crate::registry::phases::CallbackList;
use crate::registry::sink::CallbackSink;
use crate::registry::{CallbackRegistry, Registration};

struct NamedLogger {
    name: &'static str,
}

#[async_trait]
impl CallbackLogger for NamedLogger {
    fn callback_name(&self) -> &str {
        self.name
    }
}

fn logger(name: &'static str) -> CallbackSink {
    CallbackSink::Logger(Arc::new(NamedLogger { name }))
}

fn register(registry: &mut CallbackRegistry, name: &str, sink: CallbackSink, list: CallbackList) {
    let identity = CallbackIdentity {
        class_name: name.to_owned(),
        attributes: IndexMap::new(),
    };
    assert_eq!(
        registry.register(identity, sink, list),
        Registration::Registered
    );
}

fn active_names(registry: &CallbackRegistry) -> Vec<String> {
    active_loggers(registry)
        .iter()
        .map(|active| active.callback_name().to_owned())
        .collect()
}

#[test]
fn active_loggers_follow_entry_order() {
    let mut registry = CallbackRegistry::new(10);
    register(
        &mut registry,
        "langfuse",
        logger("langfuse"),
        CallbackList::Failure,
    );
    register(
        &mut registry,
        "s3_v2",
        logger("s3_v2"),
        CallbackList::Callbacks,
    );
    register(
        &mut registry,
        "gcs_bucket",
        logger("gcs_bucket"),
        CallbackList::Success,
    );
    register(
        &mut registry,
        "langfuse",
        logger("langfuse"),
        CallbackList::Success,
    );
    assert_eq!(active_names(&registry), ["langfuse", "s3_v2", "gcs_bucket"]);
}

#[test]
fn active_loggers_skip_input_service_and_non_logger_sinks() {
    let mut registry = CallbackRegistry::new(10);
    let (sender, _receiver) = mpsc::channel(4);
    register(&mut registry, "input", logger("input"), CallbackList::Input);
    register(
        &mut registry,
        "service",
        logger("service"),
        CallbackList::Service,
    );
    register(
        &mut registry,
        "trace",
        CallbackSink::Tracing,
        CallbackList::Success,
    );
    register(
        &mut registry,
        "channel",
        CallbackSink::Channel(sender),
        CallbackList::Callbacks,
    );
    register(
        &mut registry,
        "datadog",
        logger("datadog"),
        CallbackList::Failure,
    );
    assert_eq!(active_names(&registry), ["datadog"]);
    register(
        &mut registry,
        "input",
        logger("input"),
        CallbackList::Success,
    );
    assert_eq!(active_names(&registry), ["input", "datadog"]);
}
