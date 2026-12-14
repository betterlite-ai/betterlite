use std::sync::{Arc, Mutex, PoisonError};

use betterlite_server_spend::finops::cloudzero::schedule::background::{
    CloudZeroExportJob, CloudZeroScheduler,
};
use betterlite_server_spend::finops::focus::export::{FocusEngineFactory, FocusLogger};
use betterlite_server_spend::finops::focus::export_schedule::{FocusScheduler, ScheduleTrigger};
use betterlite_server_spend::finops::mavvrik::export::{MavvrikEngineFactory, MavvrikFocusLogger};
use betterlite_server_spend::finops::mavvrik::schedule::MavvrikScheduler;
use betterlite_server_spend::finops::vantage::export::VantageExportLogger;
use betterlite_server_spend::finops::vantage::export_schedule::VantageScheduler;

use super::super::error::JobBodyError;

pub(super) struct CloudZeroCapture(pub(super) Option<(String, i64, Arc<dyn CloudZeroExportJob>)>);

impl CloudZeroCapture {
    pub(super) const fn new() -> Self {
        Self(None)
    }
}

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

pub(super) struct FocusCapture<F: FocusEngineFactory>(Mutex<Option<CapturedFocus<F>>>);

impl<F: FocusEngineFactory> FocusCapture<F> {
    pub(super) const fn new() -> Self {
        Self(Mutex::new(None))
    }

    pub(super) fn take(&self) -> Option<CapturedFocus<F>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).take()
    }
}

impl<F: FocusEngineFactory> FocusScheduler<F> for FocusCapture<F> {
    type Error = JobBodyError;

    fn add_job(
        &self,
        logger: Arc<FocusLogger<F>>,
        trigger: ScheduleTrigger,
    ) -> Result<(), JobBodyError> {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) =
            Some(CapturedFocus { logger, trigger });
        Ok(())
    }
}

pub(super) struct CapturedVantage {
    pub(super) logger: Arc<dyn VantageExportLogger>,
    pub(super) trigger: ScheduleTrigger,
}

pub(super) struct VantageCapture(Mutex<Option<CapturedVantage>>);

impl VantageCapture {
    pub(super) const fn new() -> Self {
        Self(Mutex::new(None))
    }

    pub(super) fn take(&self) -> Option<CapturedVantage> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).take()
    }
}

impl VantageScheduler for VantageCapture {
    type Error = JobBodyError;

    fn add_job(
        &self,
        logger: Arc<dyn VantageExportLogger>,
        trigger: ScheduleTrigger,
    ) -> Result<(), JobBodyError> {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) =
            Some(CapturedVantage { logger, trigger });
        Ok(())
    }
}

pub(super) struct CapturedMavvrik<F: MavvrikEngineFactory> {
    pub(super) logger: Arc<MavvrikFocusLogger<F>>,
    pub(super) job_id: String,
    pub(super) trigger: ScheduleTrigger,
    pub(super) replace_existing: bool,
}

pub(super) struct MavvrikCapture<F: MavvrikEngineFactory>(Mutex<Option<CapturedMavvrik<F>>>);

impl<F: MavvrikEngineFactory> MavvrikCapture<F> {
    pub(super) const fn new() -> Self {
        Self(Mutex::new(None))
    }

    pub(super) fn take(&self) -> Option<CapturedMavvrik<F>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).take()
    }
}

impl<F: MavvrikEngineFactory> MavvrikScheduler<F> for MavvrikCapture<F> {
    type Error = JobBodyError;

    fn add_job(
        &self,
        logger: Arc<MavvrikFocusLogger<F>>,
        job_id: &str,
        trigger: ScheduleTrigger,
        replace_existing: bool,
    ) -> Result<(), JobBodyError> {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(CapturedMavvrik {
            logger,
            job_id: job_id.to_owned(),
            trigger,
            replace_existing,
        });
        Ok(())
    }
}
