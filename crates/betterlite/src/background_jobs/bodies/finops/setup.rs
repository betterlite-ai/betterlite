use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_db::finops::vantage_settings::get_vantage_settings;
use betterlite_logging::finops::cloudzero::delivery::transport::{BillingTransport, Clock};
use betterlite_logging::finops::focus::engine::ExportSettings;
use betterlite_logging::focus_records::destinations::FocusTimeWindow;
use betterlite_server::proxy_logging::adapters::limiter::legacy::CLASS_NAME;
use betterlite_server_spend::finops::cloudzero_settings::is_cloudzero_setup;
use betterlite_server_spend::finops::focus::export::{FocusEngineFactory, FocusExporter};
use betterlite_server_spend::finops::mavvrik::export::MavvrikEngineFactory;
use betterlite_server_spend::finops::vantage::export::VantageExportLogger;
use betterlite_server_spend::finops::vantage::settings::VantageLoggerParams;
use betterlite_server_spend::finops::vantage::store::VantageCallbackList;
use betterlite_server_spend::finops::vantage_settings::{VANTAGE_CALLBACK, is_vantage_setup_in_db};
use futures_util::future::Shared;
use tokio::sync::{Mutex as AsyncMutex, OnceCell};

use super::super::super::ports::{
    ExportJob, SpendExportKind, SpendExportSetup, SpendExports, VantageSetup,
};
use super::FinopsExports;
use super::engines::{FocusEngines, ProductionEngine, ProductionError};
use super::{
    GeneralCapacity, Memberships, VantageLoggers, event_lists, logger_entry, vantage_list,
};
use crate::deployment_sync::callbacks::{
    CallbackEntry, CallbackEvent, CallbackList, CallbackLists, CallbackState, missing_from,
};
use crate::job_scheduler::BoxFuture;
use crate::lifespan::ports::Env;

#[async_trait]
impl<FocusF, MavvrikF, Sender, Time> SpendExports for FinopsExports<FocusF, MavvrikF, Sender, Time>
where
    FocusF: FocusEngineFactory + Clone + 'static,
    FocusF::Engine: 'static,
    MavvrikF: MavvrikEngineFactory + Clone + 'static,
    MavvrikF::Engine: 'static,
    Sender: BillingTransport + Clone + Send + Sync + 'static,
    Time: Clock + Clone + 'static,
{
    async fn setup(&self) -> SpendExportSetup {
        let callbacks = (self.names)().await;
        let configured = self
            .vantage_loggers
            .has_registered_in(VantageCallbackList::Callbacks);
        let in_database = match self.database_client() {
            Some(client) => is_vantage_setup_in_db(Some(client)).await,
            None => false,
        };
        let vantage = match (configured, in_database) {
            (false, false) => VantageSetup::Absent,
            (true, false) => VantageSetup::InConfig,
            (false, true) => VantageSetup::InDatabase,
            (true, true) => VantageSetup::InConfigAndDatabase,
        };
        let cloudzero = is_cloudzero_setup(self.database_client(), &callbacks.names).await;
        SpendExportSetup { cloudzero, vantage }
    }

    async fn job(&self, kind: SpendExportKind) -> Option<ExportJob> {
        match kind {
            SpendExportKind::CloudZero => self.cloudzero_job(&(self.names)().await.names).await,
            SpendExportKind::Focus => self.focus_job(&(self.names)().await.names),
            SpendExportKind::Vantage => self.vantage_job(),
            SpendExportKind::Mavvrik => self.mavvrik_job(&(self.names)().await.names),
        }
    }

    async fn register_vantage_from_db(&self) {
        let Some(client) = self.database_client() else {
            return;
        };
        let stored = match get_vantage_settings(Some(client), self.cipher.as_ref()).await {
            Ok(Some(stored)) => stored,
            Ok(None) => return,
            Err(error) => {
                tracing::error!(%error, "the stored Vantage settings could not be read");
                return;
            }
        };
        let params = VantageLoggerParams {
            api_key: stored.api_key,
            integration_token: stored.integration_token,
            base_url: stored.base_url,
            frequency: None,
            interval_seconds: None,
            cron_offset_minute: None,
        };
        if (self.general_has_room)() {
            self.ensure_vantage_logger(params, &[VantageCallbackList::Callbacks]);
        }
    }
}

type Registry = Arc<dyn CallbackLists>;
type Binding = (CallbackState, GeneralCapacity);
type Instance = Arc<dyn VantageExportLogger>;
type BuildLogger = Box<dyn Fn(&Env) -> Option<Instance> + Send + Sync>;
pub type InitializeLogger = Box<dyn Fn(&str, &Env) -> bool + Send + Sync>;

pub struct VantageEvents {
    pub initialize: InitializeLogger,
    pub yaml: Memberships,
    pub loggers: Arc<VantageLoggers>,
    pub build: BuildLogger,
}

struct DeploymentLists {
    original: Registry,
    events: VantageEvents,
    cached: Mutex<Option<Instance>>,
    pending: Mutex<Vec<(CallbackList, CallbackEntry)>>,
}

#[must_use]
pub fn bind(original: Registry, events: VantageEvents, environment: &Env) -> Binding {
    let lists = Arc::new(DeploymentLists {
        original,
        events,
        cached: Mutex::default(),
        pending: Mutex::default(),
    });
    if lists.events.yaml.requested {
        lists.publish(None, environment);
    }
    let state = CallbackState::new(Arc::<DeploymentLists>::clone(&lists));
    let room = Arc::new(move || lists.current().has_room(CallbackList::Callbacks));
    (state, room)
}

impl DeploymentLists {
    fn current(&self) -> Memberships {
        let mut current = self.events.yaml.clone();
        let logger = self.concrete();
        for (list, entry) in self.entries() {
            // The proxy hook already occupies the legacy limiter's slot in both event pairs.
            if Some(&entry) == logger.as_ref() {
                current.add(list, logger_entry(VANTAGE_CALLBACK));
            } else if !matches!(&entry, CallbackEntry::Logger(id) if id.class_name == CLASS_NAME) {
                current.add(list, entry);
            }
        }
        current
    }

    fn publish(&self, event: Option<CallbackEvent>, environment: &Env) {
        let mut cache = self.cached.lock().unwrap_or_else(PoisonError::into_inner);
        if cache.is_none() {
            *cache = (self.events.build)(environment);
        }
        let Some(logger) = cache.clone() else { return };
        drop(cache);
        let loggers = &self.events.loggers;
        let Some(kind) = event else {
            for list in self.events.yaml.vantage_lists() {
                loggers.register(Arc::clone(&logger), list);
            }
            return;
        };
        let pair = event_lists(kind);
        let slots = pair.map(vantage_list);
        let registered = || slots.iter().any(|&list| loggers.has_registered_in(list));
        if !registered() {
            let current = self.current();
            for list in pair.into_iter().filter(|&list| current.has_room(list)) {
                loggers.register(Arc::clone(&logger), vantage_list(list));
            }
        }
        // The resolver can become available after the concrete logger was accepted.
        if registered() {
            self.add_custom_logger(VANTAGE_CALLBACK, kind);
        }
    }

    fn concrete(&self) -> Option<CallbackEntry> {
        let cache = self.cached.lock().unwrap_or_else(PoisonError::into_inner);
        let identity = cache.as_ref()?.registration_identity();
        Some(CallbackEntry::Logger(identity))
    }
}

impl CallbackLists for DeploymentLists {
    fn entries(&self) -> Vec<(CallbackList, CallbackEntry)> {
        let mut entries = self.original.entries();
        let pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        entries.extend(missing_from(&pending, &entries));
        drop(pending);
        let Some(logger) = self.concrete() else {
            return entries;
        };
        let events = [CallbackEvent::Success, CallbackEvent::Failure];
        for list in events.into_iter().flat_map(event_lists) {
            if self.events.loggers.has_registered_in(vantage_list(list)) {
                entries.push((list, logger.clone()));
            }
        }
        entries
    }

    fn add_name(&self, list: CallbackList, name: &str) {
        self.original.add_name(list, name);
    }

    fn add_custom_logger(&self, name: &str, event: CallbackEvent) {
        self.original.add_custom_logger(name, event);
    }

    fn add_from_environment(&self, name: &str, event: CallbackEvent, environment: &Env) {
        if name == VANTAGE_CALLBACK {
            self.publish(Some(event), environment);
            return;
        }
        self.add_custom_logger(name, event);
        let mut current = self.current();
        let before = current.entries.clone();
        current.event(name, event, false);
        let added = missing_from(&current.entries, &before);
        if !added.is_empty() && (self.events.initialize)(name, environment) {
            let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
            pending.extend(added);
        }
    }

    fn remove_entry(&self, list: CallbackList, entry: &CallbackEntry) {
        if self.concrete().as_ref() == Some(entry) {
            let _removed = self.events.loggers.remove_from_list(vantage_list(list));
        } else {
            let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
            pending.retain(|(key, item)| *key != list || item != entry);
            drop(pending);
            self.original.remove_entry(list, entry);
        }
    }

    fn restore_entry(&self, list: CallbackList, entry: &CallbackEntry) {
        self.original.restore_entry(list, entry);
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
