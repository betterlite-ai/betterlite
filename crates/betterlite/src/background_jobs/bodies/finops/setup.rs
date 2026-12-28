use std::sync::Arc;

use async_trait::async_trait;
use betterlite_db::finops::vantage_settings::get_vantage_settings;
use betterlite_logging::finops::cloudzero::delivery::transport::{BillingTransport, Clock};
use betterlite_server_spend::finops::cloudzero_settings::is_cloudzero_setup;
use betterlite_server_spend::finops::focus::export::{FocusEngineFactory, FocusLoggerDeps};
use betterlite_server_spend::finops::mavvrik::export::MavvrikEngineFactory;
use betterlite_server_spend::finops::vantage::export::VantageLogger;
use betterlite_server_spend::finops::vantage::settings::VantageLoggerParams;
use betterlite_server_spend::finops::vantage::store::VantageCallbackList;
use betterlite_server_spend::finops::vantage_settings::{VANTAGE_CALLBACK, is_vantage_setup_in_db};

use super::super::super::ports::{
    ExportJob, SpendExportKind, SpendExportSetup, SpendExports, VantageSetup,
};
use super::FinopsExports;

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
        let names = (self.names)().await;
        let configured = names.iter().any(|callback| callback == VANTAGE_CALLBACK);
        if configured {
            self.ensure_vantage_logger(&names);
        }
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
        let cloudzero = is_cloudzero_setup(self.database_client(), &names).await;
        SpendExportSetup { cloudzero, vantage }
    }

    async fn job(&self, kind: SpendExportKind) -> Option<ExportJob> {
        let names = (self.names)().await;
        match kind {
            SpendExportKind::CloudZero => self.cloudzero_job(&names).await,
            SpendExportKind::Focus => self.focus_job(&names),
            SpendExportKind::Vantage => self.vantage_job(&names).await,
            SpendExportKind::Mavvrik => self.mavvrik_job(&names),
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
        let deps = FocusLoggerDeps {
            factory: self.focus_factory.clone(),
            clock: Arc::clone(&self.clock),
            pod_lock: self.pod_lock.as_ref().map(Arc::clone),
            tasks: self.tasks.clone(),
        };
        match VantageLogger::new(&self.environment, params, deps) {
            Ok(logger) => {
                self.vantage_loggers
                    .register(Arc::new(logger), VantageCallbackList::Callbacks);
            }
            Err(error) => {
                tracing::error!(%error, "the stored Vantage logger could not be created");
            }
        }
    }
}
