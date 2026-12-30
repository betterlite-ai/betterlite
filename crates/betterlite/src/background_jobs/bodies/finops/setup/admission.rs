use std::collections::{BTreeMap, BTreeSet};

use betterlite_config::sections::callback_settings::Settings as CallbackSettings;
use betterlite_config::sections::callback_settings::names::CallbackName;
use betterlite_config::sections::focus_export_schedule::Settings as FocusSchedule;
use betterlite_config::sections::pointfive_params::PointFiveInitParams;
use betterlite_config::sections::settings::JsonValue;
use betterlite_env::number;
use betterlite_logging::finops::pointfive::logger::client::{
    ENV_REFERENCE_PREFIX, POINTFIVE_API_KEY_VARIABLE,
};
use betterlite_router::prompt_dispatch::known_callbacks::KNOWN_CALLBACKS;
use betterlite_server_spend::finops::vantage::store::VantageCallbackList;
use betterlite_server_spend::finops::vantage_settings::VANTAGE_CALLBACK;
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize as _;

use super::VantageRegistration;
use crate::deployment_sync::callbacks::{
    CallbackEntry, CallbackEvent, CallbackList, CallbackSetting, DatabaseRegistration,
};
use crate::lifespan::ports::Env;

// LiteLLM imports model_max_budget_limiter into litellm.callbacks; betterlite-server names its class in budget_services::model_budget::callback
const BUDGET_LIMITER: &str = "_PROXY_VirtualKeyModelMaxBudgetLimiter";

// A database logger LiteLLM initializes takes its event slots before Vantage, even while the registry cannot build it yet
pub(crate) struct Pending<'env> {
    pub(crate) environment: &'env Env,
    pub(crate) pointfive_key: bool,
    pub(crate) slots: BTreeSet<(CallbackList, String)>,
    pub(crate) yielded: BTreeSet<CallbackEvent>,
}

// What one database registration decided: its pending lists, the events Vantage joined, and where it took the stranded YAML name's place
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Marks {
    pub(crate) reserved: BTreeSet<CallbackList>,
    pub(crate) admitted: BTreeSet<CallbackEvent>,
    pub(crate) yielded: BTreeSet<CallbackEvent>,
}

impl<'env> Pending<'env> {
    // Each kept registration carries its pending lists and the YAML names it displaced into the next sync
    pub(crate) fn kept(
        environment: &'env Env,
        pointfive_key: bool,
        registrations: &BTreeMap<(CallbackSetting, String), DatabaseRegistration>,
    ) -> Self {
        let mut slots = BTreeSet::new();
        let mut yielded = BTreeSet::new();
        for ((_, name), entry) in registrations {
            for &list in &entry.marks.reserved {
                slots.insert((list, name.clone()));
            }
            yielded.extend(&entry.marks.yielded);
        }
        Self {
            environment,
            pointfive_key,
            slots,
            yielded,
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
        // CloudZero falls back to its defaults, and either OTel logger starts with the console exporter.
        (named == Some(CallbackName::Pointfive) && self.pointfive_key)
            || matches!(named, Some(CallbackName::Cloudzero | CallbackName::Otel))
    }

    // _add_custom_logger_callback_to_specific_event adds the logger to each list of the event that still has room
    pub(crate) fn hold(
        &mut self,
        name: &str,
        event: CallbackEvent,
        room: [bool; 2],
        marks: &mut Marks,
    ) {
        let starts = self.initializes(name);
        for (list, fits) in event.lists().into_iter().zip(room) {
            let slot = (list, name.to_owned());
            if starts && fits {
                self.slots.insert(slot);
                marks.reserved.insert(list);
            } else {
                self.slots.remove(&slot);
                marks.reserved.remove(&list);
            }
        }
    }
}

// A logger joins each list of the event its entries leave room in, the stranded YAML name counting until it yields
pub(crate) fn room_left(
    vantage: &VantageRegistration,
    entries: &[(CallbackList, CallbackEntry)],
    event: CallbackEvent,
    pending: &Pending<'_>,
    name: &str,
) -> [bool; 2] {
    let foreign: Vec<(CallbackList, CallbackEntry)> = entries
        .iter()
        .filter(|(_, entry)| match entry {
            CallbackEntry::Logger(found) => *found != vantage.identity,
            CallbackEntry::Name(text) => text != VANTAGE_CALLBACK,
        })
        .cloned()
        .collect();
    let slots = pending.slots.iter().filter(|(_, held)| held != name);
    let others: BTreeSet<(CallbackList, String)> = slots.cloned().collect();
    let names = vantage.yaml_names.get(&event).copied().unwrap_or_default();
    let capacity = vantage.capacity;
    let [listed, other] = occupied(&foreign, event, capacity, names, &others);
    let held = vantage.stranded.contains(&event) && !pending.yielded.contains(&event);
    [listed.saturating_add(usize::from(held)), other].map(|count| count < capacity)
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

// [the YAML name stays listed, its logger joins the list, the general YAML logger fans into it]: only the callbacks key has no limit
pub(crate) fn yaml_room(settings: &CallbackSettings, list: VantageCallbackList) -> [bool; 3] {
    let limit = settings.max_callbacks;
    let position = |names: &[String]| names.iter().position(|name| name == VANTAGE_CALLBACK);
    let named = |names: &[String]| position(names).is_some_and(|index| index < limit);
    // model_max_budget_limiter and every callbacks entry fan out before the YAML event names build their loggers
    let loggers = settings.callbacks.len().saturating_add(1);
    let joins = |names: &[String], sync: bool| {
        let ahead = position(names).map(|index| if sync { names.len() } else { index });
        ahead.is_some_and(|taken| taken.saturating_add(loggers) < limit)
    };
    let general = position(&settings.callbacks);
    let fans = |names: usize| {
        let before = general.map(|index| names.saturating_add(index).saturating_add(1));
        before.is_some_and(|taken| taken < limit)
    };
    let success = &settings.success_callback;
    let failure = &settings.failure_callback;
    match list {
        VantageCallbackList::Callbacks => [false, false, general.is_some()],
        VantageCallbackList::Success => [named(success), joins(success, true), fans(success.len())],
        VantageCallbackList::AsyncSuccess => [named(success), joins(success, false), fans(0)],
        VantageCallbackList::Failure => [named(failure), joins(failure, true), fans(failure.len())],
        VantageCallbackList::AsyncFailure => [named(failure), joins(failure, false), fans(0)],
    }
}

// Startup adds the YAML event names first, then fans every general logger into all four lists while they have room.
pub(crate) fn occupied(
    entries: &[(CallbackList, CallbackEntry)],
    event: CallbackEvent,
    capacity: usize,
    yaml_names: usize,
    pending: &BTreeSet<(CallbackList, String)>,
) -> [usize; 2] {
    let [sync, _] = event.lists();
    let general: Vec<&CallbackEntry> = entries
        .iter()
        .filter(|(list, entry)| {
            *list == CallbackList::Callbacks && matches!(entry, CallbackEntry::Logger(_))
        })
        .map(|(_, entry)| entry)
        .collect();
    let limiter = general.iter().all(|entry| entry.class() != BUDGET_LIMITER);
    let loggers = general.len().saturating_add(usize::from(limiter));
    event.lists().map(|list| {
        let listed = entries.iter().filter(|(at, entry)| {
            let reserved = pending
                .iter()
                .any(|(slot, name)| event.lists().contains(slot) && name == entry.class());
            !reserved && !general.contains(&entry) && holds(*at, entry, list, event)
        });
        let waiting = pending.iter().filter(|(slot, _)| *slot == list).count();
        let names = if list == sync { yaml_names } else { 0 };
        let fanned = loggers.min(capacity.saturating_sub(names));
        listed
            .count()
            .saturating_add(fanned)
            .saturating_add(waiting)
    })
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
