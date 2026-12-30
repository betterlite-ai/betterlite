use std::collections::BTreeSet;
use std::sync::{Arc, PoisonError, RwLock};

use betterlite_config::sections::callback_settings::Settings as CallbackSettings;
use betterlite_config::sections::callback_settings::names::CallbackName;
use betterlite_config::sections::focus_export_schedule::Settings as FocusSchedule;
use betterlite_config::sections::pointfive_params::PointFiveInitParams;
use betterlite_config::sections::settings::JsonValue;
use betterlite_logging::finops::focus::engine::ExportSettings;
use betterlite_logging::finops::pointfive::logger::client::{
    ENV_REFERENCE_PREFIX, POINTFIVE_API_KEY_VARIABLE,
};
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
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize as _;
use tokio::sync::{Mutex as AsyncMutex, OnceCell};

use super::engines::{FocusEngines, ProductionEngine, ProductionError};
use super::loggers::VantageCallback;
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
            for list in lists.into_iter().filter(|_| settings.max_callbacks > 0) {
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
        identity: CallbackIdentity {
            class_name: VANTAGE_CALLBACK.to_owned(),
            attributes: IndexMap::new(),
        },
        database: BTreeSet::new(),
        capacity: settings.max_callbacks,
        stranded,
    }
}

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
        let reserved = pending.slots.iter().filter(|(slot, _)| *slot == event);
        let waiting = reserved.count();
        let taken = event.lists().map(|list| {
            let listed = before.iter().filter(|(entry_list, entry)| {
                // LiteLLM keeps a name outside its compatible set as a string in one list, the asynchronous one for a dynamodb success
                let named = CallbackName::from_name(entry.class());
                let plain = named.is_some_and(|name| !KNOWN_CALLBACKS.contains(&name.as_str()));
                let asynchronous =
                    event == CallbackEvent::Success && named == Some(CallbackName::Dynamodb);
                let held = if plain {
                    *entry_list == sync && (list == sync) != asynchronous
                } else {
                    *entry_list == list
                };
                held && !pending.slots.contains(&(event, entry.class().to_owned()))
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
