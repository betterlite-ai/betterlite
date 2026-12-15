use std::collections::BTreeSet;

use betterlite_logging::callback_logger::CallbackLogger as _;
use betterlite_logging::registry::CallbackRegistry;
use betterlite_logging::registry::identity::CallbackIdentity;
use betterlite_logging::registry::phases::{CallbackList as RegistryList, CallbackPhase};
use tokio::sync::{RwLock, RwLockReadGuard, RwLockWriteGuard};

use crate::deployment_sync::callbacks::{CallbackEntry, CallbackList};

pub(super) fn logger_names(registry: &CallbackRegistry) -> BTreeSet<String> {
    CallbackPhase::ALL
        .iter()
        .flat_map(|phase| registry.loggers(*phase))
        .map(|logger| logger.callback_name().to_owned())
        .collect()
}

pub(super) fn read_guard(
    registry: &RwLock<CallbackRegistry>,
) -> Option<RwLockReadGuard<'_, CallbackRegistry>> {
    match registry.try_read() {
        Ok(guard) => Some(guard),
        Err(error) => {
            tracing::debug!(
                error = ?error,
                "the callback registry is busy; answering no entries"
            );
            None
        }
    }
}

pub(super) fn write_guard(
    registry: &RwLock<CallbackRegistry>,
) -> Option<RwLockWriteGuard<'_, CallbackRegistry>> {
    match registry.try_write() {
        Ok(guard) => Some(guard),
        Err(error) => {
            tracing::debug!(
                error = ?error,
                "the callback registry is busy; skipping the callback update"
            );
            None
        }
    }
}

pub(super) fn append_entries(
    registry: &CallbackRegistry,
    logger_names: &BTreeSet<String>,
    list: CallbackList,
    mapped: RegistryList,
    entries: &mut Vec<(CallbackList, CallbackEntry)>,
) {
    let async_alias = matches!(
        list,
        CallbackList::AsyncSuccessCallback | CallbackList::AsyncFailureCallback
    );
    for identity in registry.list_identities(mapped) {
        let is_logger = logger_names.contains(identity.class_name.as_str());
        if async_alias && !is_logger {
            continue;
        }
        let entry = if is_logger {
            CallbackEntry::Logger(identity.clone())
        } else {
            CallbackEntry::Name(identity.class_name.clone())
        };
        entries.push((list, entry));
    }
}
