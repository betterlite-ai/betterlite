use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::sections::alert_settings::types::AlertType;
use betterlite_config::sections::alert_settings::webhooks::WebhookUrl;
use betterlite_logging::alert_dispatch::{Alert, AlertLevel};
use betterlite_logging::budget_email::event::WebhookEvent;
use betterlite_logging::exporter_options::health::{HealthState, IntegrationHealthStatus};
use chrono::{DateTime, FixedOffset, Utc};
use indexmap::IndexMap;
use secrecy::SecretString;

use crate::failure_hook::ports::Clock;
use crate::health_readiness::callback_listing::CallbackEntry;
use crate::health_services::alert_tests::{AlertActions, TeamsDelivery, UserBudgetAlert};
use crate::health_services::mock_requests::{MockRequest, MockRequests};
use crate::health_services::service_probes::{
    CallbackSource, IntegrationChecks, PointFiveSetupError, ServiceTestError,
};
use crate::health_services::service_routes::{HealthServicesState, health_services_routes};
use crate::state::shared::Shared;

pub(super) fn router(config: &betterlite_config::types::Config, shared: &Shared) -> axum::Router {
    let callbacks: Arc<dyn CallbackSource> = Arc::new(Callbacks {
        names: config.sections.callback_settings.success_callback.clone(),
    });
    let state = HealthServicesState {
        mock: Arc::new(MockCompletion),
        checks: Arc::new(Checks),
        alerts: Arc::new(Alerts {
            shared: Arc::clone(&shared.proxy_logging),
            database: shared.db.clone(),
        }),
        callbacks,
        clock: Arc::new(UtcClock),
        settings: config.sections.health_services.clone(),
        alerting: config.sections.alert_settings.alerting.clone(),
    };
    health_services_routes(state)
}

struct MockCompletion;

#[async_trait]
impl MockRequests for MockCompletion {
    async fn send_mock_request(&self, _request: &MockRequest) -> Result<(), ServiceTestError> {
        Ok(())
    }
}

struct Checks;

#[async_trait]
impl IntegrationChecks for Checks {
    async fn datadog(&self) -> Result<IntegrationHealthStatus, ServiceTestError> {
        Ok(unavailable("Datadog"))
    }

    async fn datadog_metrics(&self) -> Result<IntegrationHealthStatus, ServiceTestError> {
        Ok(unavailable("Datadog Metrics"))
    }

    async fn arize(&self) -> Result<IntegrationHealthStatus, ServiceTestError> {
        Ok(unavailable("Arize"))
    }

    async fn galileo(&self) -> Result<IntegrationHealthStatus, ServiceTestError> {
        Ok(unavailable("Galileo"))
    }

    async fn newrelic(&self) -> Result<IntegrationHealthStatus, ServiceTestError> {
        Ok(unavailable("New Relic"))
    }

    async fn sqs(&self) -> Result<IntegrationHealthStatus, ServiceTestError> {
        Ok(unavailable("SQS"))
    }

    async fn pointfive(&self) -> Result<IntegrationHealthStatus, PointFiveSetupError> {
        Err(PointFiveSetupError {
            message: "PointFive is not configured".to_owned(),
        })
    }

    async fn langfuse_auth_check(&self) -> Result<Option<String>, ServiceTestError> {
        Ok(None)
    }
}

fn unavailable(service: &str) -> IntegrationHealthStatus {
    IntegrationHealthStatus {
        status: HealthState::Unhealthy,
        error_message: Some(format!("{service} health adapter is unavailable")),
    }
}

struct Callbacks {
    names: Vec<String>,
}

impl CallbackSource for Callbacks {
    fn success_callback_entries(
        &self,
    ) -> Vec<crate::health_readiness::callback_listing::CallbackEntry> {
        self.names
            .iter()
            .cloned()
            .map(CallbackEntry::Plain)
            .collect()
    }
}

struct Alerts {
    shared: Arc<crate::proxy_logging::state::ProxyLogging>,
    database: Option<Arc<betterlite_db::postgres_store::session::PostgresStore>>,
}

#[async_trait]
impl AlertActions for Alerts {
    async fn send_user_budget_test(
        &self,
        _alert: &UserBudgetAlert,
    ) -> Result<(), ServiceTestError> {
        Ok(())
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
            .map_err(|error| ServiceTestError {
                message: error.to_string(),
            })
    }

    async fn send_test_email(&self, event: &WebhookEvent) -> Result<bool, ServiceTestError> {
        self.shared
            .slack_alerting()
            .send_key_invitation_email(event)
            .await
            .map_err(|error| ServiceTestError {
                message: error.to_string(),
            })
    }

    async fn post_teams(
        &self,
        _url: &SecretString,
        _text: &str,
    ) -> Result<TeamsDelivery, ServiceTestError> {
        Ok(TeamsDelivery {
            status_code: 200,
            body: String::new(),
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
        match self
            .shared
            .slack_alerting()
            .snapshot()
            .settings
            .default_webhook_url
        {
            Some(WebhookUrl::Single(url)) => Some(url),
            Some(WebhookUrl::Multiple(_)) | None => None,
        }
    }

    fn has_database(&self) -> bool {
        self.database
            .as_ref()
            .is_some_and(|database| database.pool.is_some())
    }

    fn send_monthly_spend_report(&self) {
        tracing::debug!("the health service requested a monthly spend report");
    }

    fn send_weekly_spend_report(&self) {
        tracing::debug!("the health service requested a weekly spend report");
    }
}

struct UtcClock;

impl Clock for UtcClock {
    fn now(&self) -> DateTime<FixedOffset> {
        Utc::now().fixed_offset()
    }
}
