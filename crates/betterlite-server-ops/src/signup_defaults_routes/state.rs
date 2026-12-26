use super::{budgets::TeamBudgets, references::References};
use crate::settings_services::ports::{ConfigAudit, LitellmSettingPublisher};
use betterlite_server_mcp::proxy_config_state::{
    database::ConfigStateDatabase, state::ProxyConfigState,
};
use std::sync::Arc;

#[derive(Clone)]
pub struct SignupState {
    pub config: Arc<ProxyConfigState>,
    pub references: Option<Arc<dyn References>>,
    pub budgets: Arc<dyn TeamBudgets>,
    pub database: Option<Arc<dyn ConfigStateDatabase>>,
    pub runtime: Arc<dyn LitellmSettingPublisher>,
    pub audit: Arc<dyn ConfigAudit>,
}
