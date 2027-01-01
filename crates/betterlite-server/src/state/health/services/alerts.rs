use std::sync::Arc;

use crate::alerting::budget_alerts::BudgetAlerts;
use crate::alerting::spend_report_jobs::SpendJobTarget as _;
use crate::alerting::spend_reports::DEFAULT_TIME_RANGE;
use crate::app::callbacks::alerting::jobs::SpendReportTarget;
use crate::app::callbacks::alerting::spend::{SpendCache, SpendSender};
use crate::failure_hook::ports::{BudgetAlertKind, CallInfo, EntityType};
use crate::health_services::alert_tests::{AlertActions, TeamsDelivery, UserBudgetAlert};
use crate::health_services::service_probes::ServiceTestError;
use crate::proxy_logging::state::ProxyLogging;
use async_trait::async_trait;
use axum::http::{HeaderMap, HeaderValue, header};
use betterlite_config::sections::alert_settings::types::AlertType;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_logging::alert_dispatch::{Alert, AlertLevel};
use betterlite_logging::alert_teams::{MS_TEAMS_WEBHOOK_URL_ENV, build_ms_teams_payload};
use betterlite_logging::budget_email::event::WebhookEvent;
use betterlite_logging::http_analytics_loggers::delivery::{
    DELIVERY_DEADLINE, Delivery as _, PostRequest,
};
use indexmap::IndexMap;
use rust_decimal::Decimal;
use secrecy::{ExposeSecret as _, SecretString};
use tokio_util::task::TaskTracker;
use url::Url;

use super::service_error;

pub(super) struct Alerts {
    pub(super) shared: Arc<ProxyLogging>,
    pub(super) database: Option<Arc<PostgresStore>>,
    pub(super) tasks: TaskTracker,
}

#[async_trait]
impl AlertActions for Alerts {
    async fn send_user_budget_test(&self, alert: &UserBudgetAlert) -> Result<(), ServiceTestError> {
        let runtime = self.shared.slack_alerting();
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
            token: Some(alert.token.expose_secret().to_owned()),
            user_id: alert.user_id.clone(),
            key_alias: alert.key_alias.clone(),
            team_id: alert.team_id.clone(),
            event_group: EntityType::Key,
            ..CallInfo::default()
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
        let metadata = IndexMap::new();
        let kwargs = IndexMap::new();
        self.shared
            .slack_alerting()
            .send_alert(Alert {
                message,
                level,
                alert_type,
                alerting_metadata: &metadata,
                user_info: None,
                request_model: None,
                api_base: None,
                kwargs: &kwargs,
            })
            .await
            .map_err(service_error)
    }

    async fn send_test_email(&self, event: &WebhookEvent) -> Result<bool, ServiceTestError> {
        self.shared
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
        let mut headers = HeaderMap::new();
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        let request = PostRequest {
            url: endpoint,
            headers,
            body: serde_json::to_vec(&build_ms_teams_payload(text)).map_err(service_error)?,
            deadline: DELIVERY_DEADLINE,
        };
        let snapshot = self.shared.slack_alerting().snapshot();
        let result = snapshot
            .delivery
            .delivery
            .post(request)
            .await
            .map_err(service_error)?;
        Ok(TeamsDelivery {
            status_code: result.status,
            body: String::from_utf8_lossy(&result.body).into_owned(),
        })
    }

    fn webhook_alert_types(&self) -> Option<Vec<AlertType>> {
        self.shared
            .slack_alerting()
            .snapshot()
            .settings
            .alert_to_webhook_url
            .map(|urls| urls.into_keys().collect())
    }

    fn active_alert_types(&self) -> Option<Vec<AlertType>> {
        Some(self.shared.alert_types())
    }

    fn ms_teams_webhook_url(&self) -> Option<SecretString> {
        self.shared
            .slack_alerting()
            .snapshot()
            .delivery
            .environment
            .lookup(MS_TEAMS_WEBHOOK_URL_ENV)
            .filter(|url| !url.is_empty())
            .map(SecretString::from)
    }

    fn has_database(&self) -> bool {
        self.database
            .as_ref()
            .is_some_and(|database| database.pool.is_some())
    }

    fn send_monthly_spend_report(&self) {
        let target = SpendReportTarget {
            logging: Arc::clone(&self.shared),
            db: self.database.as_ref().map(Arc::clone),
        };
        drop(
            self.tasks
                .spawn(async move { target.monthly_spend_report().await }),
        );
    }

    fn send_weekly_spend_report(&self) {
        let target = SpendReportTarget {
            logging: Arc::clone(&self.shared),
            db: self.database.as_ref().map(Arc::clone),
        };
        drop(
            self.tasks
                .spawn(async move { target.weekly_spend_report(DEFAULT_TIME_RANGE).await }),
        );
    }
}
