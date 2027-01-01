use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};

use betterlite_config::sections::callback_settings::Settings as CallbackSettings;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::registry::identity::{Attribute, CallbackIdentity};
use betterlite_logging::registry::phases::CallbackList as RegistryList;
use betterlite_logging::registry::sink::CallbackSink;
use betterlite_logging::registry::{CallbackRegistry, Registration};
use betterlite_server::app::spend;
use betterlite_server::server::chat_setup::chat_executor;
use betterlite_server::server::shared_state::shared_from_process;
use betterlite_server::spend::callbacks::logger::CALLBACK_NAME as COST_LOGGER;
use betterlite_server::state::ServerState;
use betterlite_server_spend::finops::vantage::store::VantageLoggers;
use indexmap::IndexMap;
use rand::SeedableRng as _;
use rand::rngs::StdRng;

use super::super::Gateway;
use crate::background_jobs::bodies::finops::setup::admission::{Pending, occupancy};
use crate::background_jobs::bodies::finops::setup::startup::replayed;
use crate::background_jobs::bodies::finops::setup::{VantageEvents, bind};
use crate::deployment_sync::callback_lists::RegistryCallbackLists;
use crate::deployment_sync::callbacks::{CallbackEvent, CallbackList, CallbackLists as _};
use crate::lifespan::ports::Env;

struct Filler(&'static str);

impl CallbackLogger for Filler {
    fn callback_name(&self) -> &str {
        self.0
    }
}

// Each list of the event as the database sync counts it before it tries Vantage, with no logger pending
pub(super) fn held(
    registry: &Arc<RwLock<CallbackRegistry>>,
    settings: &CallbackSettings,
    event: CallbackEvent,
) -> [usize; 2] {
    let events = VantageEvents {
        loggers: Arc::new(VantageLoggers::new()),
        registry: Arc::clone(registry),
        build: Box::new(|_: &Env| None),
    };
    let environment = Env::new();
    let registration = bind(events, settings, &environment);
    let pending = Pending::kept(&environment, false, &BTreeMap::new());
    let entries = RegistryCallbackLists::new(Arc::clone(registry)).entries();
    let startup = replayed(&registration, &entries, &pending.slots);
    occupancy(&registration, &entries, event, &pending, &startup.lists)
}

// Fillers holding a synchronous and an asynchronous slot raise each event list to `taken` as the sync counts it.
pub(super) fn crowd(
    registry: &Arc<RwLock<CallbackRegistry>>,
    settings: &CallbackSettings,
    taken: usize,
) {
    for (mapped, event) in [
        (RegistryList::Success, CallbackEvent::Success),
        (RegistryList::Failure, CallbackEvent::Failure),
    ] {
        let [sync, asynchronous] = held(registry, settings, event);
        assert_eq!(sync, asynchronous);
        for slot in sync..taken {
            let number = Attribute::Integer(i64::try_from(slot).unwrap());
            let identity = CallbackIdentity {
                class_name: "filler".to_owned(),
                attributes: IndexMap::from([("slot".to_owned(), number)]),
            };
            let sink = CallbackSink::Logger(Arc::new(Filler("filler")));
            let registered = registry.write().unwrap().register(identity, sink, mapped);
            assert_eq!(registered, Registration::Registered);
        }
        assert_eq!(held(registry, settings, event), [taken; 2]);
    }
}

// app::start does not run here, so spend startup registers _ProxyDBLogger in each of its lists that has room, as cost_tracking does before the database sync.
pub(super) async fn start_spend(app: &Gateway) {
    let config = &app.launch.config;
    let started = &app.started;
    let capacity = config.sections.callback_settings.max_callbacks;
    let lists = [RegistryList::Callbacks, RegistryList::Success];
    let registry = &started.callbacks;
    let room = lists.map(|list| registry.read().unwrap().list_identities(list).len() < capacity);
    let chat = chat_executor(config, &BTreeMap::new(), StdRng::seed_from_u64(7_u64)).unwrap();
    let hooks = Arc::clone(&started.python_hooks);
    let mut shared = shared_from_process(config, &chat, hooks).unwrap();
    let parts = Arc::get_mut(&mut shared).unwrap();
    parts.callbacks = Arc::clone(registry);
    parts.db = started
        .database
        .as_ref()
        .map(|handle| Arc::clone(&handle.store));
    parts.spend_runtime = Arc::clone(&started.spend_runtime);
    let state = Arc::new(ServerState::new(config, Arc::new(chat), shared));
    spend::start(&state).await;
    drop(state);
    let cost = CallbackIdentity {
        class_name: COST_LOGGER.to_owned(),
        attributes: IndexMap::new(),
    };
    let listed = lists.map(|list| {
        registry
            .read()
            .unwrap()
            .list_identities(list)
            .contains(&cost)
    });
    assert_eq!(listed, room);
    let entries = RegistryCallbackLists::new(Arc::clone(registry)).entries();
    let asynchronous = entries.iter().any(|(list, entry)| {
        *list == CallbackList::AsyncSuccessCallback && entry.class() == COST_LOGGER
    });
    assert_eq!(asynchronous, room[1]);
}
