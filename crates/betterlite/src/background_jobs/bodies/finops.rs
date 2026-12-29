use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use betterlite_config::sections::settings::{FieldSource, JsonValue, SettingsStore};
use betterlite_db::stored_cipher::DbCipher;
use betterlite_logging::finops::cloudzero::delivery::transport::{BillingTransport, Clock};
use betterlite_logging::finops::metering::clock::UtcClock;
use betterlite_server_spend::finops::cloudzero::schedule::CloudZeroLogger;
use betterlite_server_spend::finops::cloudzero::schedule::lease::UsageExportLease;
use betterlite_server_spend::finops::focus::export::FocusEngineFactory;
use betterlite_server_spend::finops::focus::export_schedule::{
    FocusPodLock, RegisteredFocusLogger,
};
use betterlite_server_spend::finops::mavvrik::export::{
    MavvrikEngineFactory, MavvrikFocusLogger, MavvrikLoggerDeps,
};
use betterlite_server_spend::finops::mavvrik::schedule::{
    MavvrikLazyInit, RegisteredMavvrikLogger,
};
use betterlite_server_spend::finops::vantage::store::{VantageCallbackList, VantageLoggers};
use betterlite_server_spend::finops::vantage_settings::VANTAGE_CALLBACK;
use jiff::tz::TimeZoneDatabase;
use tokio_util::task::TaskTracker;

use crate::deployment_sync::callbacks::CallbackSetting;
use crate::deployment_sync::ports::DatabaseHandle;
use crate::job_scheduler::BoxFuture;

mod capture;
pub mod engines;
mod loggers;
mod setup;
mod tests;

pub type CallbackNames = Arc<dyn Fn() -> BoxFuture<'static, ExportCallbacks> + Send + Sync>;

pub struct FinopsExports<FocusF, MavvrikF, Sender, Time>
where
    FocusF: FocusEngineFactory,
    MavvrikF: MavvrikEngineFactory,
{
    pub database: DatabaseHandle,
    pub cipher: Arc<DbCipher>,
    pub vantage_loggers: Arc<VantageLoggers>,
    pub names: CallbackNames,
    pub cloudzero_loggers: Mutex<Vec<Arc<CloudZeroLogger<Sender, Time>>>>,
    pub focus_loggers: Mutex<Vec<RegisteredFocusLogger<FocusF>>>,
    pub mavvrik_loggers: Vec<RegisteredMavvrikLogger<MavvrikF>>,
    pub focus_factory: FocusF,
    pub mavvrik_factory: MavvrikF,
    pub environment: BTreeMap<String, String>,
    pub clock: Arc<dyn UtcClock>,
    pub pod_lock: Option<Arc<dyn FocusPodLock>>,
    pub tasks: TaskTracker,
    pub cloudzero_transport: Sender,
    pub cloudzero_clock: Time,
    pub timezone_database: TimeZoneDatabase,
    pub lease: Option<Arc<dyn UsageExportLease>>,
}

impl<FocusF, MavvrikF, Sender, Time> MavvrikLazyInit<MavvrikF>
    for FinopsExports<FocusF, MavvrikF, Sender, Time>
where
    FocusF: FocusEngineFactory + Clone + 'static,
    FocusF::Engine: 'static,
    MavvrikF: MavvrikEngineFactory + Clone + 'static,
    MavvrikF::Engine: 'static,
    Sender: BillingTransport + Clone + Send + Sync + 'static,
    Time: Clock + Clone + 'static,
{
    fn initialize(&self, _logging_integration: &str) -> Option<Arc<MavvrikFocusLogger<MavvrikF>>> {
        let deps = MavvrikLoggerDeps {
            clock: Arc::clone(&self.clock),
            pod_lock: self.pod_lock.as_ref().map(Arc::clone),
            tasks: self.tasks.clone(),
        };
        match MavvrikFocusLogger::new(&self.environment, self.mavvrik_factory.clone(), deps) {
            Ok(logger) => Some(Arc::new(logger)),
            Err(error) => {
                tracing::error!(%error, "the Mavvrik FOCUS export logger could not be created");
                None
            }
        }
    }
}

pub struct ExportCallbacks {
    names: Vec<String>,
    vantage: Vec<VantageCallbackList>,
}

impl ExportCallbacks {
    #[must_use]
    pub fn resolve(settings: &SettingsStore) -> Self {
        let callbacks = settings.get("callbacks");
        let names = match callbacks {
            Some(JsonValue::String(name)) => vec![name.clone()],
            Some(JsonValue::Array(entries)) => entries
                .iter()
                .filter_map(JsonValue::as_str)
                .map(str::to_owned)
                .collect(),
            None
            | Some(
                JsonValue::Null | JsonValue::Bool(_) | JsonValue::Number(_) | JsonValue::Object(_),
            ) => Vec::new(),
        };
        Self {
            names,
            vantage: vantage_lists(settings),
        }
    }
}

fn vantage_lists(settings: &SettingsStore) -> Vec<VantageCallbackList> {
    let requested = |setting: CallbackSetting| {
        settings
            .get(setting.name())
            .and_then(JsonValue::as_array)
            .is_some_and(|entries| {
                entries
                    .iter()
                    .any(|entry| entry.as_str() == Some(VANTAGE_CALLBACK))
            })
    };
    let mut lists = Vec::new();
    let both = requested(CallbackSetting::Callbacks);
    // The database expands "callbacks" into events without owning a general callback.
    if both && settings.resolution("callbacks").source() != FieldSource::Db {
        lists.push(VantageCallbackList::Callbacks);
    }
    if both || requested(CallbackSetting::SuccessCallback) {
        lists.extend([
            VantageCallbackList::Success,
            VantageCallbackList::AsyncSuccess,
        ]);
    }
    if both || requested(CallbackSetting::FailureCallback) {
        lists.extend([
            VantageCallbackList::Failure,
            VantageCallbackList::AsyncFailure,
        ]);
    }
    lists
}
