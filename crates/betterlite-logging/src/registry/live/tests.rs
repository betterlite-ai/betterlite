#![cfg(test)]

use std::sync::{Arc, Mutex, RwLock};

use indexmap::IndexMap;
use rstest::rstest;

use super::{LiveLoggers, registered_loggers, set_live_loggers};
use crate::callback_logger::CallbackLogger;
use crate::logging_failure::callbacks::FailureCallbacks;
use crate::registry::identity::CallbackIdentity;
use crate::registry::phases::{CallbackList, CallbackPhase};
use crate::registry::sink::CallbackSink;
use crate::registry::{CallbackRegistry, Registration};

struct Named(String);

impl CallbackLogger for Named {
    fn callback_name(&self) -> &str {
        &self.0
    }
}

#[derive(Default)]
struct Guardrails(Mutex<Vec<String>>);

impl Guardrails {
    fn set(&self, names: &[&str]) {
        let mut held = self.0.lock().unwrap();
        held.clear();
        held.extend(names.iter().map(|name| (*name).to_owned()));
    }
}

impl LiveLoggers for Guardrails {
    fn loggers(&self) -> Vec<Arc<dyn CallbackLogger>> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .map(|name| -> Arc<dyn CallbackLogger> { Arc::new(Named(name.clone())) })
            .collect()
    }
}

fn identity(name: &str) -> CallbackIdentity {
    CallbackIdentity {
        class_name: name.to_owned(),
        attributes: IndexMap::new(),
    }
}

fn registry(sink: CallbackSink, list: CallbackList, live: &Arc<Guardrails>) -> CallbackRegistry {
    let mut registry = CallbackRegistry::new(10);
    let registration = registry.register(identity("langfuse"), sink, list);
    assert_eq!(registration, Registration::Registered);
    set_live_loggers(&mut registry, Arc::<Guardrails>::clone(live));
    registry
}

fn langfuse() -> CallbackSink {
    CallbackSink::Logger(Arc::new(Named("langfuse".to_owned())))
}

fn names(registry: &CallbackRegistry, phase: CallbackPhase) -> Vec<String> {
    registry
        .loggers(phase)
        .iter()
        .map(|logger| logger.callback_name().to_owned())
        .collect()
}

#[rstest]
#[case::input(CallbackPhase::Input, &["langfuse", "guard-a", "guard-b"])]
#[case::success(CallbackPhase::Success, &["langfuse", "guard-a", "guard-b"])]
#[case::failure(CallbackPhase::Failure, &["langfuse", "guard-a", "guard-b"])]
#[case::stream(CallbackPhase::Stream, &["langfuse", "guard-a", "guard-b"])]
#[case::service(CallbackPhase::Service, &["guard-a", "guard-b"])]
fn live_loggers_follow_the_registered_ones_in_every_phase(
    #[case] phase: CallbackPhase,
    #[case] expected: &[&str],
) {
    let live = Arc::new(Guardrails::default());
    live.set(&["guard-a", "guard-b"]);
    let registry = registry(langfuse(), CallbackList::Callbacks, &live);
    assert_eq!(names(&registry, phase), expected);
}

#[test]
fn live_loggers_change_when_the_source_changes() {
    let live = Arc::new(Guardrails::default());
    let registry = registry(langfuse(), CallbackList::Callbacks, &live);
    assert_eq!(names(&registry, CallbackPhase::Success), ["langfuse"]);
    live.set(&["guard-a"]);
    assert_eq!(
        names(&registry, CallbackPhase::Success),
        ["langfuse", "guard-a"]
    );
    live.set(&[]);
    assert_eq!(names(&registry, CallbackPhase::Success), ["langfuse"]);
}

#[test]
fn live_loggers_stay_out_of_the_legacy_failure_count() {
    let live = Arc::new(Guardrails::default());
    live.set(&["guard-a"]);
    let registry = registry(CallbackSink::Tracing, CallbackList::Failure, &live);
    assert!(registered_loggers(&registry, CallbackPhase::Failure).is_empty());
    assert_eq!(names(&registry, CallbackPhase::Failure), ["guard-a"]);
    let locked = RwLock::new(registry);
    let callbacks = FailureCallbacks {
        registry: &locked,
        dynamic: None,
    };
    assert!(callbacks.should_run_sync_failure_callbacks_for_async_calls());
}
