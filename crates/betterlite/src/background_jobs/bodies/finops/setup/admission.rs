use std::collections::{BTreeMap, BTreeSet};

use betterlite_config::sections::callback_settings::names::CallbackName;
use betterlite_config::sections::focus_export_schedule::Settings as FocusSchedule;
use betterlite_config::sections::pointfive_params::PointFiveInitParams;
use betterlite_config::sections::settings::JsonValue;
use betterlite_env::number;
use betterlite_logging::finops::pointfive::logger::client::{
    ENV_REFERENCE_PREFIX, POINTFIVE_API_KEY_VARIABLE,
};
use betterlite_router::prompt_dispatch::known_callbacks::KNOWN_CALLBACKS;
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize as _;

use super::VantageRegistration;
use super::startup::{Lists, replayed};
use crate::deployment_sync::callbacks::{
    CallbackEntry, CallbackEvent, CallbackList, CallbackLists, CallbackSetting,
    DatabaseRegistration,
};
use crate::lifespan::ports::Env;

// A database logger LiteLLM initializes takes its event slots before Vantage, even while the registry cannot build it yet
pub(crate) struct Pending<'env> {
    pub(crate) environment: &'env Env,
    pub(crate) pointfive_key: bool,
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
            slots,
            removed,
            admitted,
        }
    }

    pub(crate) fn initializes(&self, name: &str) -> bool {
        let named = CallbackName::from_name(name);
        let environment = self.environment;
        if named == Some(CallbackName::Focus) {
            return FocusSchedule::from_environment(environment).is_ok();
        }
        if named == Some(CallbackName::Openmeter) {
            let key = environment.get("OPENMETER_API_KEY");
            return key.is_some_and(|value| !value.is_empty());
        }
        if named == Some(CallbackName::Mavvrik) {
            let frequency = environment.get("MAVVRIK_FOCUS_FREQUENCY");
            let rows = environment.get("MAVVRIK_FOCUS_MAX_ROWS");
            return frequency
                .is_none_or(|value| value.is_empty() || value.eq_ignore_ascii_case("daily"))
                && rows.is_none_or(|raw| number::<i64>("MAVVRIK_FOCUS_MAX_ROWS", raw).is_ok())
                && FocusSchedule::from_environment(environment).is_ok();
        }
        if named == Some(CallbackName::Langsmith) {
            let size = environment.get("LANGSMITH_BATCH_SIZE");
            return size.is_none_or(|raw| number::<i64>("LANGSMITH_BATCH_SIZE", raw).is_ok());
        }
        // CloudZero falls back to its defaults, either OTel logger starts with the console exporter, Prometheus reads settings startup validated, and the three hooks take none.
        (named == Some(CallbackName::Pointfive) && self.pointfive_key)
            || matches!(
                named,
                Some(
                    CallbackName::Cloudzero
                        | CallbackName::Otel
                        | CallbackName::Prometheus
                        | CallbackName::AnthropicCacheControlHook
                        | CallbackName::VectorStorePreCallHook
                        | CallbackName::LitellmAgent
                )
            )
    }

    // _in_memory_loggers hands back a logger startup built, or one an earlier database build marked, before any constructor runs again
    fn existing(&self, name: &str, startup: &Lists) -> bool {
        let listed = startup.iter().any(|(_, item)| {
            matches!(&item.entry, CallbackEntry::Logger(logger) if logger.class_name == name)
        });
        listed || self.removed.iter().any(|(_, held)| held == name)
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
        lists.add_custom_logger(name, event);
        let class = |list: &CallbackList, entry: &CallbackEntry| {
            event.lists().contains(list)
                && matches!(entry, CallbackEntry::Logger(found) if found.class_name == name)
        };
        let found = lists.entries();
        let startup = vantage.map(|own| replayed(own, &found)).unwrap_or_default();
        let starts = self.existing(name, &startup) || self.initializes(name);
        if !starts {
            drop_refused(lists, &found, name, &class);
        }
        let entries = lists.entries();
        let built = entries.iter().any(|(list, entry)| class(list, entry));
        let exists = startup.iter().any(|(list, item)| class(list, &item.entry));
        let waiting = event
            .lists()
            .iter()
            .any(|&list| self.slots.contains(&(list, name.to_owned())));
        let room = match vantage {
            Some(_) if waiting && !built && !exists => None,
            Some(own) if !built && !exists => {
                let held = occupancy(own, &entries, event, self, name);
                Some(held.map(|count| starts && count < own.capacity))
            }
            Some(_) | None => Some([false; 2]),
        };
        self.hold(name, event, room, marks);
        let removed = (event, name.to_owned());
        if (built || starts) && !exists && self.removed.insert(removed.clone()) {
            marks.removed.insert(removed);
        }
    }
}

// MavvrikFocusLogger raises on its settings and event setup gives the v3 limiter no usage cache, so an entry the registry built anyway goes
fn drop_refused(
    lists: &dyn CallbackLists,
    found: &[(CallbackList, CallbackEntry)],
    name: &str,
    class: &dyn Fn(&CallbackList, &CallbackEntry) -> bool,
) {
    let refused = matches!(
        CallbackName::from_name(name),
        Some(CallbackName::Mavvrik | CallbackName::DynamicRateLimiterV3)
    );
    for (list, entry) in found {
        if refused && class(list, entry) {
            lists.remove_entry(*list, entry);
        }
    }
}

// Each list of the event holds what startup left in it, the registry entries startup did not list, and the slots of loggers still waiting to build
pub(crate) fn occupancy(
    vantage: &VantageRegistration,
    entries: &[(CallbackList, CallbackEntry)],
    event: CallbackEvent,
    pending: &Pending<'_>,
    name: &str,
) -> [usize; 2] {
    // A count decides only while the event lists no logger of the name, so a webhook named vantage counts like any other logger
    let startup = replayed(vantage, entries);
    event.lists().map(|list| {
        let listed: Vec<&str> = startup
            .iter()
            .filter(|(at, item)| {
                let removed = (event, item.entry.class().to_owned());
                let gone = item.text && pending.removed.contains(&removed);
                *at == list && !gone
            })
            .map(|(_, item)| item.entry.class())
            .collect();
        let waiting: Vec<&str> = pending
            .slots
            .iter()
            .filter(|(slot, held)| *slot == list && held != name)
            .map(|(_, held)| held.as_str())
            .collect();
        let registered = entries.iter().filter(|(at, entry)| {
            let class = entry.class();
            holds(*at, entry, list, event) && !listed.contains(&class) && !waiting.contains(&class)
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

// LiteLLM keeps a name outside its compatible set as a string in one list, the asynchronous one for a dynamodb success
fn holds(
    at: CallbackList,
    entry: &CallbackEntry,
    list: CallbackList,
    event: CallbackEvent,
) -> bool {
    let named = CallbackName::from_name(entry.class());
    let plain = named.is_some_and(|name| !KNOWN_CALLBACKS.contains(&name.as_str()));
    if !plain {
        return at == list;
    }
    let [sync, _] = event.lists();
    let asynchronous = event == CallbackEvent::Success && named == Some(CallbackName::Dynamodb);
    at == sync && (list == sync) != asynchronous
}
