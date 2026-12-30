use std::collections::BTreeMap;

use betterlite_config::sections::callback_settings::Settings as CallbackSettings;
use betterlite_config::sections::callback_settings::names::CallbackName;
use betterlite_logging::generic_api_logger::compat_callbacks::{
    CompatibleCallbacks, is_callback_compatible,
};
use betterlite_logging::registry::identity::CallbackIdentity;
use betterlite_router::prompt_dispatch::known_callbacks::KNOWN_CALLBACKS;
use betterlite_server::routing::router_observations::SUCCESS_CALLBACK_NAME;
use betterlite_server::spend::callbacks::logger::CALLBACK_NAME as COST_LOGGER;
use betterlite_server_inference::shadow_eval_logger::logger::SHADOW_EVAL_CALLBACK_NAME;
use indexmap::IndexMap;

use super::VantageRegistration;
use super::admission::{Pending, pointfive_key};
use crate::deployment_sync::callbacks::{CallbackEntry, CallbackEvent, CallbackList};

// LiteLLM imports model_max_budget_limiter into litellm.callbacks; betterlite-server names its class in budget_services::model_budget::callback
const BUDGET_LIMITER: &str = "_PROXY_VirtualKeyModelMaxBudgetLimiter";
// Router.__init__ adds deployment_callback_on_failure and its async twin, which betterlite runs outside the registry
const ROUTER_FAILURE: &str = "deployment_callback_on_failure";

// A startup list entry, and whether it is a string a logger built later can replace
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Item {
    pub(crate) entry: CallbackEntry,
    pub(crate) text: bool,
}

pub(crate) type Lists = Vec<(CallbackList, Item)>;

// The YAML settings, which strings build a logger, and the general loggers the registry holds beyond LiteLLM's own
pub(crate) struct Startup<'call> {
    pub(crate) settings: &'call CallbackSettings,
    pub(crate) starts: &'call dyn Fn(&str) -> bool,
    pub(crate) extra: &'call [CallbackEntry],
}

struct Replay {
    capacity: usize,
    lists: Lists,
}

fn built(name: &str) -> Item {
    Item {
        entry: CallbackEntry::Logger(CallbackIdentity {
            class_name: name.to_owned(),
            attributes: IndexMap::new(),
        }),
        text: false,
    }
}

// load_config, cost_tracking and _init_litellm_callbacks in LiteLLM's order, the registry's extra general loggers joining after cost tracking
pub(crate) fn startup_lists(startup: &Startup<'_>) -> Lists {
    let settings = startup.settings;
    let mut replay = Replay {
        capacity: settings.max_callbacks,
        lists: Vec::new(),
    };
    replay.add(CallbackList::Callbacks, built(BUDGET_LIMITER));
    replay.yaml(settings);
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
        let listed = replay.lists.iter().any(|(list, item)| {
            *list == CallbackList::Callbacks && item.entry.class() == entry.class()
        });
        if !listed {
            let item = Item {
                entry: entry.clone(),
                text: false,
            };
            replay.add(CallbackList::Callbacks, item);
        }
    }
    replay.fan_out(startup.starts);
    for event in [CallbackEvent::Success, CallbackEvent::Failure] {
        replay.build_names(event, startup.starts);
    }
    replay.lists
}

impl Replay {
    // _safe_add_callback_to_list checks the list's own length first and then skips an entry it already holds
    fn add(&mut self, list: CallbackList, item: Item) {
        let held = self.lists.iter().filter(|(at, _)| *at == list).count();
        let listed = self
            .lists
            .iter()
            .any(|(at, found)| *at == list && found.entry == item.entry);
        if held < self.capacity && !listed {
            self.lists.push((list, item));
        }
    }

    // initialize_callbacks_on_proxy extends litellm.callbacks past the limit, while each event name goes through the manager
    fn yaml(&mut self, settings: &CallbackSettings) {
        let webhooks = settings.generic_api_entries();
        let compatible = CompatibleCallbacks::embedded().ok();
        // _add_custom_callback_generic_api_str makes a GenericAPILogger of a webhook with an endpoint and headers, or of a name the compatible file lists
        let named = |name: &String| {
            let object = webhooks.get(name).map_or_else(
                || {
                    let listed = compatible.as_ref();
                    listed.is_some_and(|callbacks| is_callback_compatible(callbacks, name))
                },
                |entry| entry.endpoint.is_some() && entry.headers.is_some(),
            );
            let entry = CallbackEntry::Name(name.clone());
            Item {
                entry,
                text: !object,
            }
        };
        // A general name the generic API check leaves a string stays one when LiteLLM knows it, and any other name is imported as a logger
        for name in &settings.callbacks {
            let found = named(name);
            let general = found.text && !KNOWN_CALLBACKS.contains(&name.as_str());
            let item = if general { built(name) } else { found };
            self.lists.push((CallbackList::Callbacks, item));
        }
        for name in &settings.success_callback {
            let asynchronous = matches!(name.as_str(), "dynamodb" | "openmeter");
            let list = if asynchronous {
                CallbackList::AsyncSuccessCallback
            } else {
                CallbackList::SuccessCallback
            };
            self.add(list, named(name));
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
            if item.text && starts(item.entry.class()) {
                let replaced = built(item.entry.class());
                *item = replaced;
            }
            if !item.text {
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
            .filter(|(list, item)| *list == sync && item.text)
            .map(|(_, item)| item.entry.class().to_owned())
            .collect();
        for name in names {
            let exists = self.lists.iter().any(|(list, item)| {
                event.lists().contains(list)
                    && matches!(&item.entry, CallbackEntry::Logger(found) if found.class_name == name)
            });
            if exists || !KNOWN_CALLBACKS.contains(&name.as_str()) || !starts(&name) {
                continue;
            }
            self.add(sync, built(&name));
            self.add(asynchronous, built(&name));
            self.lists.retain(|(list, item)| {
                !(event.lists().contains(list) && item.text && item.entry.class() == name)
            });
        }
    }
}

// The registration's startup, where a class the registry built counts as one startup built and the registry's general loggers join the fan-out
pub(crate) fn replayed(
    vantage: &VantageRegistration,
    entries: &[(CallbackList, CallbackEntry)],
) -> Lists {
    let environment = &vantage.environment;
    let key = pointfive_key(None, environment);
    let pending = Pending::kept(environment, key, &BTreeMap::new());
    let registered = |name: &str| {
        entries.iter().any(
            |(_, entry)| matches!(entry, CallbackEntry::Logger(found) if found.class_name == name),
        )
    };
    let starts = |name: &str| {
        // The catalog builds Mavvrik without its settings, so only the constructor rules decide whether startup had it
        match CallbackName::from_name(name) {
            Some(CallbackName::Vantage) => vantage.built,
            Some(CallbackName::Mavvrik) => pending.initializes(name),
            Some(_) | None => pending.initializes(name) || registered(name),
        }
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
        starts: &starts,
        extra: &extra,
    })
}
