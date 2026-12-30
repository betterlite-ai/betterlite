use std::collections::BTreeSet;

use betterlite_config::sections::callback_settings::Settings as CallbackSettings;
use betterlite_config::sections::callback_settings::names::CallbackName;
use betterlite_config::sections::focus_export_schedule::Settings as FocusSchedule;
use betterlite_config::sections::pointfive_params::PointFiveInitParams;
use betterlite_config::sections::settings::JsonValue;
use betterlite_logging::finops::pointfive::logger::client::{
    ENV_REFERENCE_PREFIX, POINTFIVE_API_KEY_VARIABLE,
};
use betterlite_router::prompt_dispatch::known_callbacks::KNOWN_CALLBACKS;
use betterlite_server_spend::finops::vantage::store::VantageCallbackList;
use betterlite_server_spend::finops::vantage_settings::VANTAGE_CALLBACK;
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize as _;

use crate::deployment_sync::callbacks::{CallbackEntry, CallbackEvent, CallbackList};
use crate::lifespan::ports::Env;

// A database logger LiteLLM initializes takes its event slots before Vantage, even while the registry cannot build it yet
pub(crate) struct Pending<'env> {
    pub(crate) environment: &'env Env,
    pub(crate) pointfive_key: bool,
    pub(crate) slots: BTreeSet<(CallbackEvent, String)>,
}

impl Pending<'_> {
    pub(crate) fn initializes(&self, name: &str) -> bool {
        let named = CallbackName::from_name(name);
        if named == Some(CallbackName::Focus) {
            return FocusSchedule::from_environment(self.environment).is_ok();
        }
        if named == Some(CallbackName::Openmeter) {
            let key = self.environment.get("OPENMETER_API_KEY");
            return key.is_some_and(|value| !value.is_empty());
        }
        // CloudZero falls back to its defaults, and either OTel logger starts with the console exporter.
        (named == Some(CallbackName::Pointfive) && self.pointfive_key)
            || matches!(named, Some(CallbackName::Cloudzero | CallbackName::Otel))
    }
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

// _check_callback_list_size: a YAML event name joins its list only while the list has room
pub(crate) fn listed_within(names: &[String], limit: usize) -> bool {
    let position = names.iter().position(|name| name == VANTAGE_CALLBACK);
    position.is_some_and(|index| index < limit)
}

// The YAML callbacks key extends litellm.callbacks with no limit, and the logger then fans into each event list that has room.
pub(crate) fn yaml_fits(settings: &CallbackSettings, list: VantageCallbackList) -> bool {
    let limit = settings.max_callbacks;
    let general = settings
        .callbacks
        .iter()
        .position(|name| name == VANTAGE_CALLBACK);
    // model_max_budget_limiter joins litellm.callbacks at import, ahead of every YAML logger
    let fans = |names: usize| {
        let before = general.map(|index| names.saturating_add(index).saturating_add(1));
        before.is_some_and(|taken| taken < limit)
    };
    let success = &settings.success_callback;
    let failure = &settings.failure_callback;
    match list {
        VantageCallbackList::Callbacks => general.is_some(),
        VantageCallbackList::Success => listed_within(success, limit) || fans(success.len()),
        VantageCallbackList::AsyncSuccess => listed_within(success, limit) || fans(0),
        VantageCallbackList::Failure => listed_within(failure, limit) || fans(failure.len()),
        VantageCallbackList::AsyncFailure => listed_within(failure, limit) || fans(0),
    }
}

// Startup adds the YAML event names first, then fans every general logger into all four lists while they have room.
pub(crate) fn occupied(
    entries: &[(CallbackList, CallbackEntry)],
    event: CallbackEvent,
    capacity: usize,
    yaml_names: usize,
    pending: &BTreeSet<(CallbackEvent, String)>,
) -> [usize; 2] {
    let [sync, _] = event.lists();
    let general: Vec<&CallbackEntry> = entries
        .iter()
        .filter(|(list, entry)| {
            *list == CallbackList::Callbacks && matches!(entry, CallbackEntry::Logger(_))
        })
        .map(|(_, entry)| entry)
        .filter(|entry| entry.class() != VANTAGE_CALLBACK)
        .collect();
    let reserved = pending.iter().filter(|(slot, _)| *slot == event);
    let waiting = reserved.count();
    event.lists().map(|list| {
        let listed = entries.iter().filter(|(at, entry)| {
            let skipped = entry.class() == VANTAGE_CALLBACK
                || general.contains(&entry)
                || pending.contains(&(event, entry.class().to_owned()));
            !skipped && holds(*at, entry, list, event)
        });
        let names = if list == sync { yaml_names } else { 0 };
        let fanned = general.len().min(capacity.saturating_sub(names));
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
