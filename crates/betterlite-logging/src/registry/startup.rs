mod tests;

use std::collections::BTreeSet;
use std::sync::Arc;

use super::identity::CallbackIdentity;
use super::phases::CallbackList;
use super::sink::CallbackSink;
use super::{CallbackRegistry, Entry, Registration};
use crate::callback_logger::resolver::LoggerResolver;

// CallbackRegistry keeps one inherent impl, so the startup steps take the registry as their first argument
pub fn set_resolver(registry: &mut CallbackRegistry, resolver: Arc<dyn LoggerResolver>) {
    if registry.resolver.replace(resolver).is_some() {
        tracing::warn!("the callback registry's logger resolver was replaced");
    }
}

// LiteLLM appends model_max_budget_limiter at import, before any capacity check, so a full list loses its last callback
#[must_use]
pub fn register_first(
    registry: &mut CallbackRegistry,
    identity: CallbackIdentity,
    sink: CallbackSink,
    list: CallbackList,
) -> Registration {
    let key = identity.key();
    let order = registry.lists.entry(list).or_default();
    if order.iter().any(|stored| stored.key() == key) {
        tracing::debug!(
            callback = %identity.class_name,
            list = ?list,
            "callback already registered in this list; keeping the first"
        );
        return Registration::AlreadyRegistered;
    }
    let leaving = if order.len() >= registry.capacity {
        order.last().cloned()
    } else {
        None
    };
    order.insert(0, identity.clone());
    entry_first(&mut registry.entries, identity, sink, list);
    if let Some(last) = leaving {
        tracing::warn!(
            callback = %last.class_name,
            list = ?list,
            capacity = registry.capacity,
            "callback skipped: the list is at capacity"
        );
        registry.remove_from_list(&last, list);
    }
    Registration::Registered
}

// loggers() and deliver() walk the entries, so the entry moves to the front; one another list holds keeps its sink
fn entry_first(
    entries: &mut Vec<Entry>,
    identity: CallbackIdentity,
    sink: CallbackSink,
    list: CallbackList,
) {
    let key = identity.key();
    let existing = entries.iter().position(|entry| entry.identity.key() == key);
    let mut entry = existing.map_or_else(
        || Entry {
            identity,
            sink,
            lists: BTreeSet::new(),
            phases: BTreeSet::new(),
        },
        |index| entries.remove(index),
    );
    entry.lists.insert(list);
    entry.rebuild_phases();
    entries.insert(0, entry);
}
