use std::collections::BTreeMap;
use std::fmt::Display;
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_config::sections::callback_settings::Settings as CallbackSettings;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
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
use secrecy::ExposeSecret as _;

use super::super::super::ports::ExportJob;
use super::super::trigger::{interval_trigger, schedule_trigger};
use super::FinopsExports;
use super::capture::{
    CloudZeroCapture, ExportJobSource, FocusCapture, MavvrikCapture, VantageCapture,
};
use crate::job_scheduler::{BoxFuture, JobFn};

const FOCUS_CALLBACK: &str = "focus";
const MAVVRIK_CALLBACK: &str = "mavvrik";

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

// Use the first alias as an opaque identity so the endpoint never enters the registry or logs.
pub(super) fn generic_loggers(settings: &CallbackSettings) -> BTreeMap<String, String> {
    let entries = settings.generic_api_entries();
    let mut identities = BTreeMap::new();
    let mut loggers = BTreeMap::new();
    for (name, api) in &entries {
        let (Some(endpoint), Some(_)) = (&api.endpoint, &api.headers) else {
            tracing::warn!(name, "generic_api callback is missing endpoint or headers");
            continue;
        };
        let format = api.log_format.as_deref().unwrap_or("json_array");
        // The resolved duration loses the distinction between YAML 3 and 3.0.
        let timeout = settings.callback_settings.get(name).and_then(|entry| {
            let variables = entry.exposed_variables();
            variables.get("timeout")?.parse::<u64>().ok()
        });
        let key = (endpoint.expose_secret(), api.max_retries, timeout, format);
        let alias = identities
            .entry(key)
            .or_insert_with(|| format!("generic_api/{name}"));
        loggers.insert(name.clone(), alias.clone());
    }
    loggers
}
