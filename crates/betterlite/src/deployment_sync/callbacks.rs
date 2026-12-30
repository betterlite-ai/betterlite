use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use betterlite_config::sections::settings::JsonValue;
use betterlite_logging::registry::identity::CallbackIdentity;
use betterlite_router::prompt_dispatch::known_callbacks::KNOWN_CALLBACKS;
use betterlite_server_spend::finops::vantage_settings::VANTAGE_CALLBACK;

use super::error::DeploymentSyncError;
use crate::background_jobs::bodies::finops::setup::VantageRegistration;
use crate::background_jobs::bodies::finops::setup::admission::{Pending, pointfive_key};
use crate::lifespan::ports::Env;

// _DB_CONFIG_CALLBACK_EVENT_TYPES: the three litellm_settings keys and the events each one feeds
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum CallbackSetting {
    SuccessCallback,
    FailureCallback,
    Callbacks,
}

impl CallbackSetting {
    pub const ALL: [Self; 3] = [
        Self::SuccessCallback,
        Self::FailureCallback,
        Self::Callbacks,
    ];

    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::SuccessCallback => "success_callback",
            Self::FailureCallback => "failure_callback",
            Self::Callbacks => "callbacks",
        }
    }

    // the list `existing_callbacks=getattr(litellm, setting_key)` reads before anything is added
    #[must_use]
    pub const fn existing_list(self) -> CallbackList {
        match self {
            Self::SuccessCallback => CallbackList::SuccessCallback,
            Self::FailureCallback => CallbackList::FailureCallback,
            Self::Callbacks => CallbackList::Callbacks,
        }
    }

    #[must_use]
    pub const fn events(self) -> &'static [CallbackEvent] {
        match self {
            Self::SuccessCallback => &[CallbackEvent::Success],
            Self::FailureCallback => &[CallbackEvent::Failure],
            Self::Callbacks => &[CallbackEvent::Success, CallbackEvent::Failure],
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum CallbackEvent {
    Success,
    Failure,
}

impl CallbackEvent {
    #[must_use]
    pub const fn lists(self) -> [CallbackList; 2] {
        match self {
            Self::Success => [
                CallbackList::SuccessCallback,
                CallbackList::AsyncSuccessCallback,
            ],
            Self::Failure => [
                CallbackList::FailureCallback,
                CallbackList::AsyncFailureCallback,
            ],
        }
    }
}

// _CALLBACK_LIST_NAMES: the five module-level lists a database callback can land in
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum CallbackList {
    Callbacks,
    SuccessCallback,
    FailureCallback,
    AsyncSuccessCallback,
    AsyncFailureCallback,
}

// A list entry is a plain string or a built custom-logger class, and only the class satisfies an isinstance check
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CallbackEntry {
    Name(String),
    Logger(CallbackIdentity),
}

impl CallbackEntry {
    #[must_use]
    pub fn class(&self) -> &str {
        match self {
            Self::Name(name) => name,
            Self::Logger(identity) => &identity.class_name,
        }
    }
}

// LiteLLM's module-level callback lists plus the logging_callback_manager operations the sync calls
pub trait CallbackLists: Send + Sync {
    fn entries(&self) -> Vec<(CallbackList, CallbackEntry)>;

    // add_litellm_success_callback, add_litellm_failure_callback and add_litellm_callback, without duplicates
    fn add_name(&self, list: CallbackList, name: &str);

    // _add_custom_logger_callback_to_specific_event: build the class for this event and remove the string it replaces
    fn add_custom_logger(&self, name: &str, event: CallbackEvent);

    // remove_callback_from_list_by_object(require_self=False)
    fn remove_entry(&self, list: CallbackList, entry: &CallbackEntry);

    // _restore_displaced_callback: append the entry when it is not already there
    fn restore_entry(&self, list: CallbackList, entry: &CallbackEntry);
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct DatabaseRegistration {
    pub(crate) added: Vec<(CallbackList, CallbackEntry)>,
    pub(crate) displaced: Vec<(CallbackList, CallbackEntry)>,
    pub(crate) reserved: BTreeSet<CallbackEvent>,
}

pub struct CallbackState {
    lists: Arc<dyn CallbackLists>,
    pub(crate) vantage: Option<VantageRegistration>,
    registrations: BTreeMap<(CallbackSetting, String), DatabaseRegistration>,
}

impl CallbackState {
    #[must_use]
    pub fn new(lists: Arc<dyn CallbackLists>) -> Self {
        Self {
            lists,
            vantage: None,
            registrations: BTreeMap::new(),
        }
    }

    pub(crate) fn sync_with_environment(
        &mut self,
        litellm_settings: Option<&JsonValue>,
        environment: &Env,
    ) -> Result<(), DeploymentSyncError> {
        let configured = configured_callbacks(litellm_settings)?;
        let key = pointfive_key(litellm_settings, environment);
        self.sync_registry(configured, environment, key);
        Ok(())
    }

    pub fn sync(
        &mut self,
        litellm_settings: Option<&JsonValue>,
    ) -> Result<(), DeploymentSyncError> {
        let configured = configured_callbacks(litellm_settings)?;
        self.sync_registry(configured, &Env::new(), false);
        Ok(())
    }

    // _add_callbacks_from_db_config: stale entries are undone first
    fn unregister_stale(&mut self, configured: &[(CallbackSetting, String)]) {
        let lists = self.lists.as_ref();
        self.registrations.retain(|key, registration| {
            let kept = configured.contains(key);
            if !kept {
                unregister(lists, registration);
            }
            kept
        });
    }

    // then every configured callback registers again in database order, against the room each list has left
    fn sync_registry(
        &mut self,
        configured: Vec<(CallbackSetting, String)>,
        environment: &Env,
        pointfive_key: bool,
    ) {
        self.unregister_stale(&configured);
        let kept = self.registrations.iter().flat_map(|((_, name), entry)| {
            entry.reserved.iter().map(|&event| (event, name.clone()))
        });
        let mut pending = Pending {
            environment,
            pointfive_key,
            slots: kept.collect(),
        };
        let mut next = BTreeMap::new();
        let mut vantage_events = BTreeSet::new();
        for key in configured {
            if next.contains_key(&key) {
                continue;
            }
            let mut registration = self.registrations.get(&key).cloned().unwrap_or_default();
            if let (true, Some(vantage)) = (key.1 == VANTAGE_CALLBACK, &mut self.vantage) {
                for &event in key.0.events() {
                    vantage.register_event(event, self.lists.as_ref(), &pending, &mut registration);
                }
                vantage_events.extend(key.0.events().iter().copied());
            } else {
                self.register(&key, &mut registration, &mut pending);
            }
            next.insert(key, registration);
        }
        if let Some(vantage) = &mut self.vantage {
            vantage.retain(&vantage_events);
        }
        self.registrations = next;
    }

    // Compatible names build a logger for each event, and every other name stays a string in its own list.
    fn register(
        &self,
        (setting, callback): &(CallbackSetting, String),
        registration: &mut DatabaseRegistration,
        pending: &mut Pending<'_>,
    ) {
        let before = self.lists.entries();
        if KNOWN_CALLBACKS.contains(&callback.as_str()) {
            for &event in setting.events() {
                self.lists.add_custom_logger(callback, event);
                let built = self.lists.entries().iter().any(|(list, entry)| {
                    event.lists().contains(list)
                        && matches!(entry, CallbackEntry::Logger(found) if found.class_name == *callback)
                });
                let slot = (event, callback.clone());
                if !built && pending.initializes(callback) {
                    pending.slots.insert(slot);
                    registration.reserved.insert(event);
                } else {
                    pending.slots.remove(&slot);
                    registration.reserved.remove(&event);
                }
            }
        } else {
            self.lists.add_name(setting.existing_list(), callback);
        }
        let after = self.lists.entries();
        // A name this registration added on an earlier sync and has since built is not a displaced entry
        let mut displaced = missing_from(&before, &after);
        displaced.retain(|entry| !registration.added.contains(entry));
        registration.added.extend(missing_from(&after, &before));
        registration.displaced.extend(displaced);
    }
}

// _entries_missing_from: (list, entry) pairs of `entries` whose identity is not in `others`
pub(crate) fn missing_from(
    entries: &[(CallbackList, CallbackEntry)],
    others: &[(CallbackList, CallbackEntry)],
) -> Vec<(CallbackList, CallbackEntry)> {
    entries
        .iter()
        .filter(|entry| !others.contains(entry))
        .cloned()
        .collect()
}

// _unregister_db_callback: the entries the registration added go, the entries it displaced come back
fn unregister(lists: &dyn CallbackLists, registration: &DatabaseRegistration) {
    for (list, entry) in &registration.added {
        lists.remove_entry(*list, entry);
    }
    for (list, entry) in &registration.displaced {
        lists.restore_entry(*list, entry);
    }
}

// _configured_db_callbacks: a value that is not a list configures nothing, and non-string entries are skipped
fn configured_callbacks(
    litellm_settings: Option<&JsonValue>,
) -> Result<Vec<(CallbackSetting, String)>, DeploymentSyncError> {
    let Some(value) = litellm_settings.filter(|value| !value.is_null()) else {
        return Ok(Vec::new());
    };
    let JsonValue::Object(settings) = value else {
        return Err(DeploymentSyncError::NotAMapping {
            field: "litellm_settings",
        });
    };
    let mut configured = Vec::new();
    for setting in CallbackSetting::ALL {
        let Some(JsonValue::Array(entries)) = settings.get(setting.name()) else {
            continue;
        };
        for entry in entries {
            if let JsonValue::String(name) = entry {
                configured.push((setting, name.clone()));
            }
        }
    }
    Ok(configured)
}
