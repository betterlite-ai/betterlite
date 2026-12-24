#![cfg(test)]

use std::sync::Arc;

use crate::callback_config::{CallbackVars, FeatureFlags};
use crate::callback_logger::CallbackLogger;
use crate::callback_logger::resolver::LoggerResolver;
use crate::registry::phases::{CallbackList, CallbackPhase};
use crate::registry::sink::CallbackSink;
use crate::registry::tests::{NamedLogger, NamedResolver, keys, named};
use crate::registry::{CallbackRegistry, Registration};

fn logger(name: &str) -> Arc<dyn CallbackLogger> {
    Arc::new(NamedLogger {
        name: name.to_owned(),
    })
}

fn logger_names(registry: &CallbackRegistry) -> Vec<String> {
    registry
        .loggers(CallbackPhase::Success)
        .iter()
        .map(|found| found.callback_name().to_owned())
        .collect()
}

fn registry_with(capacity: usize, names: &[&str]) -> CallbackRegistry {
    let mut registry = CallbackRegistry::new(capacity);
    for name in names {
        let registration = registry.register(
            named(name),
            CallbackSink::Logger(logger(name)),
            CallbackList::Callbacks,
        );
        assert_eq!(registration, Registration::Registered);
    }
    registry
}

fn configure(registry: &mut CallbackRegistry, name: &str) -> Registration {
    registry
        .register_configured(
            name,
            &CallbackVars::new(),
            CallbackList::Success,
            FeatureFlags {
                otel_v2_enabled: false,
            },
        )
        .unwrap()
}

#[test]
fn register_first_goes_ahead_of_earlier_entries() {
    let mut registry = registry_with(100, &["prompt", "prometheus"]);
    let registration = registry.register_first(
        named("limiter"),
        CallbackSink::Logger(logger("limiter")),
        CallbackList::Callbacks,
    );
    assert_eq!(registration, Registration::Registered);
    assert_eq!(
        keys(&registry, CallbackList::Callbacks),
        ["limiter", "prompt", "prometheus"]
    );
    assert_eq!(logger_names(&registry), ["limiter", "prompt", "prometheus"]);
}

#[test]
fn register_first_twice_keeps_the_order() {
    let mut registry = registry_with(100, &["prompt"]);
    let first = registry.register_first(
        named("limiter"),
        CallbackSink::Logger(logger("limiter")),
        CallbackList::Callbacks,
    );
    assert_eq!(first, Registration::Registered);
    let second = registry.register_first(
        named("prompt"),
        CallbackSink::Logger(logger("prompt")),
        CallbackList::Callbacks,
    );
    assert_eq!(second, Registration::AlreadyRegistered);
    let again = registry.register_first(
        named("limiter"),
        CallbackSink::Logger(logger("limiter")),
        CallbackList::Callbacks,
    );
    assert_eq!(again, Registration::AlreadyRegistered);
    assert_eq!(
        keys(&registry, CallbackList::Callbacks),
        ["limiter", "prompt"]
    );
    assert_eq!(logger_names(&registry), ["limiter", "prompt"]);
}

#[test]
fn register_first_on_a_full_list_drops_the_last() {
    let mut registry = registry_with(2, &["prompt", "prometheus"]);
    let registration = registry.register_first(
        named("limiter"),
        CallbackSink::Logger(logger("limiter")),
        CallbackList::Callbacks,
    );
    assert_eq!(registration, Registration::Registered);
    assert_eq!(
        keys(&registry, CallbackList::Callbacks),
        ["limiter", "prompt"]
    );
    assert_eq!(logger_names(&registry), ["limiter", "prompt"]);
}

#[test]
fn register_first_below_capacity_drops_nothing() {
    let mut registry = registry_with(3, &["prompt", "prometheus"]);
    let registration = registry.register_first(
        named("limiter"),
        CallbackSink::Logger(logger("limiter")),
        CallbackList::Callbacks,
    );
    assert_eq!(registration, Registration::Registered);
    assert_eq!(
        keys(&registry, CallbackList::Callbacks),
        ["limiter", "prompt", "prometheus"]
    );
}

#[test]
fn set_resolver_lets_register_configured_build() {
    let mut registry = CallbackRegistry::new(100);
    let pagerduty: Arc<dyn LoggerResolver> = Arc::new(NamedResolver {
        logger: logger("pagerduty"),
    });
    registry.set_resolver(pagerduty);
    assert_eq!(
        configure(&mut registry, "pagerduty"),
        Registration::Registered
    );
    let langsmith: Arc<dyn LoggerResolver> = Arc::new(NamedResolver {
        logger: logger("langsmith"),
    });
    registry.set_resolver(langsmith);
    assert_eq!(
        configure(&mut registry, "pagerduty"),
        Registration::NotBuilt
    );
    assert_eq!(
        configure(&mut registry, "langsmith"),
        Registration::Registered
    );
    assert_eq!(
        keys(&registry, CallbackList::Success),
        ["pagerduty", "langsmith"]
    );
}
