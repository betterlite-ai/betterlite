#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::mpsc::sync_channel;
use std::sync::{Arc, RwLock};
use std::thread;

use betterlite_config::sections::settings::JsonValue;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::resolver::LoggerResolver;
use betterlite_logging::registry::CallbackRegistry;
use betterlite_logging::registry::error::RegistryError;
use betterlite_logging::registry::identity::CallbackIdentity;
use betterlite_logging::registry::phases::{CallbackList as RegistryList, CallbackPhase};
use indexmap::IndexMap;

use super::RegistryCallbackLists;
use crate::db_config_overlay::route_installer::tests::capture_logs;
use crate::deployment_sync::callbacks::{
    CallbackEntry, CallbackEvent, CallbackList, CallbackLists, CallbackState,
};

struct NamedLogger {
    name: String,
}

impl CallbackLogger for NamedLogger {
    fn callback_name(&self) -> &str {
        &self.name
    }
}

struct NamedResolver {
    known: BTreeSet<String>,
}

impl LoggerResolver for NamedResolver {
    fn resolve(
        &self,
        name: &str,
        _params: &BTreeMap<String, String>,
    ) -> Result<Option<Arc<dyn CallbackLogger>>, RegistryError> {
        if self.known.contains(name) {
            return Ok(Some(Arc::new(NamedLogger {
                name: name.to_owned(),
            })));
        }
        Ok(None)
    }
}

fn registry_with(known: &[&str]) -> Arc<RwLock<CallbackRegistry>> {
    let resolver = NamedResolver {
        known: known.iter().map(|name| (*name).to_owned()).collect(),
    };
    Arc::new(RwLock::new(
        CallbackRegistry::new(100).with_resolver(Arc::new(resolver)),
    ))
}

fn identity(name: &str) -> CallbackIdentity {
    CallbackIdentity {
        class_name: name.to_owned(),
        attributes: IndexMap::new(),
    }
}

fn settings(text: &str) -> JsonValue {
    serde_json::from_str(text).unwrap()
}

fn named(list: CallbackList, name: &str) -> (CallbackList, CallbackEntry) {
    (list, CallbackEntry::Name(name.to_owned()))
}

fn logger(list: CallbackList, name: &str) -> (CallbackList, CallbackEntry) {
    (list, CallbackEntry::Logger(identity(name)))
}

fn logger_count(
    entries: &[(CallbackList, CallbackEntry)],
    list: CallbackList,
    entry: &CallbackEntry,
) -> usize {
    entries
        .iter()
        .filter(|stored| stored.0 == list && stored.1 == *entry)
        .count()
}

#[tokio::test]
async fn add_name_registers_a_name_only_once() {
    let registry = registry_with(&[]);
    let lists = RegistryCallbackLists::new(Arc::clone(&registry));

    lists.add_name(CallbackList::SuccessCallback, "custom_callback");
    lists.add_name(CallbackList::SuccessCallback, "custom_callback");

    let stored = registry.read().unwrap();
    let identities = stored.list_identities(RegistryList::Success);
    assert_eq!(identities.len(), 1);
    assert_eq!(identities[0].class_name, "custom_callback");
    drop(stored);
    assert_eq!(
        lists.entries(),
        vec![named(CallbackList::SuccessCallback, "custom_callback")]
    );
}

#[tokio::test]
async fn custom_logger_displaces_plain_name_and_restore_brings_it_back() {
    let registry = registry_with(&["langfuse"]);
    let lists: Arc<dyn CallbackLists> = Arc::new(RegistryCallbackLists::new(Arc::clone(&registry)));
    lists.add_name(CallbackList::SuccessCallback, "langfuse");
    let mut state = CallbackState::new(Arc::clone(&lists));

    state
        .sync(Some(&settings(r#"{"success_callback":["langfuse"]}"#)))
        .unwrap();
    let registered = lists.entries();
    assert!(registered.contains(&logger(CallbackList::SuccessCallback, "langfuse")));
    assert!(registered.contains(&logger(CallbackList::AsyncSuccessCallback, "langfuse")));
    assert!(!registered.contains(&named(CallbackList::SuccessCallback, "langfuse")));

    state
        .sync(Some(&settings(r#"{"success_callback":[]}"#)))
        .unwrap();
    assert_eq!(
        lists.entries(),
        vec![named(CallbackList::SuccessCallback, "langfuse")]
    );
    assert!(
        registry
            .read()
            .unwrap()
            .loggers(CallbackPhase::Success)
            .is_empty()
    );
}

#[tokio::test]
async fn custom_logger_reaches_both_events_only_once() {
    let registry = registry_with(&["langfuse"]);
    let lists = RegistryCallbackLists::new(Arc::clone(&registry));

    lists.add_custom_logger("langfuse", CallbackEvent::Success);
    lists.add_custom_logger("langfuse", CallbackEvent::Success);
    lists.add_custom_logger("langfuse", CallbackEvent::Failure);
    lists.add_custom_logger("langfuse", CallbackEvent::Failure);

    let entries = lists.entries();
    let logger = CallbackEntry::Logger(identity("langfuse"));
    assert_eq!(
        logger_count(&entries, CallbackList::SuccessCallback, &logger),
        1
    );
    assert_eq!(
        logger_count(&entries, CallbackList::AsyncSuccessCallback, &logger),
        1
    );
    assert_eq!(
        logger_count(&entries, CallbackList::FailureCallback, &logger),
        1
    );
    assert_eq!(
        logger_count(&entries, CallbackList::AsyncFailureCallback, &logger),
        1
    );
    let stored = registry.read().unwrap();
    assert_eq!(stored.list_identities(RegistryList::Success).len(), 1);
    assert_eq!(stored.list_identities(RegistryList::Failure).len(), 1);
}

#[tokio::test]
async fn unbuilt_logger_leaves_the_plain_name_in_place() {
    let registry = registry_with(&[]);
    let lists = RegistryCallbackLists::new(Arc::clone(&registry));
    lists.add_name(CallbackList::SuccessCallback, "langfuse");

    lists.add_custom_logger("langfuse", CallbackEvent::Success);

    assert_eq!(
        lists.entries(),
        vec![named(CallbackList::SuccessCallback, "langfuse")]
    );
}

#[test]
fn configured_logger_replaces_the_unresolved_name() {
    let lists = RegistryCallbackLists::new(registry_with(&["langfuse"]));
    lists.add_name(CallbackList::SuccessCallback, "langfuse");
    lists.add_custom_logger("langfuse", CallbackEvent::Success);
    assert!(
        lists
            .entries()
            .contains(&logger(CallbackList::SuccessCallback, "langfuse"))
    );
}

#[test]
fn removal_reports_only_missing_entries_and_restores_beside_other_names() {
    let lists = RegistryCallbackLists::new(registry_with(&[]));
    let list = CallbackList::FailureCallback;
    let entry = CallbackEntry::Name("second".to_owned());
    lists.add_name(list, "first");
    lists.add_name(list, "second");
    let (logs, _guard) = capture_logs();
    lists.remove_entry(list, &entry);
    assert!(!logs.text().contains("the callback entry was not present"));
    lists.remove_entry(list, &entry);
    assert!(logs.text().contains("the callback entry was not present"));
    lists.restore_entry(list, &entry);
    assert_eq!(
        lists.entries(),
        vec![named(list, "first"), named(list, "second")]
    );
}

#[tokio::test]
async fn missing_resolver_leaves_the_plain_name_in_place() {
    let registry = Arc::new(RwLock::new(CallbackRegistry::new(100)));
    let lists = RegistryCallbackLists::new(Arc::clone(&registry));
    lists.add_name(CallbackList::SuccessCallback, "langfuse");

    lists.add_custom_logger("langfuse", CallbackEvent::Success);

    assert_eq!(
        lists.entries(),
        vec![named(CallbackList::SuccessCallback, "langfuse")]
    );
}

#[tokio::test]
async fn remove_and_restore_cover_names_and_loggers() {
    let registry = registry_with(&["langfuse"]);
    let lists = RegistryCallbackLists::new(Arc::clone(&registry));
    lists.add_name(CallbackList::FailureCallback, "plain_name");
    let plain = CallbackEntry::Name("plain_name".to_owned());

    lists.remove_entry(CallbackList::FailureCallback, &plain);
    assert!(lists.entries().is_empty());
    lists.restore_entry(CallbackList::FailureCallback, &plain);
    lists.restore_entry(CallbackList::FailureCallback, &plain);
    assert_eq!(
        lists.entries(),
        vec![named(CallbackList::FailureCallback, "plain_name")]
    );

    lists.add_custom_logger("langfuse", CallbackEvent::Success);
    let logger_entry = CallbackEntry::Logger(identity("langfuse"));
    lists.remove_entry(CallbackList::SuccessCallback, &logger_entry);
    lists.remove_entry(CallbackList::AsyncSuccessCallback, &logger_entry);
    assert!(
        lists
            .entries()
            .iter()
            .all(|(_, entry)| *entry == CallbackEntry::Name("plain_name".to_owned()))
    );

    lists.restore_entry(CallbackList::SuccessCallback, &logger_entry);
    lists.restore_entry(CallbackList::SuccessCallback, &logger_entry);
    let restored = lists.entries();
    assert!(restored.contains(&(CallbackList::SuccessCallback, logger_entry.clone())));
    assert!(restored.contains(&(CallbackList::AsyncSuccessCallback, logger_entry)));
}

#[test]
fn a_held_read_guard_makes_the_sync_write_wait_and_register() {
    let registry = registry_with(&[]);
    let lists = RegistryCallbackLists::new(Arc::clone(&registry));
    let (held_sender, held) = sync_channel(1);
    let (release, released) = sync_channel(1);
    thread::scope(|scope| {
        let reader = &registry;
        scope.spawn(move || {
            let guard = reader.read().unwrap();
            held_sender.send(()).unwrap();
            released.recv().unwrap();
            drop(guard);
        });
        held.recv().unwrap();
        release.send(()).unwrap();
        lists.add_name(CallbackList::SuccessCallback, "waiting_name");
    });
    assert_eq!(
        lists.entries(),
        vec![named(CallbackList::SuccessCallback, "waiting_name")]
    );
}

#[tokio::test]
async fn callbacks_list_holds_names_and_callbacks_group_targets() {
    let registry = registry_with(&["langfuse"]);
    let lists = RegistryCallbackLists::new(Arc::clone(&registry));
    lists.add_name(CallbackList::Callbacks, "via_callbacks");
    lists.add_custom_logger("langfuse", CallbackEvent::Success);

    let entries = lists.entries();
    let callback_entries: Vec<_> = entries
        .iter()
        .filter(|(list, _)| *list == CallbackList::Callbacks)
        .collect();
    assert_eq!(callback_entries.len(), 1);
    assert_eq!(
        *callback_entries[0],
        named(CallbackList::Callbacks, "via_callbacks")
    );
}
