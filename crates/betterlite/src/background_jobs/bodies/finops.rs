use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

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
use betterlite_server_spend::finops::vantage::store::VantageLoggers;
use jiff::tz::TimeZoneDatabase;
use tokio_util::task::TaskTracker;

use crate::deployment_sync::ports::DatabaseHandle;
use crate::job_scheduler::BoxFuture;

mod capture;
pub mod engines;
mod loggers;
mod setup;
mod tests;

pub type CallbackNames = Arc<dyn Fn() -> BoxFuture<'static, Vec<String>> + Send + Sync>;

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
