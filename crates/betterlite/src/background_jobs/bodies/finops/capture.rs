use std::sync::{Arc, Mutex, PoisonError};

use betterlite_server_spend::finops::cloudzero::schedule::background::{
    CloudZeroExportJob, CloudZeroScheduler,
};
use betterlite_server_spend::finops::focus::export::{FocusEngineFactory, FocusLogger};
use betterlite_server_spend::finops::focus::export_schedule::{
    FOCUS_USAGE_DATA_JOB_NAME, FocusScheduler, ScheduleTrigger, initialize_focus_export_job,
};
use betterlite_server_spend::finops::mavvrik::export::{MavvrikEngineFactory, MavvrikFocusLogger};
use betterlite_server_spend::finops::mavvrik::schedule::{
    MavvrikScheduler, initialize_mavvrik_export_job,
};
use betterlite_server_spend::finops::vantage::VANTAGE_USAGE_DATA_JOB_NAME;
use betterlite_server_spend::finops::vantage::export::VantageExportLogger;
use betterlite_server_spend::finops::vantage::export_schedule::VantageScheduler;

use super::super::error::JobBodyError;
use crate::job_scheduler::BoxFuture;

pub(super) trait StoreCaptured<T> {
    fn store(&self, captured: T) -> Result<(), JobBodyError>;
    fn take(&self) -> Option<T>;
}

impl<T> StoreCaptured<T> for Mutex<Option<T>> {
    fn store(&self, captured: T) -> Result<(), JobBodyError> {
        *self.lock().unwrap_or_else(PoisonError::into_inner) = Some(captured);
        Ok(())
    }

    fn take(&self) -> Option<T> {
        let mut guard = self.lock().unwrap_or_else(PoisonError::into_inner);
        guard.take()
    }
}

pub(super) struct CloudZeroCapture(pub(super) Option<(String, i64, Arc<dyn CloudZeroExportJob>)>);

impl CloudZeroScheduler for CloudZeroCapture {
    fn add_interval_job(
        &mut self,
        job_id: &str,
        interval_minutes: i64,
        job: Arc<dyn CloudZeroExportJob>,
    ) {
        self.0 = Some((job_id.to_owned(), interval_minutes, job));
    }
}

pub(super) struct CapturedFocus<F: FocusEngineFactory> {
    pub(super) logger: Arc<FocusLogger<F>>,
    pub(super) trigger: ScheduleTrigger,
}

pub(super) struct FocusCapture<F: FocusEngineFactory>(pub(super) Mutex<Option<CapturedFocus<F>>>);

impl<F: FocusEngineFactory> FocusScheduler<F> for FocusCapture<F> {
    type Error = JobBodyError;

    fn add_job(
        &self,
        logger: Arc<FocusLogger<F>>,
        trigger: ScheduleTrigger,
    ) -> Result<(), JobBodyError> {
        self.0.store(CapturedFocus { logger, trigger })
    }
}

pub(super) struct CapturedVantage {
    pub(super) logger: Arc<dyn VantageExportLogger>,
    pub(super) trigger: ScheduleTrigger,
}

pub(super) struct VantageCapture(pub(super) Mutex<Option<CapturedVantage>>);

impl VantageScheduler for VantageCapture {
    type Error = JobBodyError;

    fn add_job(
        &self,
        logger: Arc<dyn VantageExportLogger>,
        trigger: ScheduleTrigger,
    ) -> Result<(), JobBodyError> {
        self.0.store(CapturedVantage { logger, trigger })
    }
}

pub(super) struct CapturedMavvrik<F: MavvrikEngineFactory> {
    pub(super) logger: Arc<MavvrikFocusLogger<F>>,
    pub(super) trigger: ScheduleTrigger,
}

pub(super) struct MavvrikCapture<F: MavvrikEngineFactory>(
    pub(super) Mutex<Option<CapturedMavvrik<F>>>,
);

impl<F: MavvrikEngineFactory> MavvrikScheduler<F> for MavvrikCapture<F> {
    type Error = JobBodyError;

    fn add_job(
        &self,
        logger: Arc<MavvrikFocusLogger<F>>,
        _job_id: &str,
        trigger: ScheduleTrigger,
        _replace_existing: bool,
    ) -> Result<(), JobBodyError> {
        self.0.store(CapturedMavvrik { logger, trigger })
    }
}

pub(super) trait ExportJobSource {
    type Logger: Send + Sync + ?Sized + 'static;
    const JOB_ID: &'static str;
    const REPLACE_EXISTING: bool;
    const INIT_FAILURE: &'static str;

    fn take(&self) -> Option<(Arc<Self::Logger>, ScheduleTrigger)>;
    fn run(logger: Arc<Self::Logger>) -> BoxFuture<'static, ()>;
}

const MAVVRIK_JOB_NAME: &str = "mavvrik_focus_export_usage_data";

impl<F: FocusEngineFactory + 'static> ExportJobSource for FocusCapture<F>
where
    F::Engine: 'static,
{
    type Logger = FocusLogger<F>;
    const JOB_ID: &'static str = FOCUS_USAGE_DATA_JOB_NAME;
    const REPLACE_EXISTING: bool = false;
    const INIT_FAILURE: &'static str = "the FOCUS export background job could not be initialized";

    fn take(&self) -> Option<(Arc<Self::Logger>, ScheduleTrigger)> {
        let captured = self.0.take()?;
        Some((captured.logger, captured.trigger))
    }

    fn run(logger: Arc<Self::Logger>) -> BoxFuture<'static, ()> {
        Box::pin(async move {
            if let Err(error) = initialize_focus_export_job(logger.as_ref()).await {
                tracing::error!(%error, "the FOCUS export job failed");
            }
        })
    }
}

impl ExportJobSource for VantageCapture {
    type Logger = dyn VantageExportLogger;
    const JOB_ID: &'static str = VANTAGE_USAGE_DATA_JOB_NAME;
    const REPLACE_EXISTING: bool = false;
    const INIT_FAILURE: &'static str = "the VANTAGE export background job could not be initialized";

    fn take(&self) -> Option<(Arc<Self::Logger>, ScheduleTrigger)> {
        let captured = self.0.take()?;
        Some((captured.logger, captured.trigger))
    }

    fn run(logger: Arc<Self::Logger>) -> BoxFuture<'static, ()> {
        Box::pin(async move {
            if let Err(error) = logger.initialize_focus_export_job().await {
                tracing::error!(%error, "the VANTAGE export job failed");
            }
        })
    }
}

impl<F: MavvrikEngineFactory + 'static> ExportJobSource for MavvrikCapture<F>
where
    F::Engine: 'static,
{
    type Logger = MavvrikFocusLogger<F>;
    const JOB_ID: &'static str = MAVVRIK_JOB_NAME;
    const REPLACE_EXISTING: bool = true;
    const INIT_FAILURE: &'static str =
        "the Mavvrik FOCUS export background job could not be initialized";

    fn take(&self) -> Option<(Arc<Self::Logger>, ScheduleTrigger)> {
        let captured = self.0.take()?;
        Some((captured.logger, captured.trigger))
    }

    fn run(logger: Arc<Self::Logger>) -> BoxFuture<'static, ()> {
        Box::pin(async move {
            if let Err(error) = initialize_mavvrik_export_job(logger.as_ref()).await {
                tracing::error!(%error, "the Mavvrik FOCUS export job failed");
            }
        })
    }
}
