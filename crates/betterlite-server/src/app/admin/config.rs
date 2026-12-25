mod tests;

use std::sync::Arc;

use axum::Router;

use crate::admin_settings_views::{
    self, ALERTING_SETTINGS_PATH, AdminSettingsState, MODEL_SETTINGS_PATH,
};
use crate::config_fields::ports::ConfigFieldRows;
use crate::config_fields::rows::TableConfigFieldRows;
use crate::proxy_logging::state::ProxyLogging;
use crate::state::ServerState;

pub(crate) const PATHS: [&str; 2] = [MODEL_SETTINGS_PATH, ALERTING_SETTINGS_PATH];

pub(crate) fn mount_config(router: Router, state: &Arc<ServerState>) -> Router {
    let shared = &state.shared;
    // the config file as loaded, the LiteLLM_Config rows behind prisma_client and the live Slack alerting arguments
    let views = AdminSettingsState {
        config: Arc::clone(&shared.proxy_config),
        database: shared
            .routed_db
            .clone()
            .map(|stores| -> Arc<dyn ConfigFieldRows> {
                Arc::new(TableConfigFieldRows { stores })
            }),
        alerting: Arc::<ProxyLogging>::clone(&shared.proxy_logging),
    };
    router.merge(admin_settings_views::routes(views))
}
