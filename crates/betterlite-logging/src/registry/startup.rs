mod tests;

use std::collections::BTreeSet;
use std::sync::Arc;

use super::identity::CallbackIdentity;
use super::phases::CallbackList;
use super::sink::CallbackSink;
use super::{CallbackRegistry, Entry, Registration};
use crate::callback_logger::resolver::LoggerResolver;

impl CallbackRegistry {
    pub fn set_resolver(&mut self, resolver: Arc<dyn LoggerResolver>) {
        if self.resolver.replace(resolver).is_some() {
            tracing::warn!("the callback registry's logger resolver was replaced");
        }
    }

    // LiteLLM appends model_max_budget_limiter at import, before any capacity check, so a full list loses its last callback
    #[must_use]
    pub fn register_first(
        &mut self,
        identity: CallbackIdentity,
        sink: CallbackSink,
        list: CallbackList,
    ) -> Registration {
        let key = identity.key();
        let order = self.lists.entry(list).or_default();
        if order.iter().any(|stored| stored.key() == key) {
            tracing::debug!(
                callback = %identity.class_name,
                list = ?list,
                "callback already registered in this list; keeping the first"
            );
            return Registration::AlreadyRegistered;
        }
        let leaving = if order.len() >= self.capacity {
            order.last().cloned()
        } else {
            None
        };
        order.insert(0, identity.clone());
        entry_first(&mut self.entries, identity, sink, list);
        if let Some(last) = leaving {
            tracing::warn!(
                callback = %last.class_name,
                list = ?list,
                capacity = self.capacity,
                "callback skipped: the list is at capacity"
            );
            self.remove_from_list(&last, list);
        }
        Registration::Registered
    }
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
    let mut entry = match existing {
        Some(index) => entries.remove(index),
        None => Entry {
            identity,
            sink,
            lists: BTreeSet::new(),
            phases: BTreeSet::new(),
        },
    };
    entry.lists.insert(list);
    entry.rebuild_phases();
    entries.insert(0, entry);
}
