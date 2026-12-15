use std::sync::Arc;

use betterlite_logging::callback_config::{CallbackVars, FeatureFlags};
use betterlite_logging::registry::error::RegistryError;
use betterlite_logging::registry::identity::CallbackIdentity;
use betterlite_logging::registry::phases::{CallbackList as RegistryList, CallbackPhase};
use betterlite_logging::registry::sink::CallbackSink;
use betterlite_logging::registry::{CallbackRegistry, Registration};
use indexmap::IndexMap;
use tokio::sync::RwLock;

use self::access::{append_entries, logger_names, try_guard};
use super::callbacks::{CallbackEntry, CallbackEvent, CallbackList, CallbackLists};

mod access;

// LiteLLM's callback lists hold plain strings and configured logger classes; the shared registry holds both identities
pub struct RegistryCallbackLists {
    registry: Arc<RwLock<CallbackRegistry>>,
}

impl RegistryCallbackLists {
    #[must_use]
    // ast-grep-ignore: no-one-line-functions - B10299 builds this port over the one shared registry
    pub const fn new(registry: Arc<RwLock<CallbackRegistry>>) -> Self {
        Self { registry }
    }

    fn edit_entry<F>(&self, list: CallbackList, entry: &CallbackEntry, edit: F)
    where
        F: FnOnce(&mut CallbackRegistry, RegistryList, CallbackIdentity),
    {
        let Some(mut registry) = try_guard(
            self.registry.try_write(),
            format!("callback {} in {list:?}", entry_identity(entry).class_name),
        ) else {
            return;
        };
        edit(&mut registry, mapped_list(list), entry_identity(entry));
    }
}

impl CallbackLists for RegistryCallbackLists {
    fn entries(&self) -> Vec<(CallbackList, CallbackEntry)> {
        let Some(registry) = try_guard(self.registry.try_read(), "all callback lists".to_owned())
        else {
            return Vec::new();
        };
        let known_loggers = logger_names(&registry);
        let mut entries = Vec::new();
        for (list, mapped) in [
            (CallbackList::Callbacks, RegistryList::Callbacks),
            (CallbackList::SuccessCallback, RegistryList::Success),
            (CallbackList::AsyncSuccessCallback, RegistryList::Success),
            (CallbackList::FailureCallback, RegistryList::Failure),
            (CallbackList::AsyncFailureCallback, RegistryList::Failure),
        ] {
            append_entries(&registry, &known_loggers, list, mapped, &mut entries);
        }
        drop(registry);
        entries
    }

    fn add_name(&self, list: CallbackList, name: &str) {
        let Some(mut registry) = try_guard(
            self.registry.try_write(),
            format!("callback {name} in {list:?}"),
        ) else {
            return;
        };
        let mapped = mapped_list(list);
        let identity = identity_for(name);
        let outcome = registry.register(identity, CallbackSink::Tracing, mapped);
        if matches!(outcome, Registration::SkippedCapacity) {
            tracing::warn!(
                callback = name,
                list = ?list,
                "the callback name was not added because the list is full"
            );
        }
    }

    fn add_custom_logger(&self, name: &str, event: CallbackEvent) {
        let (mapped, phase) = match event {
            CallbackEvent::Success => (RegistryList::Success, CallbackPhase::Success),
            CallbackEvent::Failure => (RegistryList::Failure, CallbackPhase::Failure),
        };
        let Some(mut registry) = try_guard(
            self.registry.try_write(),
            format!("callback {name} in {mapped:?}"),
        ) else {
            return;
        };
        let identity = identity_for(name);
        let known_loggers = logger_names(&registry);
        let listed = registry
            .list_identities(mapped)
            .iter()
            .any(|existing| existing.key() == identity.key());
        if listed && known_loggers.contains(name) {
            tracing::debug!(
                callback = name,
                phase = %phase,
                "the custom logger is already registered for this phase"
            );
            return;
        }
        let displaced = listed && registry.remove_from_list(&identity, mapped);
        let outcome = registry.register_configured(
            name,
            &CallbackVars::new(),
            mapped,
            FeatureFlags {
                otel_v2_enabled: false,
            },
        );
        settle_configured(&mut registry, name, event, displaced, outcome);
    }

    #[rustfmt::skip]
    fn remove_entry(&self, list: CallbackList, entry: &CallbackEntry) {
        self.edit_entry(list, entry, move |registry, mapped, identity| {
            if !registry.remove_from_list(&identity, mapped) {
                tracing::debug!(callback = %identity.class_name, list = ?list, "the callback entry was not present in the list");
            }
        });
    }

    fn restore_entry(&self, list: CallbackList, entry: &CallbackEntry) {
        self.edit_entry(list, entry, move |registry, mapped, identity| {
            let present = registry
                .list_identities(mapped)
                .iter()
                .any(|existing| existing.key() == identity.key());
            if present {
                return;
            }
            match entry {
                CallbackEntry::Name(_) => register_plain(registry, identity, mapped),
                CallbackEntry::Logger(_) => restore_logger(registry, &identity, mapped),
            }
        });
    }
}

const fn mapped_list(list: CallbackList) -> RegistryList {
    match list {
        CallbackList::Callbacks => RegistryList::Callbacks,
        CallbackList::SuccessCallback | CallbackList::AsyncSuccessCallback => RegistryList::Success,
        CallbackList::FailureCallback | CallbackList::AsyncFailureCallback => RegistryList::Failure,
    }
}

fn identity_for(name: &str) -> CallbackIdentity {
    CallbackIdentity {
        class_name: name.to_owned(),
        attributes: IndexMap::new(),
    }
}

fn entry_identity(entry: &CallbackEntry) -> CallbackIdentity {
    match entry {
        CallbackEntry::Name(name) => identity_for(name),
        CallbackEntry::Logger(identity) => identity.clone(),
    }
}

fn settle_configured(
    registry: &mut CallbackRegistry,
    name: &str,
    event: CallbackEvent,
    displaced: bool,
    outcome: Result<Registration, RegistryError>,
) {
    let (mapped, phase) = match event {
        CallbackEvent::Success => (RegistryList::Success, CallbackPhase::Success),
        CallbackEvent::Failure => (RegistryList::Failure, CallbackPhase::Failure),
    };
    match outcome {
        Ok(Registration::Registered | Registration::AlreadyRegistered) => {}
        Ok(Registration::NotBuilt) => {
            tracing::debug!(
                callback = name,
                phase = %phase,
                "the custom logger is not built in this runtime; keeping the plain name"
            );
            restore_plain(registry, name, mapped, displaced);
        }
        Ok(Registration::SkippedCapacity) => {
            tracing::warn!(
                callback = name,
                phase = %phase,
                "the custom logger was not added because the list is full"
            );
            restore_plain(registry, name, mapped, displaced);
        }
        Err(error) => {
            tracing::error!(
                error = ?error,
                callback = name,
                phase = %phase,
                "the custom logger could not be registered"
            );
            restore_plain(registry, name, mapped, displaced);
        }
    }
}

fn restore_plain(
    registry: &mut CallbackRegistry,
    name: &str,
    mapped: RegistryList,
    displaced: bool,
) {
    if displaced {
        register_plain(registry, identity_for(name), mapped);
    }
}

fn register_plain(
    registry: &mut CallbackRegistry,
    identity: CallbackIdentity,
    mapped: RegistryList,
) {
    let outcome = registry.register(identity, CallbackSink::Tracing, mapped);
    if matches!(outcome, Registration::SkippedCapacity) {
        tracing::warn!("the callback name was not restored because the list is full");
    }
}

fn restore_logger(
    registry: &mut CallbackRegistry,
    identity: &CallbackIdentity,
    mapped: RegistryList,
) {
    let outcome = registry.register_configured(
        &identity.class_name,
        &CallbackVars::new(),
        mapped,
        FeatureFlags {
            otel_v2_enabled: false,
        },
    );
    if let Err(error) = outcome {
        tracing::error!(
            error = ?error,
            callback = %identity.class_name,
            "the custom logger could not be restored"
        );
    }
}

mod tests;
