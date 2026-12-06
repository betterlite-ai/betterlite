use std::sync::{Arc, Mutex, PoisonError};

use betterlite_auth::auth_model_budgets::global_spend::{ProxyBudgetAlert, ProxyBudgetAlertSink};
use tokio_util::task::TaskTracker;

use crate::failure_hook::alerts::ProxyAlerts;
use crate::failure_hook::ports::{BudgetAlertKind, CallInfo, EntityType};

// budget_alerts(type="proxy_budget", user_info=CallInfo(...)), spawned as LiteLLM's asyncio.create_task is
pub(super) struct BudgetAlerts {
    pub(super) alerts: Arc<Mutex<Option<Arc<ProxyAlerts>>>>,
    pub(super) tasks: TaskTracker,
}

impl ProxyBudgetAlertSink for BudgetAlerts {
    fn schedule(&self, alert: ProxyBudgetAlert) {
        let alerts = self
            .alerts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let Some(alerts) = alerts else {
            return;
        };
        let info = call_info(&alert);
        self.tasks.spawn(async move {
            alerts
                .budget_alerts(BudgetAlertKind::ProxyBudget, &info)
                .await;
        });
    }
}

// the CallInfo budget_alerts reads: the proxy admin as the user, the token and the amounts
fn call_info(alert: &ProxyBudgetAlert) -> CallInfo {
    CallInfo {
        spend: alert.spend,
        max_budget: Some(alert.max_budget),
        soft_budget: None,
        token: Some(alert.token.clone()),
        customer_id: None,
        user_id: Some(alert.admin_name.clone()),
        team_id: None,
        team_alias: None,
        organization_id: None,
        user_email: None,
        key_alias: None,
        projected_exceeded_date: None,
        projected_spend: None,
        event_group: EntityType::Proxy,
        alert_emails: None,
        max_budget_alert_emails: None,
    }
}
