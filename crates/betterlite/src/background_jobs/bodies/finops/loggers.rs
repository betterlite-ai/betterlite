use std::fmt::Display;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::finops::vantage_settings::get_vantage_settings;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::finops::cloudzero::delivery::transport::{BillingTransport, Clock};
use betterlite_server_spend::finops::cloudzero::schedule::background::init_cloudzero_background_job;
use betterlite_server_spend::finops::cloudzero::schedule::{
    CloudZeroLogger, CloudZeroSettings, ExportPipeline,
};
use betterlite_server_spend::finops::cloudzero_settings::{CLOUDZERO_CALLBACK, is_cloudzero_setup};
use betterlite_server_spend::finops::focus::export::{
    FocusEngineFactory, FocusLogger, FocusLoggerDeps, FocusLoggerParams,
};
use betterlite_server_spend::finops::focus::export_schedule::{
    FocusLoggerType, RegisteredFocusLogger, init_focus_export_job,
};
use betterlite_server_spend::finops::mavvrik::export::MavvrikEngineFactory;
use betterlite_server_spend::finops::mavvrik::schedule::init_mavvrik_background_job;
use betterlite_server_spend::finops::vantage::export::{VantageExportLogger, VantageLogger};
use betterlite_server_spend::finops::vantage::export_schedule::init_vantage_background_job;
use betterlite_server_spend::finops::vantage::settings::VantageLoggerParams;
use betterlite_server_spend::finops::vantage::store::VantageCallbackList;
use betterlite_server_spend::finops::vantage_settings::{VANTAGE_CALLBACK, is_vantage_setup_in_db};

use super::super::super::ports::{
    ExportJob, SpendExportKind, SpendExportSetup, SpendExports, VantageSetup,
};
use super::super::trigger::{interval_trigger, schedule_trigger};
use super::FinopsExports;
use super::capture::{
    CloudZeroCapture, ExportJobSource, FocusCapture, MavvrikCapture, VantageCapture,
};
use crate::job_scheduler::{BoxFuture, JobFn};

const FOCUS_CALLBACK: &str = "focus";
const MAVVRIK_CALLBACK: &str = "mavvrik";

// Like the catalog's Vantage logger, this callback exports spend rows and handles no request events.
pub(super) struct VantageCallback;

impl CallbackLogger for VantageCallback {
    fn callback_name(&self) -> &str {
        VANTAGE_CALLBACK
    }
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

    pub(super) async fn cloudzero_job(&self, names: &[String]) -> Option<ExportJob> {
        if !is_cloudzero_setup(self.database_client(), names).await {
            return None;
        }
        self.ensure_cloudzero_logger(names);
        let mut capture = CloudZeroCapture(None);
        let loggers = self
            .cloudzero_loggers
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        init_cloudzero_background_job(&mut capture, loggers.as_slice());
        drop(loggers);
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

    pub(super) fn focus_job(&self, names: &[String]) -> Option<ExportJob> {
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

    pub(super) fn vantage_job(&self) -> Option<ExportJob> {
        let capture = VantageCapture(Mutex::new(None));
        let init = init_vantage_background_job(&self.vantage_loggers, &capture);
        finish_job(&capture, init)
    }

    pub(super) fn mavvrik_job(&self, names: &[String]) -> Option<ExportJob> {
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

    fn focus_logger_deps(&self) -> FocusLoggerDeps<FocusF> {
        FocusLoggerDeps {
            factory: self.focus_factory.clone(),
            clock: Arc::clone(&self.clock),
            pod_lock: self.pod_lock.as_ref().map(Arc::clone),
            tasks: self.tasks.clone(),
        }
    }

    pub(super) fn ensure_focus_logger(&self, names: &[String]) {
        if !names.iter().any(|name| name == FOCUS_CALLBACK) {
            return;
        }
        let mut loggers = self
            .focus_loggers
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if loggers
            .iter()
            .any(|entry| entry.logger_type == FocusLoggerType::Focus)
        {
            return;
        }
        let deps = self.focus_logger_deps();
        match FocusLogger::new(&self.environment, FocusLoggerParams::default(), deps) {
            Ok(logger) => loggers.push(RegisteredFocusLogger {
                logger: Arc::new(logger),
                logger_type: FocusLoggerType::Focus,
            }),
            Err(error) => {
                tracing::error!(%error, "the FOCUS export logger could not be created");
            }
        }
    }

    pub(super) fn ensure_cloudzero_logger(&self, names: &[String]) {
        if names.iter().all(|name| name != CLOUDZERO_CALLBACK) {
            return;
        }
        let mut loggers = self
            .cloudzero_loggers
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !loggers.is_empty() {
            return;
        }
        let Ok(settings) = CloudZeroSettings::resolve(None, None, None, &self.environment)
            .inspect_err(|error| {
                tracing::error!(%error, "the CloudZero logger could not be created");
            })
        else {
            return;
        };
        let pipeline = ExportPipeline {
            store: self.database.store.as_ref().clone(),
            timezone_database: self.timezone_database.clone(),
            clock: self.cloudzero_clock.clone(),
            transport: self.cloudzero_transport.clone(),
        };
        let lease = self.lease.as_ref().map(Arc::clone);
        loggers.push(Arc::new(CloudZeroLogger {
            settings,
            pipeline,
            lease,
        }));
    }

    pub(super) fn ensure_vantage_logger(
        &self,
        params: VantageLoggerParams,
        lists: &[VantageCallbackList],
    ) {
        if lists
            .iter()
            .all(|list| self.vantage_loggers.has_registered_in(*list))
        {
            return;
        }
        let created = VantageLogger::new(&self.environment, params, self.focus_logger_deps());
        let logger: Arc<dyn VantageExportLogger> = match created {
            Ok(logger) => Arc::new(logger),
            Err(error) => {
                tracing::error!(%error, "the Vantage logger could not be created");
                return;
            }
        };
        for &list in lists {
            self.vantage_loggers.register(Arc::clone(&logger), list);
        }
    }
}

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
