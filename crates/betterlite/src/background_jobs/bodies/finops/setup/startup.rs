use std::collections::{BTreeMap, BTreeSet};

use betterlite_config::sections::callback_settings::Settings as CallbackSettings;
use betterlite_config::sections::callback_settings::generic_api::GenericApiEntry;
use betterlite_config::sections::callback_settings::names::CallbackName;
use betterlite_logging::generic_api_logger::compat_callbacks::{
    CompatibleCallbacks, is_callback_compatible,
};
use betterlite_logging::generic_api_logger::generic_settings::ENDPOINT_VARIABLE;
use betterlite_logging::registry::identity::{Attribute, CallbackIdentity};
use betterlite_router::prompt_dispatch::known_callbacks::KNOWN_CALLBACKS;
use betterlite_server::routing::router_observations::SUCCESS_CALLBACK_NAME;
use betterlite_server::spend::callbacks::logger::CALLBACK_NAME as COST_LOGGER;
use betterlite_server_inference::shadow_eval_logger::logger::SHADOW_EVAL_CALLBACK_NAME;
use indexmap::{IndexMap, IndexSet};
use secrecy::ExposeSecret as _;

use super::VantageRegistration;
use super::admission::{Pending, needs_cache, pointfive_key};
use crate::deployment_sync::callbacks::{CallbackEntry, CallbackEvent, CallbackList};
use crate::lifespan::ports::Env;

// LiteLLM imports model_max_budget_limiter into litellm.callbacks; betterlite-server names its class in budget_services::model_budget::callback
const BUDGET_LIMITER: &str = "_PROXY_VirtualKeyModelMaxBudgetLimiter";
// Router.__init__ adds deployment_callback_on_failure and its async twin, which betterlite runs outside the registry
const ROUTER_FAILURE: &str = "deployment_callback_on_failure";

pub(crate) type Lists = Vec<(CallbackList, CallbackEntry)>;

// The YAML settings, which strings build a logger, and the general loggers the registry holds beyond LiteLLM's own
pub(crate) struct Startup<'call> {
    pub(crate) settings: &'call CallbackSettings,
    pub(crate) webhooks: &'call BTreeMap<String, CallbackIdentity>,
    pub(crate) starts: &'call dyn Fn(&str) -> bool,
    pub(crate) extra: &'call [CallbackEntry],
}

#[derive(Default)]
pub(crate) struct Replay {
    capacity: usize,
    pub(crate) lists: Lists,
    pub(super) initialized: BTreeSet<String>,
}

fn built(name: &str) -> CallbackEntry {
    CallbackEntry::Logger(CallbackIdentity {
        class_name: name.to_owned(),
        attributes: IndexMap::new(),
    })
}

// Compatible callbacks pass their name to the logger, while configured aliases leave callback_name unset.
fn compatible_hooks(
    settings: &CallbackSettings,
    configured: &BTreeMap<String, GenericApiEntry>,
) -> BTreeMap<String, CallbackIdentity> {
    let compatible = CompatibleCallbacks::embedded().unwrap_or_default();
    let names = settings
        .callbacks
        .iter()
        .chain(&settings.success_callback)
        .chain(&settings.failure_callback);
    let mut hooks = BTreeMap::new();
    for name in names {
        if !configured.contains_key(name) && is_callback_compatible(&compatible, name) {
            let attribute = ("callback_name".to_owned(), Attribute::Text(name.clone()));
            let identity = CallbackIdentity {
                class_name: "GenericAPILogger".to_owned(),
                attributes: IndexMap::from([attribute]),
            };
            hooks.insert(name.clone(), identity);
        }
    }
    hooks
}

// Intern endpoints within the replay so identities never expose a webhook URL in debug output.
pub(crate) fn webhook_identities(
    settings: &CallbackSettings,
    environment: &Env,
) -> BTreeMap<String, CallbackIdentity> {
    let webhooks = settings.generic_api_entries();
    let mut endpoints = IndexSet::new();
    let mut identities = compatible_hooks(settings, &webhooks);
    for (name, entry) in &webhooks {
        let (Some(endpoint), Some(_)) = (&entry.endpoint, &entry.headers) else {
            continue;
        };
        let raw = endpoint.expose_secret();
        let fallback = environment
            .get(ENDPOINT_VARIABLE)
            .map_or(raw, String::as_str);
        let url = if raw.is_empty() { fallback } else { raw };
        let (index, _) = endpoints.insert_full(url);
        let format = entry.log_format.as_deref().unwrap_or("json_array");
        let retries = Attribute::Integer(entry.max_retries);
        let mut attributes = IndexMap::from([
            ("endpoint".to_owned(), Attribute::Text(index.to_string())),
            ("log_format".to_owned(), Attribute::Text(format.to_owned())),
            ("max_retries".to_owned(), retries),
        ]);
        // The manager ignores floats, containers and None, including delay, headers and event types.
        if let Some(config) = settings.callback_settings.get(name)
            && let Some(timeout) = config.exposed_variables().get("timeout")
            && let Ok(seconds) = timeout.parse::<i64>()
        {
            attributes.insert("timeout".to_owned(), Attribute::Integer(seconds));
        }
        let identity = CallbackIdentity {
            class_name: "GenericAPILogger".to_owned(),
            attributes,
        };
        identities.insert(name.clone(), identity);
    }
    identities
}

// load_config, cost_tracking and _init_litellm_callbacks in LiteLLM's order, the registry's extra general loggers joining after cost tracking
pub(crate) fn startup_lists(startup: &Startup<'_>) -> Replay {
    let settings = startup.settings;
    let mut replay = Replay {
        capacity: settings.max_callbacks,
        lists: Vec::new(),
        initialized: BTreeSet::new(),
    };
    replay.add(CallbackList::Callbacks, built(BUDGET_LIMITER));
    replay.yaml(startup);
    // The router load_config builds, then cost_tracking, which runs for every registration since one exists only beside a database
    for (list, name) in [
        (CallbackList::SuccessCallback, SUCCESS_CALLBACK_NAME),
        (CallbackList::AsyncSuccessCallback, SUCCESS_CALLBACK_NAME),
        (CallbackList::FailureCallback, ROUTER_FAILURE),
        (CallbackList::AsyncFailureCallback, ROUTER_FAILURE),
        (CallbackList::Callbacks, COST_LOGGER),
        (CallbackList::AsyncSuccessCallback, COST_LOGGER),
        (CallbackList::Callbacks, SHADOW_EVAL_CALLBACK_NAME),
    ] {
        replay.add(list, built(name));
    }
    for entry in startup.extra {
        let listed = replay
            .lists
            .iter()
            .any(|(list, item)| *list == CallbackList::Callbacks && item.class() == entry.class());
        if !listed && !startup.webhooks.contains_key(entry.class()) {
            replay.add(CallbackList::Callbacks, entry.clone());
        }
    }
    replay.fan_out(startup.starts);
    for event in [CallbackEvent::Success, CallbackEvent::Failure] {
        replay.build_names(event, startup.starts);
    }
    replay
}

pub(super) fn success_list(name: &str) -> CallbackList {
    match name {
        "dynamodb" | "openmeter" => CallbackList::AsyncSuccessCallback,
        _ => CallbackList::SuccessCallback,
    }
}

impl Replay {
    // _safe_add_callback_to_list checks the list's own length first and then skips an entry it already holds
    fn add(&mut self, list: CallbackList, item: CallbackEntry) {
        let held = self.lists.iter().filter(|(at, _)| *at == list).count();
        let pair = (list, item);
        if held < self.capacity && !self.lists.contains(&pair) {
            self.lists.push(pair);
        }
    }

    // initialize_callbacks_on_proxy extends litellm.callbacks past the limit, while each event name goes through the manager
    fn yaml(&mut self, startup: &Startup<'_>) {
        let settings = startup.settings;
        let webhooks = startup.webhooks;
        let named = |name: &String| {
            webhooks
                .get(name)
                .cloned()
                .map_or_else(|| CallbackEntry::Name(name.clone()), CallbackEntry::Logger)
        };
        // A general name the generic API check leaves a string stays one when LiteLLM knows it, and any other name is imported as a logger
        for name in &settings.callbacks {
            let found = named(name);
            let general = matches!(found, CallbackEntry::Name(_))
                && !KNOWN_CALLBACKS.contains(&name.as_str());
            let item = if general { built(name) } else { found };
            self.lists.push((CallbackList::Callbacks, item));
        }
        for name in &settings.success_callback {
            self.add(success_list(name), named(name));
        }
        for name in &settings.failure_callback {
            self.add(CallbackList::FailureCallback, named(name));
        }
    }

    // Each general string that builds is replaced in place, then every general logger fans into the four event lists
    fn fan_out(&mut self, starts: &dyn Fn(&str) -> bool) {
        let mut general = Vec::new();
        for (list, item) in &mut self.lists {
            if *list != CallbackList::Callbacks {
                continue;
            }
            if let CallbackEntry::Name(name) = item
                && (needs_cache(name) || starts(name))
            {
                *item = built(name);
            }
            if let CallbackEntry::Logger(identity) = item {
                self.initialized.insert(identity.class_name.clone());
                general.push(item.clone());
            }
        }
        for item in general {
            for list in [
                CallbackList::SuccessCallback,
                CallbackList::FailureCallback,
                CallbackList::AsyncSuccessCallback,
                CallbackList::AsyncFailureCallback,
            ] {
                self.add(list, item.clone());
            }
        }
    }

    // _add_custom_logger_callback_to_specific_event for each string of the synchronous list: an event listing the class keeps it, otherwise both lists try the logger before the strings go
    fn build_names(&mut self, event: CallbackEvent, starts: &dyn Fn(&str) -> bool) {
        let [sync, asynchronous] = event.lists();
        let names: Vec<String> = self
            .lists
            .iter()
            .filter(|(list, item)| *list == sync && matches!(item, CallbackEntry::Name(_)))
            .map(|(_, item)| item.class().to_owned())
            .collect();
        for name in names {
            let exists = self.lists.iter().any(|(list, item)| {
                event.lists().contains(list)
                    && matches!(item, CallbackEntry::Logger(found) if found.class_name == name)
            });
            if exists || !KNOWN_CALLBACKS.contains(&name.as_str()) || !starts(&name) {
                continue;
            }
            // Construction succeeds before either list checks its capacity.
            self.initialized.insert(name.clone());
            self.add(sync, built(&name));
            self.add(asynchronous, built(&name));
            self.lists.retain(|(list, item)| {
                !(event.lists().contains(list)
                    && matches!(item, CallbackEntry::Name(text) if text == &name))
            });
        }
    }
}

// The registration's startup, where a class the registry built counts as one startup built and the registry's general loggers join the fan-out
pub(crate) fn replayed(
    vantage: &VantageRegistration,
    entries: &[(CallbackList, CallbackEntry)],
    slots: &BTreeSet<(CallbackList, String)>,
) -> Replay {
    let environment = &vantage.environment;
    let key = pointfive_key(None, environment);
    let pending = Pending::kept(environment, key, &BTreeMap::new());
    let registered = |name: &str| {
        // A later database registration cannot turn a failed YAML constructor into a startup logger.
        if slots.iter().any(|(_, held)| held == name) {
            return false;
        }
        entries.iter().any(
            |(_, entry)| matches!(entry, CallbackEntry::Logger(found) if found.class_name == name),
        )
    };
    let starts = |name: &str| {
        if name == CallbackName::Vantage.as_str() {
            return vantage.built;
        }
        // A catalog entry cannot validate Mavvrik settings or supply an event constructor with a usage cache.
        let fallback = name != CallbackName::Mavvrik.as_str() && !needs_cache(name);
        pending.initializes(name) || (fallback && registered(name))
    };
    let extra: Vec<CallbackEntry> = entries
        .iter()
        .filter(|(list, entry)| {
            *list == CallbackList::Callbacks && matches!(entry, CallbackEntry::Logger(_))
        })
        .map(|(_, entry)| entry.clone())
        .collect();
    startup_lists(&Startup {
        settings: &vantage.settings,
        webhooks: &vantage.webhooks,
        starts: &starts,
        extra: &extra,
    })
}
