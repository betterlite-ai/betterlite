use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, PoisonError, RwLock};

use betterlite_config::sections::callback_settings::Settings as CallbackSettings;
use betterlite_config::sections::callback_settings::names::CallbackName;
use betterlite_config::sections::focus_export_schedule::Settings as FocusSchedule;
use betterlite_config::sections::otel_settings::FeatureFlag;
use betterlite_config::sections::settings::JsonValue;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::finops::focus::engine::ExportSettings;
use betterlite_logging::focus_records::destinations::FocusTimeWindow;
use betterlite_logging::registry::identity::CallbackIdentity;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_logging::registry::sink::CallbackSink;
use betterlite_logging::registry::{CallbackRegistry, Registration};
use betterlite_router::prompt_dispatch::known_callbacks::KNOWN_CALLBACKS;
use betterlite_server_spend::finops::focus::export::{FocusEngineFactory, FocusExporter};
use betterlite_server_spend::finops::vantage::export::VantageExportLogger;
use betterlite_server_spend::finops::vantage_settings::VANTAGE_CALLBACK;
use futures_util::future::Shared;
use indexmap::IndexMap;
use tokio::sync::{Mutex as AsyncMutex, OnceCell};

use super::engines::{FocusEngines, ProductionEngine, ProductionError};
use super::{VantageLoggers, event_lists, vantage_lists};
use crate::deployment_sync::callbacks::{
    CallbackEntry, CallbackEvent, CallbackLists, DatabaseRegistration, missing_from,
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
    capacity: usize,
    // A YAML name whose logger failed to build stays a plain string in its event list.
    stranded: BTreeSet<CallbackEvent>,
}

#[must_use]
pub(crate) fn bind(
    events: VantageEvents,
    settings: &CallbackSettings,
    env: &Env,
) -> VantageRegistration {
    let lists = vantage_lists(settings);
    let mut cached = None;
    let mut stranded = BTreeSet::new();
    if !lists.is_empty() {
        cached = (events.build)(env);
        if let Some(logger) = &cached {
            for list in lists {
                events.loggers.register(Arc::clone(logger), list);
            }
        } else {
            for (event, names) in [
                (CallbackEvent::Success, &settings.success_callback),
                (CallbackEvent::Failure, &settings.failure_callback),
            ] {
                if names.iter().any(|name| name == VANTAGE_CALLBACK) {
                    stranded.insert(event);
                }
            }
        }
    }
    VantageRegistration {
        events,
        cached,
        // A YAML Vantage logger shares the name-only key used by server startup.
        identity: CallbackIdentity {
            class_name: VANTAGE_CALLBACK.to_owned(),
            attributes: IndexMap::new(),
        },
        database: BTreeSet::new(),
        capacity: settings.max_callbacks,
        stranded,
    }
}

// Like the catalog's Vantage logger, this callback exports spend rows and handles no request events.
struct VantageCallback;

impl CallbackLogger for VantageCallback {
    fn callback_name(&self) -> &str {
        VANTAGE_CALLBACK
    }
}

// A database logger LiteLLM initializes takes its event slots before Vantage, even while the registry cannot build it yet
pub(crate) struct Pending<'env> {
    pub(crate) environment: &'env Env,
    pub(crate) pointfive_key: bool,
    pub(crate) slots: BTreeMap<CallbackEvent, usize>,
}

impl Pending<'_> {
    pub(crate) fn initializes(&self, name: &str) -> bool {
        if name == CallbackName::Focus.as_str() {
            return FocusSchedule::from_environment(self.environment).is_ok();
        }
        if name == CallbackName::Pointfive.as_str() {
            return self.pointfive_key;
        }
        // The V2 logger starts with the console exporter when nothing else is configured.
        name == CallbackName::Otel.as_str()
            && matches!(FeatureFlag::default().enabled(self.environment), Ok(true))
    }
}

// PointFiveLogger takes pointfive_params.api_key, then POINTFIVE_API_KEY, and cannot build its client without one
pub(crate) fn pointfive_key(litellm_settings: Option<&JsonValue>, environment: &Env) -> bool {
    let configured = litellm_settings
        .and_then(|settings| settings.get("pointfive_params"))
        .and_then(|params| params.get("api_key"))
        .and_then(JsonValue::as_str)
        .map(|key| match key.strip_prefix("os.environ/") {
            Some(variable) => environment.get(variable).cloned().unwrap_or_default(),
            None => key.to_owned(),
        });
    configured
        .filter(|key| !key.is_empty())
        .or_else(|| environment.get("POINTFIVE_API_KEY").cloned())
        .is_some_and(|key| !key.is_empty())
}

impl VantageRegistration {
    // Both lists are tried before the YAML string the logger replaces is removed, even when neither had room.
    pub(crate) fn register_event(
        &mut self,
        event: CallbackEvent,
        lists: &dyn CallbackLists,
        pending: &Pending<'_>,
        registration: &mut DatabaseRegistration,
    ) {
        let before = lists.entries();
        let [sync, _] = event.lists();
        let waiting = pending.slots.get(&event).copied().unwrap_or(0);
        let taken = event.lists().map(|list| {
            let listed = before.iter().filter(|(entry_list, entry)| {
                // LiteLLM keeps a name outside its compatible set as a string in one list, the asynchronous one for a dynamodb success
                let named = CallbackName::from_name(entry.class());
                let kept_as_string =
                    named.is_some_and(|name| !KNOWN_CALLBACKS.contains(&name.as_str()));
                let asynchronous =
                    event == CallbackEvent::Success && named == Some(CallbackName::Dynamodb);
                *entry_list == list && (!kept_as_string || (list == sync) != asynchronous)
            });
            listed.count().saturating_add(waiting)
        });
        if self.admit(event, taken, pending.environment) {
            for (list, entry) in &before {
                if *list == sync && entry.class() == VANTAGE_CALLBACK {
                    lists.remove_entry(sync, entry);
                }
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
    pub(crate) fn admit(&mut self, event: CallbackEvent, taken: [usize; 2], env: &Env) -> bool {
        let loggers = &self.events.loggers;
        let lists = event_lists(event);
        if lists.iter().any(|&list| loggers.has_registered_in(list)) {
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
        for (list, count) in lists.into_iter().zip(taken) {
            if count < self.capacity {
                loggers.register(Arc::clone(logger), list);
                self.database.insert(event);
            }
        }
        self.stranded.contains(&event)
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
