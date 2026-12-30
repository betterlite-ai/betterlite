mod constructors;

use std::collections::{BTreeMap, BTreeSet};

use betterlite_config::sections::callback_settings::names::CallbackName;
use betterlite_config::sections::pointfive_params::PointFiveInitParams;
use betterlite_config::sections::settings::JsonValue;
use betterlite_logging::finops::pointfive::logger::client::{
    ENV_REFERENCE_PREFIX, POINTFIVE_API_KEY_VARIABLE,
};
use betterlite_router::prompt_dispatch::known_callbacks::KNOWN_CALLBACKS;
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize as _;

use self::constructors::constructible;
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
    pub(crate) admitted: BTreeSet<CallbackEvent>,
}

// What one database registration decided: its pending lists, the events whose Vantage logger it owns, and the startup strings its logger removed
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Marks {
    pub(crate) reserved: BTreeSet<CallbackList>,
    pub(crate) admitted: BTreeSet<CallbackEvent>,
    pub(crate) removed: BTreeSet<(CallbackEvent, String)>,
}

impl<'env> Pending<'env> {
    // Each kept registration carries its pending lists, its Vantage events and the strings it removed into the next sync
    pub(crate) fn kept(
        environment: &'env Env,
        pointfive_key: bool,
        registrations: &BTreeMap<(CallbackSetting, String), DatabaseRegistration>,
    ) -> Self {
        let mut slots = BTreeSet::new();
        let mut removed = BTreeSet::new();
        let mut admitted = BTreeSet::new();
        for ((_, name), entry) in registrations {
            for &list in &entry.marks.reserved {
                slots.insert((list, name.clone()));
            }
            removed.extend(entry.marks.removed.iter().cloned());
            admitted.extend(&entry.marks.admitted);
        }
        Self {
            environment,
            pointfive_key,
            initialized: BTreeSet::new(),
            slots,
            removed,
            admitted,
        }
    }

    pub(crate) fn initializes(&self, name: &str) -> bool {
        CallbackName::from_name(name)
            .is_some_and(|callback| constructible(callback, self.environment, self.pointfive_key))
    }

    // _add_custom_logger_callback_to_specific_event adds the logger to each list of the event that still has room and a started logger, and a kept logger keeps its lists
    pub(crate) fn hold(
        &mut self,
        name: &str,
        event: CallbackEvent,
        room: Option<[bool; 2]>,
        marks: &mut Marks,
    ) {
        let Some(fits) = room else {
            return;
        };
        for (list, open) in event.lists().into_iter().zip(fits) {
            let slot = (list, name.to_owned());
            if open {
                self.slots.insert(slot);
                marks.reserved.insert(list);
            } else {
                self.slots.remove(&slot);
                marks.reserved.remove(&list);
            }
        }
    }

    // A database name LiteLLM builds for the event: skipped while the event lists its class, otherwise it holds the room left and drops the startup strings
    pub(crate) fn attempt(
        &mut self,
        vantage: Option<&VantageRegistration>,
        lists: &dyn CallbackLists,
        (name, event): (&str, CallbackEvent),
        marks: &mut Marks,
    ) {
        let startup = vantage
            .map(|own| replayed(own, &lists.entries()))
            .unwrap_or_default();
        let class = |entry: &CallbackEntry| matches!(entry, CallbackEntry::Logger(found) if found.class_name == name);
        let fresh = name == CallbackName::DatadogLlmObservability.as_str();
        let cached =
            !fresh && (self.initialized.contains(name) || startup.initialized.contains(name));
        let starts = cached || self.initializes(name);
        if !starts && (fresh || needs_cache(name) || name == CallbackName::Mavvrik.as_str()) {
            return;
        }
        lists.add_custom_logger(name, event);
        let entries = lists.entries();
        let built = entries
            .iter()
            .any(|(list, entry)| event.lists().contains(list) && class(entry));
        if !built && !starts {
            return;
        }
        if !fresh {
            self.initialized.insert(name.to_owned());
        }
        let exists = startup
            .lists
            .iter()
            .any(|(list, item)| event.lists().contains(list) && class(item));
        let room = self.room(vantage, &entries, (name, event), built || exists);
        self.hold(name, event, room, marks);
        let removed = (event, name.to_owned());
        if !exists && self.removed.insert(removed.clone()) {
            marks.removed.insert(removed);
        }
    }

    fn room(
        &self,
        vantage: Option<&VantageRegistration>,
        entries: &[(CallbackList, CallbackEntry)],
        (name, event): (&str, CallbackEvent),
        listed: bool,
    ) -> Option<[bool; 2]> {
        let waiting = event
            .lists()
            .iter()
            .any(|&list| self.slots.contains(&(list, name.to_owned())));
        match vantage {
            Some(_) if !listed && waiting => None,
            Some(own) if !listed => {
                let held = occupancy(own, entries, event, self, name);
                Some(held.map(|count| count < own.settings.max_callbacks))
            }
            Some(_) | None => Some([false; 2]),
        }
    }
}

// Only general startup supplies the usage cache the two limiters require.
pub(super) fn needs_cache(name: &str) -> bool {
    matches!(
        CallbackName::from_name(name),
        Some(CallbackName::DynamicRateLimiter | CallbackName::DynamicRateLimiterV3)
    )
}

// Each list of the event holds what startup left in it, the registry entries startup did not list, and the slots of loggers still waiting to build
pub(crate) fn occupancy(
    vantage: &VantageRegistration,
    entries: &[(CallbackList, CallbackEntry)],
    event: CallbackEvent,
    pending: &Pending<'_>,
    name: &str,
) -> [usize; 2] {
    let startup = replayed(vantage, entries).lists;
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
        let waiting: Vec<&str> = pending
            .slots
            .iter()
            .filter(|(slot, held)| *slot == list && held != name)
            .map(|(_, held)| held.as_str())
            .collect();
        let registered = entries.iter().filter(|(at, entry)| {
            let class = entry.class();
            let counted = match vantage.webhooks.get(class) {
                Some(identity) => listed.iter().any(
                    |found| matches!(found, CallbackEntry::Logger(logger) if logger == identity),
                ),
                None => listed.iter().any(|found| found.class() == class),
            };
            holds(vantage, *at, entry, list, event) && !counted && !waiting.contains(&class)
        });
        let count = registered.count();
        count
            .saturating_add(listed.len())
            .saturating_add(waiting.len())
    })
}

// PointFiveLogger takes pointfive_params.api_key, then POINTFIVE_API_KEY, and cannot build its client without one
pub(crate) fn pointfive_key(litellm_settings: Option<&JsonValue>, environment: &Env) -> bool {
    let params = litellm_settings.and_then(|settings| settings.get("pointfive_params"));
    let typed = params.and_then(|value| PointFiveInitParams::deserialize(value).ok());
    let configured = typed.and_then(|parsed| parsed.api_key).map(|key| {
        let reference = key.expose_secret().strip_prefix(ENV_REFERENCE_PREFIX);
        let variable = reference.map(str::to_owned);
        variable.map_or(key, |name| {
            SecretString::from(environment.get(&name).map_or("", String::as_str))
        })
    });
    let present = |key: &SecretString| !key.expose_secret().is_empty();
    let variable_key = environment.get(POINTFIVE_API_KEY_VARIABLE);
    let fallback = variable_key.map(|key| SecretString::from(key.as_str()));
    let chosen = configured.filter(present).or(fallback);
    chosen.is_some_and(|key| present(&key))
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
