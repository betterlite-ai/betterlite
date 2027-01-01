pub(crate) mod admission;
pub(crate) mod startup;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, PoisonError, RwLock};

use betterlite_config::sections::callback_settings::Settings as CallbackSettings;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::finops::focus::engine::ExportSettings;
use betterlite_logging::focus_records::destinations::FocusTimeWindow;
use betterlite_logging::registry::identity::CallbackIdentity;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_logging::registry::sink::CallbackSink;
use betterlite_logging::registry::{CallbackRegistry, Registration};
use betterlite_server_spend::finops::focus::export::{FocusEngineFactory, FocusExporter};
use betterlite_server_spend::finops::vantage::export::VantageExportLogger;
use betterlite_server_spend::finops::vantage::store::VantageCallbackList;
use betterlite_server_spend::finops::vantage_settings::VANTAGE_CALLBACK;
use futures_util::future::Shared;
use indexmap::IndexMap;
use tokio::sync::{Mutex as AsyncMutex, OnceCell};

use self::admission::{Pending, occupancy};
use self::startup::{replayed, webhook_identities};
use super::engines::{FocusEngines, ProductionEngine, ProductionError};
use super::{VantageLoggers, event_lists, vantage_lists};
use crate::deployment_sync::callbacks::{
    CallbackEntry, CallbackEvent, CallbackList as EventList, CallbackLists, DatabaseRegistration,
    missing_from,
};
use crate::job_scheduler::BoxFuture;
use crate::lifespan::ports::Env;

type Instance = Arc<dyn VantageExportLogger>;
type BuildLogger = Box<dyn Fn(&Env) -> Option<Instance> + Send + Sync>;

pub struct VantageEvents {
    pub loggers: Arc<VantageLoggers>,
    pub registry: Arc<RwLock<CallbackRegistry>>,
    pub build: BuildLogger,
}

pub(crate) struct VantageRegistration {
    events: VantageEvents,
    cached: Option<Instance>,
    identity: CallbackIdentity,
    database: BTreeSet<CallbackEvent>,
    webhooks: BTreeMap<String, CallbackIdentity>,
    // The YAML settings, startup environment and YAML Vantage build that decide what startup left in each list
    settings: CallbackSettings,
    environment: Env,
    built: bool,
    // A YAML name whose logger failed to build holds its synchronous slot until a database logger is tried in its place.
    stranded: BTreeSet<CallbackEvent>,
}

#[must_use]
pub(crate) fn bind(
    events: VantageEvents,
    settings: &CallbackSettings,
    env: &Env,
) -> VantageRegistration {
    let lists = vantage_lists(settings);
    let cached = (!lists.is_empty()).then(|| (events.build)(env)).flatten();
    let mut registration = VantageRegistration {
        events,
        built: cached.is_some(),
        cached,
        // A YAML Vantage logger shares the name-only key used by server startup.
        identity: CallbackIdentity {
            class_name: VANTAGE_CALLBACK.to_owned(),
            attributes: IndexMap::new(),
        },
        database: BTreeSet::new(),
        webhooks: webhook_identities(settings, env),
        settings: settings.clone(),
        environment: env.clone(),
        stranded: BTreeSet::new(),
    };
    registration.join_startup(&lists);
    registration
}

// Like the catalog's Vantage logger, this callback exports spend rows and handles no request events.
struct VantageCallback;

impl CallbackLogger for VantageCallback {
    fn callback_name(&self) -> &str {
        VANTAGE_CALLBACK
    }
}

impl VantageRegistration {
    // The YAML logger joins the lists startup gave it, and a YAML name startup left a string strands its event
    fn join_startup(&mut self, lists: &[VantageCallbackList]) {
        let startup = replayed(self, &[], &BTreeSet::new()).lists;
        let holds = |list: EventList, text: bool| {
            startup.iter().any(|(at, item)| {
                *at == list
                    && matches!(item, CallbackEntry::Name(_)) == text
                    && item.class() == VANTAGE_CALLBACK
            })
        };
        for &list in lists {
            let at = match list {
                VantageCallbackList::Callbacks => EventList::Callbacks,
                VantageCallbackList::Success => EventList::SuccessCallback,
                VantageCallbackList::AsyncSuccess => EventList::AsyncSuccessCallback,
                VantageCallbackList::Failure => EventList::FailureCallback,
                VantageCallbackList::AsyncFailure => EventList::AsyncFailureCallback,
            };
            if let (Some(logger), true) = (&self.cached, holds(at, false)) {
                self.events.loggers.register(Arc::clone(logger), list);
            }
        }
        for event in [CallbackEvent::Success, CallbackEvent::Failure] {
            let [sync, _] = event.lists();
            if holds(sync, true) {
                self.stranded.insert(event);
            }
        }
    }

    // Both lists are tried before the YAML string the logger replaces is removed, even when neither had room.
    pub(crate) fn register_event(
        &mut self,
        event: CallbackEvent,
        lists: &dyn CallbackLists,
        pending: &mut Pending<'_>,
        registration: &mut DatabaseRegistration,
    ) {
        let before = lists.entries();
        let [sync, _] = event.lists();
        let marks = &mut registration.marks;
        let kept = pending.reserved(VANTAGE_CALLBACK, event);
        let mut startup = replayed(self, &before, &pending.slots);
        // A general logger can reuse its own event slots, but a same-name webhook still competes.
        startup.lists.retain(|(_, entry)| {
            !matches!(entry, CallbackEntry::Logger(logger) if logger == &self.identity)
        });
        let held = occupancy(self, &before, event, pending, &startup.lists);
        let room = held.map(|count| count < self.settings.max_callbacks);
        let removed = (event, VANTAGE_CALLBACK.to_owned());
        let initialized = !kept && self.admit(event, room, pending.environment);
        if initialized {
            pending.reserve(VANTAGE_CALLBACK, event, room, marks);
        }
        if initialized && self.stranded.contains(&event) && pending.removed.insert(removed.clone())
        {
            marks.removed.insert(removed);
            let plain = (sync, CallbackEntry::Name(VANTAGE_CALLBACK.to_owned()));
            if before.contains(&plain) {
                lists.remove_entry(sync, &plain.1);
            }
            let after = lists.entries();
            registration.displaced.extend(missing_from(&before, &after));
        }
        if let Some(identity) = self.publish(event) {
            let published = (sync, CallbackEntry::Logger(identity));
            registration.added.push(published);
        }
    }

    // _add_custom_logger_callback_to_specific_event: each list of the event checks its own length against the limit
    pub(crate) fn admit(&mut self, event: CallbackEvent, room: [bool; 2], env: &Env) -> bool {
        let loggers = &self.events.loggers;
        let lists = event_lists(event);
        // The stale database setting is undone before the sync, so an event it held decides again, while a YAML logger keeps its lists.
        let owned = self.database.contains(&event);
        if !owned && lists.iter().any(|&list| loggers.has_registered_in(list)) {
            return false;
        }
        let logger = if let Some(existing) = &self.cached {
            existing
        } else {
            let Some(created) = (self.events.build)(env) else {
                return false;
            };
            // A database logger can share its name with a YAML generic API webhook.
            self.identity.attributes = created.registration_identity().attributes;
            self.cached.insert(created)
        };
        for (list, fits) in lists.into_iter().zip(room) {
            if fits {
                loggers.register(Arc::clone(logger), list);
            } else {
                let _removed = loggers.remove_from_list(list);
            }
        }
        let admitted = room.contains(&true);
        if admitted {
            self.database.insert(event);
        } else {
            self.database.remove(&event);
        }
        true
    }

    // Replacements are published before this runs, so a manual export can always select the logger during a transfer.
    pub(crate) fn retain(&mut self, requested: &BTreeSet<CallbackEvent>) {
        let loggers = &self.events.loggers;
        self.database.retain(|event| {
            if requested.contains(event) {
                return true;
            }
            for list in event_lists(*event) {
                let _removed = loggers.remove_from_list(list);
            }
            false
        });
    }

    // The first sync precedes the server resolver. Leave YAML entries to server startup.
    pub(crate) fn publish(&self, event: CallbackEvent) -> Option<CallbackIdentity> {
        if !self.database.contains(&event) {
            return None;
        }
        let list = match event {
            CallbackEvent::Success => CallbackList::Success,
            CallbackEvent::Failure => CallbackList::Failure,
        };
        let sink = CallbackSink::Logger(Arc::new(VantageCallback));
        let mut registry = self
            .events
            .registry
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        let registration = registry.register(self.identity.clone(), sink, list);
        drop(registry);
        match registration {
            Registration::Registered => Some(self.identity.clone()),
            Registration::AlreadyRegistered
            | Registration::SkippedCapacity
            | Registration::NotBuilt => None,
        }
    }
}

pub type EngineSetup = Shared<BoxFuture<'static, (FocusEngines, Env)>>;

// Vantage fixes destination overrides at construction and fills missing credentials at first export.
#[derive(Clone)]
pub struct EventEngines {
    pub environment: Arc<AsyncMutex<Env>>,
    pub engines: EngineSetup,
}

pub struct EventExport {
    factory: EventEngines,
    settings: ExportSettings,
    engine: OnceCell<ProductionEngine>,
}

impl FocusEngineFactory for EventEngines {
    type Engine = EventExport;

    fn create(&self, settings: ExportSettings) -> Result<EventExport, ProductionError> {
        Ok(EventExport {
            factory: self.clone(),
            settings,
            engine: OnceCell::new(),
        })
    }
}

impl EventExport {
    async fn engine(&self) -> Result<&ProductionEngine, ProductionError> {
        self.engine
            .get_or_try_init(|| async {
                let (mut factory, _) = self.factory.engines.clone().await;
                factory.parts.environment = Arc::new(self.factory.environment.lock().await.clone());
                factory.create(ExportSettings {
                    provider: self.settings.provider.clone(),
                    export_format: self.settings.export_format.clone(),
                    prefix: self.settings.prefix.clone(),
                    destination_config: self.settings.destination_config.clone(),
                })
            })
            .await
    }
}

impl FocusExporter for EventExport {
    type Error = ProductionError;

    async fn export_all(&self, limit: Option<i64>) -> Result<(), ProductionError> {
        self.engine().await?.export_all(limit).await
    }

    async fn export_window(
        &self,
        window: &FocusTimeWindow,
        limit: Option<i64>,
    ) -> Result<(), ProductionError> {
        self.engine().await?.export_window(window, limit).await
    }
}
