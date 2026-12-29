use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_db::finops::vantage_settings::get_vantage_settings;
use betterlite_logging::finops::cloudzero::delivery::transport::{BillingTransport, Clock};
use betterlite_server_spend::finops::cloudzero_settings::is_cloudzero_setup;
use betterlite_server_spend::finops::focus::export::FocusEngineFactory;
use betterlite_server_spend::finops::mavvrik::export::MavvrikEngineFactory;
use betterlite_server_spend::finops::vantage::export::VantageExportLogger;
use betterlite_server_spend::finops::vantage::settings::VantageLoggerParams;
use betterlite_server_spend::finops::vantage::store::{VantageCallbackList, VantageLoggers};
use betterlite_server_spend::finops::vantage_settings::{VANTAGE_CALLBACK, is_vantage_setup_in_db};

use super::super::super::ports::{
    ExportJob, SpendExportKind, SpendExportSetup, SpendExports, VantageSetup,
};
use super::{FinopsExports, GeneralCapacity, Memberships, event_lists, vantage_list};
use crate::deployment_sync::callbacks::{
    CallbackEntry, CallbackEvent, CallbackList, CallbackLists, CallbackState,
};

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

type Instance = Arc<dyn VantageExportLogger>;
pub type VantageFactory = Box<dyn Fn() -> Option<Instance> + Send + Sync>;

pub struct VantageEvents {
    pub yaml: Memberships,
    pub loggers: Arc<VantageLoggers>,
    pub build: VantageFactory,
}

pub trait InstallEvents {
    fn install_events(&self, events: VantageEvents) -> GeneralCapacity;
}

struct DeploymentLists {
    original: Arc<dyn CallbackLists>,
    events: VantageEvents,
    cached: Mutex<Option<Instance>>,
}

#[must_use]
pub fn bind(
    original: Arc<dyn CallbackLists>,
    events: VantageEvents,
) -> (CallbackState, GeneralCapacity) {
    let lists = Arc::new(DeploymentLists {
        original,
        events,
        cached: Mutex::default(),
    });
    if lists.events.yaml.requested {
        lists.publish(|| lists.events.yaml.vantage_lists());
    }
    let state = CallbackState::new(Arc::<DeploymentLists>::clone(&lists));
    (
        state,
        Arc::new(move || lists.current().has_room(CallbackList::Callbacks)),
    )
}

impl DeploymentLists {
    fn current(&self) -> Memberships {
        let mut current = self.events.yaml.clone();
        for item in self.original.entries() {
            if !current.entries.contains(&item) {
                current.entries.push(item);
            }
        }
        current
    }

    fn publish<F>(&self, lists: F)
    where
        F: FnOnce() -> Vec<VantageCallbackList>,
    {
        let mut cache = self.cached.lock().unwrap_or_else(PoisonError::into_inner);
        if cache.is_none() {
            *cache = (self.events.build)();
        }
        if let Some(logger) = cache.as_ref() {
            for list in lists() {
                self.events.loggers.register(Arc::clone(logger), list);
            }
        }
    }

    fn concrete(&self) -> Option<CallbackEntry> {
        let cache = self.cached.lock().unwrap_or_else(PoisonError::into_inner);
        Some(CallbackEntry::Logger(
            cache.as_ref()?.registration_identity(),
        ))
    }
}

impl CallbackLists for DeploymentLists {
    fn entries(&self) -> Vec<(CallbackList, CallbackEntry)> {
        let mut entries = self.original.entries();
        let Some(logger) = self.concrete() else {
            return entries;
        };
        for event in [CallbackEvent::Success, CallbackEvent::Failure] {
            for list in event_lists(event) {
                if self.events.loggers.has_registered_in(vantage_list(list)) {
                    entries.push((list, logger.clone()));
                }
            }
        }
        entries
    }

    fn add_name(&self, list: CallbackList, name: &str) {
        self.original.add_name(list, name);
    }

    fn add_custom_logger(&self, name: &str, event: CallbackEvent) {
        if name == VANTAGE_CALLBACK {
            let pair = event_lists(event).map(vantage_list);
            if !pair
                .iter()
                .any(|list| self.events.loggers.has_registered_in(*list))
            {
                self.publish(|| {
                    let mut current = self.current();
                    current.event(name, event);
                    let mut lists = current.vantage_lists();
                    lists.retain(|list| pair.contains(list));
                    lists
                });
            }
        }
        self.original.add_custom_logger(name, event);
    }

    fn remove_entry(&self, list: CallbackList, entry: &CallbackEntry) {
        if self.concrete().as_ref() == Some(entry) {
            let _removed = self.events.loggers.remove_from_list(vantage_list(list));
        } else {
            self.original.remove_entry(list, entry);
        }
    }

    fn restore_entry(&self, list: CallbackList, entry: &CallbackEntry) {
        self.original.restore_entry(list, entry);
    }
}
