use std::sync::{Arc, PoisonError};

use betterlite_logging::finops::cloudzero::delivery::transport::{BillingTransport, Clock};
use betterlite_server_spend::finops::cloudzero::schedule::{
    CloudZeroLogger, CloudZeroSettings, ExportPipeline,
};
use betterlite_server_spend::finops::cloudzero_settings::CLOUDZERO_CALLBACK;
use betterlite_server_spend::finops::focus::export::{
    FocusEngineFactory, FocusLogger, FocusLoggerDeps, FocusLoggerParams,
};
use betterlite_server_spend::finops::focus::export_schedule::{
    FocusLoggerType, RegisteredFocusLogger,
};
use betterlite_server_spend::finops::mavvrik::export::MavvrikEngineFactory;
use betterlite_server_spend::finops::vantage::export::{VantageExportLogger, VantageLogger};
use betterlite_server_spend::finops::vantage::settings::VantageLoggerParams;
use betterlite_server_spend::finops::vantage::store::VantageCallbackList;
use betterlite_server_spend::finops::vantage_settings::VANTAGE_CALLBACK;

use super::FinopsExports;

const FOCUS_CALLBACK: &str = "focus";

fn names_include(names: &[String], callback: &str) -> bool {
    names.iter().any(|name| name == callback)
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
    fn focus_logger_deps(&self) -> FocusLoggerDeps<FocusF> {
        FocusLoggerDeps {
            factory: self.focus_factory.clone(),
            clock: Arc::clone(&self.clock),
            pod_lock: self.pod_lock.as_ref().map(Arc::clone),
            tasks: self.tasks.clone(),
        }
    }

    pub(super) fn ensure_focus_logger(&self, names: &[String]) {
        if !names_include(names, FOCUS_CALLBACK) {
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
        if !names_include(names, CLOUDZERO_CALLBACK) {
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

    pub(super) fn ensure_vantage_logger(&self, names: &[String]) {
        if !names_include(names, VANTAGE_CALLBACK)
            || self
                .vantage_loggers
                .has_registered_in(VantageCallbackList::Callbacks)
        {
            return;
        }
        let deps = self.focus_logger_deps();
        match VantageLogger::new(&self.environment, VantageLoggerParams::default(), deps) {
            Ok(logger) => {
                let export_logger: Arc<dyn VantageExportLogger> = Arc::new(logger);
                self.vantage_loggers
                    .register(export_logger, VantageCallbackList::Callbacks);
            }
            Err(error) => {
                tracing::error!(%error, "the Vantage logger could not be created");
            }
        }
    }
}
