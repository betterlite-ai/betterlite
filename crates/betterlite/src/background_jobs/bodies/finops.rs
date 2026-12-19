use std::collections::BTreeMap;
use std::fmt::Display;
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_logging::finops::cloudzero::delivery::transport::{BillingTransport, Clock};
use betterlite_logging::finops::metering::clock::UtcClock;
use betterlite_server_spend::finops::cloudzero::schedule::CloudZeroLogger;
use betterlite_server_spend::finops::cloudzero::schedule::background::init_cloudzero_background_job;
use betterlite_server_spend::finops::cloudzero::schedule::lease::UsageExportLease;
use betterlite_server_spend::finops::cloudzero_settings::is_cloudzero_setup;
use betterlite_server_spend::finops::focus::export::FocusEngineFactory;
use betterlite_server_spend::finops::focus::export_schedule::{
    FocusPodLock, RegisteredFocusLogger, init_focus_export_job,
};
use betterlite_server_spend::finops::mavvrik::export::{
    MavvrikEngineFactory, MavvrikFocusLogger, MavvrikLoggerDeps,
};
use betterlite_server_spend::finops::mavvrik::schedule::{
    MavvrikLazyInit, RegisteredMavvrikLogger, init_mavvrik_background_job,
};
use betterlite_server_spend::finops::vantage::export_schedule::init_vantage_background_job;
use betterlite_server_spend::finops::vantage::store::VantageLoggers;
use betterlite_server_spend::finops::vantage_settings::is_vantage_setup;
use jiff::tz::TimeZoneDatabase;
use tokio_util::task::TaskTracker;

use self::capture::{
    CloudZeroCapture, ExportJobSource, FocusCapture, MavvrikCapture, VantageCapture,
};
use super::super::ports::ExportJob;
use super::trigger::{interval_trigger, schedule_trigger};
use crate::deployment_sync::ports::DatabaseHandle;
use crate::job_scheduler::{BoxFuture, JobFn};

mod capture;
pub mod engines;
mod loggers;
mod setup;
mod tests;

const MAVVRIK_CALLBACK: &str = "mavvrik";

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

impl<FocusF, MavvrikF, Sender, Time> FinopsExports<FocusF, MavvrikF, Sender, Time>
where
    FocusF: FocusEngineFactory + Clone + 'static,
    FocusF::Engine: 'static,
    MavvrikF: MavvrikEngineFactory + Clone + 'static,
    MavvrikF::Engine: 'static,
    Sender: BillingTransport + Clone + Send + Sync + 'static,
    Time: Clock + Clone + 'static,
{
    pub(super) fn database_client(&self) -> Option<PrismaClient<'_>> {
        self.database.store.pool.as_ref()?;
        Some(self.database.client())
    }

    async fn cloudzero_job(&self, names: &[String]) -> Option<ExportJob> {
        if !is_cloudzero_setup(self.database_client(), names).await {
            return None;
        }
        self.ensure_cloudzero_logger(names);
        let mut capture = CloudZeroCapture(None);
        {
            let loggers = self
                .cloudzero_loggers
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            init_cloudzero_background_job(&mut capture, loggers.as_slice());
        }
        let (id, interval_minutes, job) = capture.0?;
        let trigger = interval_trigger(interval_minutes.checked_mul(60)?)?;
        let run: JobFn = Arc::new(move || -> BoxFuture<'static, ()> {
            let target = Arc::clone(&job);
            Box::pin(async move { target.run().await })
        });
        Some(ExportJob {
            id,
            trigger,
            run,
            replace_existing: false,
        })
    }

    fn focus_job(&self, names: &[String]) -> Option<ExportJob> {
        self.ensure_focus_logger(names);
        self.focus_capture_job(&FocusCapture::<FocusF>(Mutex::new(None)))
    }

    fn focus_capture_job(&self, capture: &FocusCapture<FocusF>) -> Option<ExportJob> {
        let loggers = self
            .focus_loggers
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        finish_job(capture, init_focus_export_job(loggers.as_slice(), capture))
    }

    async fn vantage_job(&self, names: &[String]) -> Option<ExportJob> {
        let setup = is_vantage_setup(self.database_client(), names, &self.vantage_loggers);
        if !setup.await {
            return None;
        }
        self.ensure_vantage_logger(names);
        let capture = VantageCapture(Mutex::new(None));
        let init = init_vantage_background_job(&self.vantage_loggers, &capture);
        finish_job(&capture, init)
    }

    fn mavvrik_job(&self, names: &[String]) -> Option<ExportJob> {
        let capture = MavvrikCapture::<MavvrikF>(Mutex::new(None));
        let configured = names.iter().any(|callback| callback == MAVVRIK_CALLBACK);
        let init = init_mavvrik_background_job(&self.mavvrik_loggers, configured, self, &capture);
        if let Err(error) = &init {
            tracing::error!(
                %error,
                "the Mavvrik FOCUS export background job could not be initialized"
            );
            return None;
        }
        finish_job(&capture, init)
    }
}

fn finish_job<S, E>(capture: &S, init: Result<(), E>) -> Option<ExportJob>
where
    S: ExportJobSource,
    E: Display,
{
    if let Err(error) = init {
        tracing::error!(%error, "{}", S::INIT_FAILURE);
        return None;
    }
    let (logger, scheduled) = capture.take()?;
    let trigger = schedule_trigger(scheduled)?;
    let run: JobFn = Arc::new(move || -> BoxFuture<'static, ()> {
        let target = Arc::clone(&logger);
        S::run(target)
    });
    Some(ExportJob {
        id: S::JOB_ID.to_owned(),
        trigger,
        run,
        replace_existing: S::REPLACE_EXISTING,
    })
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
