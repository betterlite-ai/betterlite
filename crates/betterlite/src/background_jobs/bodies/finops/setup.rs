use async_trait::async_trait;
use betterlite_db::finops::vantage_settings::get_vantage_settings;
use betterlite_logging::finops::cloudzero::delivery::transport::{BillingTransport, Clock};
use betterlite_server_spend::finops::cloudzero_settings::is_cloudzero_setup;
use betterlite_server_spend::finops::focus::export::FocusEngineFactory;
use betterlite_server_spend::finops::mavvrik::export::MavvrikEngineFactory;
use betterlite_server_spend::finops::vantage::settings::VantageLoggerParams;
use betterlite_server_spend::finops::vantage::store::VantageCallbackList;
use betterlite_server_spend::finops::vantage_settings::is_vantage_setup_in_db;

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
        let callbacks = (self.names)().await;
        self.ensure_vantage_logger(VantageLoggerParams::default(), &callbacks.vantage);
        let configured = callbacks.vantage.contains(&VantageCallbackList::Callbacks);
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
