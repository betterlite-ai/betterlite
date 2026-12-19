use std::sync::{Arc, Mutex, PoisonError};

use betterlite_auth::auth_common_checks::context::{UserAlertSink, UserBudgetAlert};
use betterlite_auth::auth_key_budgets::alerts::{
    BudgetAlert, BudgetAlertKind as KeyAlertKind, BudgetAlertSink, EventGroup,
};
use betterlite_auth::auth_key_budgets::money::Money;
use betterlite_auth::auth_model_budgets::global_spend::{ProxyBudgetAlert, ProxyBudgetAlertSink};
use betterlite_auth::auth_tenant_budgets::alerts::{
    TenantAlert, TenantAlertKind, TenantAlertSink, TenantEventGroup,
};
use betterlite_auth::team_budget_admission::alerts::{TeamAlert, TeamAlertKind, TeamAlertSink};
use secrecy::ExposeSecret as _;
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
        let Some(sink) = alerts else {
            return;
        };
        let info = call_info(&alert);
        self.tasks.spawn(async move {
            sink.budget_alerts(BudgetAlertKind::ProxyBudget, &info)
                .await;
        });
    }
}

// B754's four alert sites, each forwarded to budget_alerts with the kind and the CallInfo LiteLLM builds there
pub(super) struct CommonAlerts {
    pub(super) alerts: Arc<Mutex<Option<Arc<ProxyAlerts>>>>,
    pub(super) tasks: TaskTracker,
}

impl CommonAlerts {
    fn send(&self, kind: BudgetAlertKind, info: CallInfo) {
        let alerts = self
            .alerts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let Some(sink) = alerts else {
            return;
        };
        self.tasks.spawn(async move {
            sink.budget_alerts(kind, &info).await;
        });
    }
}

impl UserAlertSink for CommonAlerts {
    fn schedule_user_budget(&self, alert: UserBudgetAlert) {
        let spend = alert.spend;
        let max_budget = alert.max_budget.finite_value();
        let user_id = alert.user_id;
        let user_email = alert.user_email;
        let event_group = EntityType::User;
        let info = CallInfo {
            spend,
            max_budget,
            soft_budget: None,
            token: None,
            customer_id: None,
            user_id: Some(user_id),
            team_id: None,
            team_alias: None,
            organization_id: None,
            user_email,
            key_alias: None,
            projected_exceeded_date: None,
            projected_spend: None,
            event_group,
            alert_emails: None,
            max_budget_alert_emails: None,
        };
        self.send(BudgetAlertKind::UserBudget, info);
    }
}

impl BudgetAlertSink for CommonAlerts {
    fn schedule(&self, alert: BudgetAlert) {
        let kind = match alert.kind {
            KeyAlertKind::TokenBudget => BudgetAlertKind::TokenBudget,
            KeyAlertKind::SoftBudget => BudgetAlertKind::SoftBudget,
            KeyAlertKind::MaxBudgetAlert => BudgetAlertKind::MaxBudgetAlert,
        };
        let event_group = match alert.event_group {
            EventGroup::Key => EntityType::Key,
            EventGroup::TeamMember => EntityType::TeamMember,
        };
        let info = CallInfo {
            spend: alert.spend,
            max_budget: alert.max_budget.and_then(Money::finite_value),
            soft_budget: alert.soft_budget.and_then(Money::finite_value),
            token: alert
                .token
                .as_ref()
                .map(|token| token.expose_secret().to_owned()),
            customer_id: None,
            user_id: alert.user_id,
            team_id: alert.team_id,
            team_alias: alert.team_alias,
            organization_id: alert.organization_id,
            user_email: alert.user_email,
            key_alias: alert.key_alias,
            projected_exceeded_date: None,
            projected_spend: None,
            event_group,
            alert_emails: None,
            max_budget_alert_emails: alert.max_budget_alert_emails,
        };
        self.send(kind, info);
    }
}

impl TeamAlertSink for CommonAlerts {
    fn schedule(&self, alert: TeamAlert) {
        let kind = match alert.kind {
            TeamAlertKind::TeamBudget => BudgetAlertKind::TeamBudget,
            TeamAlertKind::SoftBudget => BudgetAlertKind::SoftBudget,
        };
        self.send(kind, team_info(alert));
    }
}

// the team alert as CallInfo: event group Team, with the token and alert emails it carries
fn team_info(alert: TeamAlert) -> CallInfo {
    let spend = alert.spend;
    let max_budget = alert.max_budget;
    let soft_budget = alert.soft_budget;
    let token = alert
        .token
        .as_ref()
        .map(|token| token.expose_secret().to_owned());
    let user_id = alert.user_id;
    let team_id = alert.team_id;
    let team_alias = alert.team_alias;
    let organization_id = alert.organization_id;
    let key_alias = alert.key_alias;
    let alert_emails = alert.alert_emails;
    CallInfo {
        spend,
        max_budget,
        soft_budget,
        token,
        customer_id: None,
        user_id,
        team_id,
        team_alias,
        organization_id,
        user_email: None,
        key_alias,
        projected_exceeded_date: None,
        projected_spend: None,
        event_group: EntityType::Team,
        alert_emails,
        max_budget_alert_emails: None,
    }
}

impl TenantAlertSink for CommonAlerts {
    fn schedule(&self, alert: TenantAlert) {
        let kind = match alert.kind {
            TenantAlertKind::ProjectBudget => BudgetAlertKind::ProjectBudget,
            TenantAlertKind::OrganizationBudget => BudgetAlertKind::OrganizationBudget,
            TenantAlertKind::SoftBudget => BudgetAlertKind::SoftBudget,
        };
        let event_group = match alert.event_group {
            TenantEventGroup::Project => EntityType::Project,
            TenantEventGroup::Organization => EntityType::Organization,
        };
        let token = alert
            .token
            .as_ref()
            .map(|token| token.expose_secret().to_owned());
        let user_id = alert.user_id;
        let team_id = alert.team_id;
        let team_alias = alert.team_alias;
        let organization_id = alert.organization_id;
        let info = CallInfo {
            spend: alert.spend,
            max_budget: alert.max_budget,
            soft_budget: alert.soft_budget,
            token,
            customer_id: None,
            user_id,
            team_id,
            team_alias,
            organization_id,
            user_email: None,
            key_alias: None,
            projected_exceeded_date: None,
            projected_spend: None,
            event_group,
            alert_emails: None,
            max_budget_alert_emails: None,
        };
        self.send(kind, info);
    }
}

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

mod tests;
