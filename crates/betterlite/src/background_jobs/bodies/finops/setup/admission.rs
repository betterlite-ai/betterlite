mod constructors;

use std::collections::{BTreeMap, BTreeSet};

use betterlite_config::sections::callback_settings::names::CallbackName;
use betterlite_config::sections::pointfive_params::PointFiveInitParams;
use betterlite_config::sections::settings::JsonValue;
use betterlite_logging::finops::pointfive::logger::client::{
    ENV_REFERENCE_PREFIX, POINTFIVE_API_KEY_VARIABLE,
};
use betterlite_router::prompt_dispatch::known_callbacks::KNOWN_CALLBACKS;
use secrecy::ExposeSecret as _;
use serde::Deserialize as _;

use self::constructors::{Construction, constructible};
use super::VantageRegistration;
use super::startup::{replayed, success_list};
use crate::deployment_sync::callbacks::{
    CallbackEntry, CallbackEvent, CallbackList, CallbackLists, CallbackSetting,
    DatabaseRegistration,
};
use crate::lifespan::ports::Env;

// A database logger LiteLLM initializes takes its event slots before Vantage, even while the registry cannot build it yet
pub(crate) struct Pending<'env> {
    pub(crate) environment: &'env Env,
    pub(crate) pointfive_key: bool,
    pub(crate) initialized: BTreeSet<String>,
    pub(crate) slots: BTreeSet<(CallbackList, String)>,
    pub(crate) removed: BTreeSet<(CallbackEvent, String)>,
}

// Each registration owns its slots and the names it displaced until the setting is removed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Marks {
    pub(crate) reserved: BTreeSet<CallbackList>,
    pub(crate) removed: BTreeSet<(CallbackEvent, String)>,
}

impl<'env> Pending<'env> {
    // Kept registrations already occupy their slots before new names compete for the remaining room.
    pub(crate) fn kept(
        environment: &'env Env,
        pointfive_key: bool,
        registrations: &BTreeMap<(CallbackSetting, String), DatabaseRegistration>,
    ) -> Self {
        let mut slots = BTreeSet::new();
        let mut removed = BTreeSet::new();
        for ((_, name), entry) in registrations {
            for &list in &entry.marks.reserved {
                slots.insert((list, name.clone()));
            }
            removed.extend(entry.marks.removed.iter().cloned());
        }
        Self {
            environment,
            pointfive_key,
            initialized: BTreeSet::new(),
            slots,
            removed,
        }
    }

    pub(crate) fn initializes(&self, name: &str) -> bool {
        CallbackName::from_name(name).is_some_and(|callback| {
            constructible(callback, self.environment, self.pointfive_key) == Construction::Ready
        })
    }

    fn resolve(&self, name: &str, startup: &BTreeSet<String>) -> Construction {
        let Some(callback) = CallbackName::from_name(name) else {
            return Construction::Invalid;
        };
        let current = constructible(callback, self.environment, self.pointfive_key);
        // These integrations check their environment before looking for a reusable logger.
        let checks_first = matches!(
            callback,
            CallbackName::Signoz
                | CallbackName::Logfire
                | CallbackName::Langtrace
                | CallbackName::DatadogLlmObservability
        );
        if !checks_first && (self.initialized.contains(name) || startup.contains(name)) {
            Construction::Ready
        } else {
            current
        }
    }

    // A logger present on either list keeps that exact placement on the next sync.
    pub(super) fn reserved(&self, name: &str, event: CallbackEvent) -> bool {
        self.slots
            .iter()
            .any(|(list, held)| held == name && event.lists().contains(list))
    }

    pub(crate) fn attempt(
        &mut self,
        vantage: Option<&VantageRegistration>,
        lists: &dyn CallbackLists,
        (name, event): (&str, CallbackEvent),
        marks: &mut Marks,
    ) {
        let before = lists.entries();
        let startup = vantage
            .map(|own| replayed(own, &before, &self.slots))
            .unwrap_or_default();
        let status = self.resolve(name, &startup.initialized);
        if status == Construction::Invalid || has_logger(&before, name, event) {
            return;
        }
        let kept = has_logger(&startup.lists, name, event) || self.reserved(name, event);
        let room = vantage.map_or([true; 2], |own| {
            let held = occupancy(own, &before, event, self, &startup.lists);
            held.map(|count| count < own.settings.max_callbacks)
        });
        if (kept || room.contains(&true))
            && vantage
                .is_none_or(|own| registry_room(&before, name, event, own.settings.max_callbacks))
        {
            lists.add_custom_logger(name, event);
        }
        let entries = lists.entries();
        if status == Construction::Registry && !has_logger(&entries, name, event) {
            return;
        }
        self.initialized.insert(name.to_owned());
        if let Some(own) = vantage.filter(|_| !kept) {
            self.reserve(name, event, room, marks);
            if !own.webhooks.contains_key(name) {
                self.displace(lists, entries, (name, event), marks);
            }
        }
    }

    // Even a constructed logger that lost both slots displaces its matching YAML string.
    fn displace(
        &mut self,
        lists: &dyn CallbackLists,
        entries: Vec<(CallbackList, CallbackEntry)>,
        (name, event): (&str, CallbackEvent),
        marks: &mut Marks,
    ) {
        let removed = (event, name.to_owned());
        if self.removed.insert(removed.clone()) {
            marks.removed.insert(removed);
        }
        for (list, entry) in entries {
            if event.lists().contains(&list)
                && matches!(&entry, CallbackEntry::Name(text) if text == name)
            {
                lists.remove_entry(list, &entry);
            }
        }
    }

    pub(super) fn reserve(
        &mut self,
        name: &str,
        event: CallbackEvent,
        room: [bool; 2],
        marks: &mut Marks,
    ) {
        for (list, open) in event.lists().into_iter().zip(room) {
            if open {
                self.slots.insert((list, name.to_owned()));
                marks.reserved.insert(list);
            }
        }
    }
}

// Sync sees the merged settings before the server installs the YAML loggers.
pub(crate) fn yaml_webhook(
    startup: &VantageRegistration,
    setting: CallbackSetting,
    name: &str,
) -> bool {
    let names = match setting {
        CallbackSetting::Callbacks => &startup.settings.callbacks,
        CallbackSetting::SuccessCallback => &startup.settings.success_callback,
        CallbackSetting::FailureCallback => &startup.settings.failure_callback,
    };
    startup.webhooks.contains_key(name) && names.iter().any(|alias| alias == name)
}

fn has_logger(entries: &[(CallbackList, CallbackEntry)], name: &str, event: CallbackEvent) -> bool {
    entries.iter().any(|(list, item)| {
        event.lists().contains(list)
            && matches!(item, CallbackEntry::Logger(found) if found.class_name == name)
    })
}

// The synchronous view includes every merged registry entry. A matching string will be replaced.
fn registry_room(
    entries: &[(CallbackList, CallbackEntry)],
    name: &str,
    event: CallbackEvent,
    limit: usize,
) -> bool {
    let [sync, _] = event.lists();
    let occupied = entries.iter().filter(|(list, entry)| {
        *list == sync && !matches!(entry, CallbackEntry::Name(text) if text == name)
    });
    occupied.count() < limit
}

// Only general startup supplies the usage cache the two limiters require.
pub(super) fn needs_cache(name: &str) -> bool {
    matches!(
        CallbackName::from_name(name),
        Some(CallbackName::DynamicRateLimiter | CallbackName::DynamicRateLimiterV3)
    )
}

// The registry merges each pair of lists, so a database logger's own reservations decide which lists count it.
pub(crate) fn occupancy(
    vantage: &VantageRegistration,
    entries: &[(CallbackList, CallbackEntry)],
    event: CallbackEvent,
    pending: &Pending<'_>,
    startup: &[(CallbackList, CallbackEntry)],
) -> [usize; 2] {
    event.lists().map(|list| {
        let listed: Vec<&CallbackEntry> = startup
            .iter()
            .filter(|(at, item)| {
                let removed = (event, item.class().to_owned());
                let text = matches!(item, CallbackEntry::Name(_));
                *at == list && !(text && pending.removed.contains(&removed))
            })
            .map(|(_, item)| item)
            .collect();
        let reserved = pending
            .slots
            .iter()
            .filter(|(slot, _)| *slot == list)
            .count();
        let registered = entries.iter().filter(|(at, entry)| {
            let class = entry.class();
            let counted = match vantage.webhooks.get(class) {
                Some(identity) => listed.iter().any(
                    |found| matches!(found, CallbackEntry::Logger(logger) if logger == identity),
                ),
                None => listed.iter().any(|found| found.class() == class),
            };
            holds(vantage, *at, entry, list, event) && !counted && !pending.reserved(class, event)
        });
        let count = registered.count().saturating_add(listed.len());
        count.saturating_add(reserved)
    })
}

// PointFiveLogger takes pointfive_params.api_key, then POINTFIVE_API_KEY, and cannot build its client without one
pub(crate) fn pointfive_key(litellm_settings: Option<&JsonValue>, environment: &Env) -> bool {
    let params = litellm_settings.and_then(|settings| settings.get("pointfive_params"));
    let typed = params.and_then(|value| PointFiveInitParams::deserialize(value).ok());
    let present = |name: &str| environment.get(name).is_some_and(|value| !value.is_empty());
    let configured = typed.and_then(|parsed| parsed.api_key).is_some_and(|key| {
        let text = key.expose_secret();
        text.strip_prefix(ENV_REFERENCE_PREFIX)
            .map_or(!text.is_empty(), present)
    });
    configured || present(POINTFIVE_API_KEY_VARIABLE)
}

// The merged registry can report an async YAML webhook in the synchronous list too.
fn holds(
    vantage: &VantageRegistration,
    at: CallbackList,
    entry: &CallbackEntry,
    list: CallbackList,
    event: CallbackEvent,
) -> bool {
    let named = CallbackName::from_name(entry.class());
    let plain = named.is_some_and(|name| !KNOWN_CALLBACKS.contains(&name.as_str()));
    let [sync, _] = event.lists();
    let target = match event {
        CallbackEvent::Success => success_list(entry.class()),
        CallbackEvent::Failure => sync,
    };
    if plain || (target != sync && vantage.webhooks.contains_key(entry.class())) {
        at == sync && list == target
    } else {
        at == list
    }
}
