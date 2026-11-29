use std::collections::BTreeMap;
use std::sync::Mutex;

use betterlite_logging::registry::identity::CallbackIdentity;
use indexmap::IndexMap;

use crate::deployment_sync::callbacks::{
    CallbackEntry, CallbackEvent, CallbackList, CallbackLists,
};
use crate::deployment_sync::lock;

// LiteLLM's module-level callback lists plus the logging_callback_manager edits the sync makes
#[derive(Default)]
pub(crate) struct MemoryCallbacks {
    lists: Mutex<BTreeMap<CallbackList, Vec<CallbackEntry>>>,
}

impl MemoryCallbacks {
    pub(crate) fn entries_of(&self, list: CallbackList) -> Vec<CallbackEntry> {
        lock(&self.lists).get(&list).cloned().unwrap_or_default()
    }

    pub(crate) fn seed(&self, list: CallbackList, entry: CallbackEntry) {
        lock(&self.lists).entry(list).or_default().push(entry);
    }
}

impl CallbackLists for MemoryCallbacks {
    fn entries(&self) -> Vec<(CallbackList, CallbackEntry)> {
        lock(&self.lists)
            .iter()
            .flat_map(|(list_id, entries)| {
                let list = *list_id;
                entries.iter().map(move |entry| (list, entry.clone()))
            })
            .collect()
    }

    fn add_name(&self, list: CallbackList, name: &str) {
        let mut lists = lock(&self.lists);
        let entries = lists.entry(list).or_default();
        let entry = CallbackEntry::Name(name.to_owned());
        if !entries.contains(&entry) {
            entries.push(entry);
        }
        drop(lists);
    }

    fn add_custom_logger(&self, name: &str, event: CallbackEvent) {
        let identity = CallbackIdentity {
            class_name: name.to_owned(),
            attributes: IndexMap::new(),
        };
        let mut lists = lock(&self.lists);
        for list in event_lists(event) {
            let entries = lists.entry(list).or_default();
            let displaced = CallbackEntry::Name(name.to_owned());
            entries.retain(|entry| *entry != displaced);
            let logger = CallbackEntry::Logger(identity.clone());
            if !entries.contains(&logger) {
                entries.push(logger);
            }
        }
        drop(lists);
    }

    fn remove_entry(&self, list: CallbackList, entry: &CallbackEntry) {
        if let Some(entries) = lock(&self.lists).get_mut(&list) {
            entries.retain(|found| found != entry);
        }
    }

    fn restore_entry(&self, list: CallbackList, entry: &CallbackEntry) {
        let mut lists = lock(&self.lists);
        let entries = lists.entry(list).or_default();
        if !entries.contains(entry) {
            entries.push(entry.clone());
        }
        drop(lists);
    }
}

const fn event_lists(event: CallbackEvent) -> [CallbackList; 2] {
    match event {
        CallbackEvent::Success => [
            CallbackList::SuccessCallback,
            CallbackList::AsyncSuccessCallback,
        ],
        CallbackEvent::Failure => [
            CallbackList::FailureCallback,
            CallbackList::AsyncFailureCallback,
        ],
    }
}

pub(crate) fn logger_entry(name: &str) -> CallbackEntry {
    CallbackEntry::Logger(CallbackIdentity {
        class_name: name.to_owned(),
        attributes: IndexMap::new(),
    })
}
