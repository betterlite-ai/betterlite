use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_logging::finops::cloudzero::delivery::transport::{BillingTransport, Clock};
use betterlite_logging::finops::metering::clock::UtcClock;
use betterlite_server_spend::finops::cloudzero::schedule::CloudZeroLogger;
use betterlite_server_spend::finops::cloudzero::schedule::background::init_cloudzero_background_job;
use betterlite_server_spend::finops::cloudzero_settings::is_cloudzero_setup;
use betterlite_server_spend::finops::focus::export::{FocusEngineFactory, FocusLoggerDeps};
use betterlite_server_spend::finops::focus::export_schedule::{
    FOCUS_USAGE_DATA_JOB_NAME, FocusPodLock, RegisteredFocusLogger, init_focus_export_job,
    initialize_focus_export_job,
};
use betterlite_server_spend::finops::mavvrik::export::{
    MavvrikEngineFactory, MavvrikFocusLogger, MavvrikLoggerDeps,
};
use betterlite_server_spend::finops::mavvrik::schedule::{
    MavvrikLazyInit, RegisteredMavvrikLogger, init_mavvrik_background_job,
    initialize_mavvrik_export_job,
};
use betterlite_server_spend::finops::vantage::VANTAGE_USAGE_DATA_JOB_NAME;
use betterlite_server_spend::finops::vantage::export_schedule::init_vantage_background_job;
use betterlite_server_spend::finops::vantage::store::VantageLoggers;
use betterlite_server_spend::finops::vantage_settings::is_vantage_setup;
use tokio_util::task::TaskTracker;

use self::capture::{CloudZeroCapture, FocusCapture, MavvrikCapture, VantageCapture};
use super::super::ports::ExportJob;
use super::trigger::{interval_trigger, schedule_trigger};
use crate::deployment_sync::ports::DatabaseHandle;
use crate::job_scheduler::JobFn;

mod capture;
mod setup;

const MAVVRIK_CALLBACK: &str = "mavvrik";

pub struct FinopsExports<FocusF, MavvrikF, Sender, Time>
where
    FocusF: FocusEngineFactory + Clone + 'static,
    FocusF::Engine: 'static,
    MavvrikF: MavvrikEngineFactory + Clone + 'static,
    MavvrikF::Engine: 'static,
    Sender: BillingTransport + Clone + Send + Sync + 'static,
    Time: Clock + Clone + 'static,
{
    pub database: DatabaseHandle,
    pub cipher: Arc<DbCipher>,
    pub vantage_loggers: Arc<VantageLoggers>,
    pub callbacks: Vec<String>,
    pub cloudzero_loggers: Vec<Arc<CloudZeroLogger<Sender, Time>>>,
    pub focus_loggers: Vec<RegisteredFocusLogger<FocusF>>,
    pub mavvrik_loggers: Vec<RegisteredMavvrikLogger<MavvrikF>>,
    pub focus_factory: FocusF,
    pub mavvrik_factory: MavvrikF,
    pub environment: BTreeMap<String, String>,
    pub clock: Arc<dyn UtcClock>,
    pub pod_lock: Option<Arc<dyn FocusPodLock>>,
    pub tasks: TaskTracker,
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

    pub(super) fn focus_deps(&self) -> FocusLoggerDeps<FocusF> {
        FocusLoggerDeps {
            factory: self.focus_factory.clone(),
            clock: Arc::clone(&self.clock),
            pod_lock: self.pod_lock.as_ref().map(Arc::clone),
            tasks: self.tasks.clone(),
        }
    }

    async fn cloudzero_job(&self) -> Option<ExportJob> {
        if !is_cloudzero_setup(self.database_client(), &self.callbacks).await {
            return None;
        }
        let mut capture = CloudZeroCapture::new();
        init_cloudzero_background_job(&mut capture, &self.cloudzero_loggers);
        let (id, interval_minutes, job) = capture.0?;
        let trigger = interval_trigger(interval_minutes.checked_mul(60)?)?;
        let run: JobFn = Arc::new(move || {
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

    fn focus_job(&self) -> Option<ExportJob> {
        let capture = FocusCapture::<FocusF>::new();
        if let Err(error) = init_focus_export_job(&self.focus_loggers, &capture) {
            tracing::error!(%error, "the FOCUS export background job could not be initialized");
            return None;
        }
        let captured = capture.take()?;
        let trigger = schedule_trigger(captured.trigger)?;
        let logger = captured.logger;
        let run: JobFn = Arc::new(move || {
            let target = Arc::clone(&logger);
            Box::pin(async move {
                if let Err(error) = initialize_focus_export_job(target.as_ref()).await {
                    tracing::error!(%error, "the FOCUS export job failed");
                }
            })
        });
        Some(ExportJob {
            id: FOCUS_USAGE_DATA_JOB_NAME.to_owned(),
            trigger,
            run,
            replace_existing: false,
        })
    }

    async fn vantage_job(&self) -> Option<ExportJob> {
        if !is_vantage_setup(
            self.database_client(),
            &self.callbacks,
            &self.vantage_loggers,
        )
        .await
        {
            return None;
        }
        let capture = VantageCapture::new();
        if let Err(error) = init_vantage_background_job(&self.vantage_loggers, &capture) {
            tracing::error!(%error, "the VANTAGE export background job could not be initialized");
            return None;
        }
        let captured = capture.take()?;
        let trigger = schedule_trigger(captured.trigger)?;
        let logger = captured.logger;
        let run: JobFn = Arc::new(move || {
            let target = Arc::clone(&logger);
            Box::pin(async move {
                if let Err(error) = target.initialize_focus_export_job().await {
                    tracing::error!(%error, "the VANTAGE export job failed");
                }
            })
        });
        Some(ExportJob {
            id: VANTAGE_USAGE_DATA_JOB_NAME.to_owned(),
            trigger,
            run,
            replace_existing: false,
        })
    }

    fn mavvrik_configured(&self) -> bool {
        self.callbacks
            .iter()
            .any(|callback| callback == MAVVRIK_CALLBACK)
    }

    fn mavvrik_job(&self) -> Option<ExportJob> {
        let capture = MavvrikCapture::<MavvrikF>::new();
        if let Err(error) = init_mavvrik_background_job(
            &self.mavvrik_loggers,
            self.mavvrik_configured(),
            self,
            &capture,
        ) {
            tracing::error!(
                %error,
                "the Mavvrik FOCUS export background job could not be initialized"
            );
            return None;
        }
        let captured = capture.take()?;
        let trigger = schedule_trigger(captured.trigger)?;
        let logger = captured.logger;
        let run: JobFn = Arc::new(move || {
            let target = Arc::clone(&logger);
            Box::pin(async move {
                if let Err(error) = initialize_mavvrik_export_job(target.as_ref()).await {
                    tracing::error!(%error, "the Mavvrik FOCUS export job failed");
                }
            })
        });
        Some(ExportJob {
            id: captured.job_id,
            trigger,
            run,
            replace_existing: captured.replace_existing,
        })
    }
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
