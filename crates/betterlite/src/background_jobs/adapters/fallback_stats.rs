use std::sync::Arc;

use async_trait::async_trait;
use betterlite_logging::alert_dispatch::Alert;
use betterlite_logging::prometheus_query::PrometheusQuery;
use betterlite_logging::prometheus_query::clock::SystemClock;
use betterlite_logging::prometheus_query::fallback_metric::fallback_from_prometheus;
use betterlite_logging::prometheus_query::http_transport::HttpPrometheusTransport;
use betterlite_server::proxy_logging::state::ProxyLogging;

use super::super::bodies::error::JobBodyError;
use super::super::bodies::ports::{FallbackMetricPort, ModelAlertPort};

pub struct PrometheusFallbackMetric {
    pub query: PrometheusQuery<HttpPrometheusTransport, SystemClock>,
}

#[async_trait]
impl FallbackMetricPort for PrometheusFallbackMetric {
    async fn fallback_metric(&self) -> Result<String, JobBodyError> {
        fallback_from_prometheus(&self.query)
            .await
            .map_err(|error| JobBodyError::Message {
                message: error.to_string(),
            })
    }
}

pub struct ProxyAlertSender {
    pub logging: Arc<ProxyLogging>,
}

#[async_trait]
impl ModelAlertPort for ProxyAlertSender {
    async fn send_alert(&self, alert: Alert<'_>) -> Result<(), JobBodyError> {
        self.logging
            .slack_alerting()
            .send_alert(alert)
            .await
            .map_err(|error| JobBodyError::Message {
                message: error.to_string(),
            })
    }
}

mod tests;
