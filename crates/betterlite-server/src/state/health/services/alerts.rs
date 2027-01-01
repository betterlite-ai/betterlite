use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use crate::alerting::budget_alerts::BudgetAlerts;
use crate::alerting::spend_report_jobs::SpendJobTarget as _;
use crate::alerting::spend_reports::DEFAULT_TIME_RANGE;
use crate::app::callbacks::alerting::jobs::SpendReportTarget;
use crate::app::callbacks::alerting::spend::{SpendCache, SpendSender};
use crate::failure_hook::ports::{BudgetAlertKind, CallInfo, EntityType};
use crate::health_services::alert_tests::{AlertActions, TeamsDelivery, UserBudgetAlert};
use crate::health_services::service_probes::ServiceTestError;
use async_trait::async_trait;
use axum::http::{HeaderMap, HeaderValue, header};
use betterlite_config::sections::alert_settings::types::AlertType;
use betterlite_logging::alert_dispatch::{Alert, AlertLevel};
use betterlite_logging::alert_teams::{MS_TEAMS_WEBHOOK_URL_ENV, build_ms_teams_payload};
use betterlite_logging::budget_email::event::WebhookEvent;
use betterlite_logging::http_analytics_loggers::delivery::{
    DELIVERY_DEADLINE, Delivery as _, PostRequest,
};
use indexmap::IndexMap;
use rust_decimal::Decimal;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::sync::Semaphore;
use tokio::time::timeout;
use tokio_util::task::TaskTracker;
use url::Url;

use super::service_error;

mod tests;

pub(super) struct Alerts {
    pub(super) reports: Arc<SpendReportTarget>,
    pub(super) tasks: TaskTracker,
    pub(super) report_slots: Arc<Semaphore>,
}

impl Alerts {
    fn spawn_report<Report>(&self, report: Report)
    where
        Report: Future<Output = ()> + Send + 'static,
    {
        if let Ok(permit) = Arc::clone(&self.report_slots).try_acquire_owned() {
            drop(self.tasks.spawn(async move {
                let _permit = permit;
                let _result = timeout(Duration::from_secs(30), report).await;
            }));
        }
    }
}

#[async_trait]
impl AlertActions for Alerts {
    async fn send_user_budget_test(&self, alert: &UserBudgetAlert) -> Result<(), ServiceTestError> {
        let runtime = self.reports.logging.slack_alerting();
        let snapshot = runtime.snapshot();
        let budgets = BudgetAlerts {
            alerting: snapshot.settings.alerting,
            alert_types: snapshot.settings.alert_types,
            alerting_args: snapshot.settings.alerting_args,
            cache: SpendCache {
                cache: snapshot.cache,
            },
            sender: SpendSender { runtime },
        };
        let call = CallInfo {
            spend: Decimal::ONE,
            max_budget: Some(Decimal::ZERO),
            soft_budget: None,
            token: Some(alert.token.expose_secret().to_owned()),
            customer_id: None,
            user_id: alert.user_id.clone(),
            team_id: alert.team_id.clone(),
            team_alias: None,
            organization_id: None,
            user_email: None,
            key_alias: alert.key_alias.clone(),
            projected_exceeded_date: None,
            projected_spend: None,
            event_group: EntityType::Key,
            alert_emails: None,
            max_budget_alert_emails: None,
        };
        budgets
            .budget_alerts(BudgetAlertKind::UserBudget, &call)
            .await
            .map_err(service_error)
    }

    async fn send_alert(
        &self,
        message: &str,
        level: AlertLevel,
        alert_type: AlertType,
    ) -> Result<(), ServiceTestError> {
        let empty = IndexMap::new();
        self.reports
            .logging
            .slack_alerting()
            .send_alert(Alert {
                message,
                level,
                alert_type,
                alerting_metadata: &empty,
                user_info: None,
                request_model: None,
                api_base: None,
                kwargs: &empty,
            })
            .await
            .map_err(service_error)
    }

    async fn send_test_email(&self, event: &WebhookEvent) -> Result<bool, ServiceTestError> {
        self.reports
            .logging
            .slack_alerting()
            .send_key_invitation_email(event)
            .await
            .map_err(service_error)
    }

    async fn post_teams(
        &self,
        url: &SecretString,
        text: &str,
    ) -> Result<TeamsDelivery, ServiceTestError> {
        let endpoint = Url::parse(url.expose_secret()).map_err(service_error)?;
        let headers = HeaderMap::from_iter([(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        )]);
        let request = PostRequest {
            url: endpoint,
            headers,
            body: serde_json::to_vec(&build_ms_teams_payload(text)).map_err(service_error)?,
            deadline: DELIVERY_DEADLINE,
        };
        let snapshot = self.reports.logging.slack_alerting().snapshot();
        let result = snapshot
            .delivery
            .delivery
            .post(request)
            .await
            .map_err(service_error)?;
        Ok(TeamsDelivery {
            status_code: result.status,
            body: String::from_utf8(result.body).map_err(service_error)?,
        })
    }

    fn webhook_alert_types(&self) -> Option<Vec<AlertType>> {
        self.reports
            .logging
            .slack_alerting()
            .snapshot()
            .settings
            .alert_to_webhook_url
            .map(|urls| urls.into_keys().collect())
    }

    fn active_alert_types(&self) -> Option<Vec<AlertType>> {
        Some(self.reports.logging.alert_types())
    }

    fn ms_teams_webhook_url(&self) -> Option<SecretString> {
        self.reports
            .logging
            .slack_alerting()
            .snapshot()
            .delivery
            .environment
            .lookup(MS_TEAMS_WEBHOOK_URL_ENV)
            .filter(|url| !url.is_empty())
            .map(SecretString::from)
    }

    fn has_database(&self) -> bool {
        self.reports
            .db
            .as_ref()
            .is_some_and(|database| database.pool.is_some())
    }

    fn send_monthly_spend_report(&self) {
        let target = Arc::clone(&self.reports);
        self.spawn_report(async move { target.monthly_spend_report().await });
    }

    fn send_weekly_spend_report(&self) {
        let target = Arc::clone(&self.reports);
        self.spawn_report(async move { target.weekly_spend_report(DEFAULT_TIME_RANGE).await });
    }
}
