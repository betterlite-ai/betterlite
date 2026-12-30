use std::collections::BTreeSet;
use std::sync::{Arc, PoisonError, RwLock};

use async_trait::async_trait;
use betterlite_config::sections::callback_settings::Settings as CallbackSettings;
use betterlite_db::finops::vantage_settings::get_vantage_settings;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::finops::cloudzero::delivery::transport::{BillingTransport, Clock};
use betterlite_logging::finops::focus::engine::ExportSettings;
use betterlite_logging::focus_records::destinations::FocusTimeWindow;
use betterlite_logging::registry::identity::CallbackIdentity;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_logging::registry::sink::CallbackSink;
use betterlite_logging::registry::{CallbackRegistry, Registration};
use betterlite_server_spend::finops::cloudzero_settings::is_cloudzero_setup;
use betterlite_server_spend::finops::focus::export::{FocusEngineFactory, FocusExporter};
use betterlite_server_spend::finops::mavvrik::export::MavvrikEngineFactory;
use betterlite_server_spend::finops::vantage::export::VantageExportLogger;
use betterlite_server_spend::finops::vantage::settings::VantageLoggerParams;
use betterlite_server_spend::finops::vantage::store::VantageCallbackList;
use betterlite_server_spend::finops::vantage_settings::{VANTAGE_CALLBACK, is_vantage_setup_in_db};
use futures_util::future::Shared;
use indexmap::IndexMap;
use tokio::sync::{Mutex as AsyncMutex, OnceCell};

use super::super::super::ports::{
    ExportJob, SpendExportKind, SpendExportSetup, SpendExports, VantageSetup,
};
use super::engines::{FocusEngines, ProductionEngine, ProductionError};
use super::{FinopsExports, VantageLoggers, event_lists, vantage_lists};
use crate::deployment_sync::callbacks::CallbackEvent;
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
        self.ensure_vantage_logger(params, &[VantageCallbackList::Callbacks]);
    }
}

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
}

#[must_use]
pub(crate) fn bind(
    events: VantageEvents,
    settings: &CallbackSettings,
    env: &Env,
) -> VantageRegistration {
    let lists = vantage_lists(settings);
    let mut cached = None;
    if !lists.is_empty() {
        cached = (events.build)(env);
        if let Some(logger) = &cached {
            for list in lists {
                events.loggers.register(Arc::clone(logger), list);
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
    }
}

// Like the catalog's Vantage logger, this callback exports spend rows and handles no request events.
struct VantageCallback;

impl CallbackLogger for VantageCallback {
    fn callback_name(&self) -> &str {
        VANTAGE_CALLBACK
    }
}

impl VantageRegistration {
    pub(crate) fn sync(&mut self, requested: &BTreeSet<CallbackEvent>, env: &Env) -> bool {
        let loggers = &self.events.loggers;
        // Publish replacements first so a manual export can always select the logger during a transfer.
        for &event in requested {
            let lists = event_lists(event);
            if lists.iter().any(|&list| loggers.has_registered_in(list)) {
                continue;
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
            for list in lists {
                loggers.register(Arc::clone(logger), list);
            }
            self.database.insert(event);
        }
        self.database.retain(|event| {
            if requested.contains(event) {
                return true;
            }
            for list in event_lists(*event) {
                let _removed = loggers.remove_from_list(list);
            }
            false
        });
        true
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
