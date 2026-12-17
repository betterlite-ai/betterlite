pub mod metrics;

use std::sync::Arc;

use betterlite_config::sections::alert_settings::types::AlertType;
use betterlite_error::error::ErrorClass;
use betterlite_logging::outage_alerts::OutageDetector;
use betterlite_logging::outage_alerts::entry::FailureKind;
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

use self::metrics::{DailyMetricsCache, LoggedEvent};
use super::outage::router::RouterOutagePorts;
use super::outage::{OutageAlertSender, OutageCache, SystemOutageClock};
use crate::alerting::deployment_reports::deployment_metrics::{
    DeploymentMetrics, update_daily_reports,
};
use crate::alerting::deployment_reports::deployment_success_logging::{
    SuccessEvent, log_success_event,
};
use crate::model_deprecation::clock::{SystemClock, UtcClock as _};
use crate::proxy_logging::state::ProxyLogging;
use crate::router_views::RouterViews;

// async_log_success_event's kwargs and response: litellm_params, the call's times, and a ModelResponse's completion tokens
pub struct SuccessfulCall<'call> {
    pub litellm_params: &'call JsonObject,
    pub start_time: f64,
    pub end_time: f64,
    pub completion_tokens: Option<i64>,
}

// async_log_failure_event's kwargs: litellm_params and kwargs["exception"], none when the call raised no LiteLLM exception
pub struct FailedCall<'call> {
    pub litellm_params: &'call JsonObject,
    pub exception: Option<&'call ErrorClass>,
}

// SlackAlerting as a logger: the alert types, args and router are read on every event, so a config update applies to the next call
pub struct SlackAlertingEvents {
    pub logging: Arc<ProxyLogging>,
    pub routers: Arc<RouterViews>,
    pub catalog: Arc<ModelCatalog>,
}

impl SlackAlertingEvents {
    pub async fn async_log_success_event(&self, call: &SuccessfulCall<'_>) {
        let deployment_id = deployment_id(call.litellm_params);
        let cache = DailyMetricsCache {
            cache: self.logging.internal_usage_cache(),
            event: LoggedEvent::Success,
        };
        let event = SuccessEvent {
            deployment_id: &deployment_id,
            start_time: call.start_time,
            end_time: call.end_time,
            completion_tokens: call.completion_tokens,
        };
        log_success_event(&cache, &SystemClock, &self.logging.alert_types(), &event).await;
    }

    pub async fn async_log_failure_event(&self, call: &FailedCall<'_>) {
        let deployment_id = deployment_id(call.litellm_params);
        let alert_types = self.logging.alert_types();
        if alert_types.contains(&AlertType::DailyReports) {
            let cache = DailyMetricsCache {
                cache: self.logging.internal_usage_cache(),
                event: LoggedEvent::Failure,
            };
            let metrics = DeploymentMetrics {
                id: &deployment_id,
                failed_request: true,
                latency_per_output_token: None,
                updated_at: SystemClock.now(),
            };
            update_daily_reports(&cache, metrics).await;
        }
        let router = RouterOutagePorts {
            view: self.routers.current(),
            catalog: Arc::clone(&self.catalog),
        };
        let args = self.logging.alerting_args();
        let detector = OutageDetector {
            store: &OutageCache {
                cache: self.logging.internal_usage_cache(),
            },
            deployments: router.view.is_some().then_some(&router),
            providers: &router,
            api_base: &router,
            sender: &OutageAlertSender {
                runtime: self.logging.slack_alerting(),
            },
            clock: &SystemOutageClock,
            args: &args,
        };
        detector
            .on_failure(&alert_types, failure_kind(call.exception), &deployment_id)
            .await;
    }
}

// model_info.get("id", "") inside litellm_params, "" when either level is missing or null
fn deployment_id(litellm_params: &JsonObject) -> String {
    let Some(Json::Object(model_info)) = litellm_params.get("model_info") else {
        return String::new();
    };
    match model_info.get("id") {
        Some(Json::Text(id)) => id.clone(),
        Some(Json::Number(id)) => id.to_string(),
        Some(Json::Null | Json::Bool(_) | Json::List(_) | Json::Object(_)) | None => String::new(),
    }
}

// isinstance(exception, openai.APIError): every LiteLLM exception derives from it but the three built on Exception
fn failure_kind(exception: Option<&ErrorClass>) -> FailureKind {
    let Some(class) = exception else {
        return FailureKind::Other;
    };
    match class {
        ErrorClass::BudgetExceeded(_)
        | ErrorClass::GuardrailRaised(_)
        | ErrorClass::Unclassified(_) => FailureKind::Other,
        ErrorClass::Authentication(_)
        | ErrorClass::NotFound(_)
        | ErrorClass::PermissionDenied(_)
        | ErrorClass::BadRequest(_)
        | ErrorClass::UnprocessableEntity(_)
        | ErrorClass::Timeout(_)
        | ErrorClass::RateLimit(_)
        | ErrorClass::ContextWindowExceeded(_)
        | ErrorClass::ContentPolicyViolation(_)
        | ErrorClass::ServiceUnavailable(_)
        | ErrorClass::BadGateway(_)
        | ErrorClass::InternalServer(_)
        | ErrorClass::Api(_)
        | ErrorClass::ApiConnection(_)
        | ErrorClass::ApiResponseValidation(_)
        | ErrorClass::JsonSchemaValidation(_)
        | ErrorClass::UnsupportedParams(_)
        | ErrorClass::MidStreamFallback(_) => FailureKind::ApiError {
            status_code: Some(i64::from(class.metadata().status_code)),
        },
    }
}
