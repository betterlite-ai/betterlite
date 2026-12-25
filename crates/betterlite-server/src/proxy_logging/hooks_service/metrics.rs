use std::sync::Weak;

use betterlite_logging::prometheus_latency::guardrail_series::GuardrailObservation;

use crate::guardrails::hook_execution::metrics::{GuardrailMetrics, PrometheusGuardrails};
use crate::proxy_logging::state::listed_callbacks;
use crate::state::ServerState;

// the class name litellm.callbacks lists the Prometheus logger under
const PROMETHEUS_LOGGER: &str = "PrometheusLogger";

// LiteLLM's _emit_guardrail_metrics walks litellm.callbacks on every emission, since a config update can add or drop prometheus
pub struct LiveGuardrailMetrics {
    pub state: Weak<ServerState>,
}

impl GuardrailMetrics for LiveGuardrailMetrics {
    fn record(&self, observation: &GuardrailObservation<'_>) {
        let Some(state) = self.state.upgrade() else {
            return;
        };
        let listed = listed_callbacks(&state.shared.proxy_logging);
        if !listed
            .iter()
            .any(|callback| callback.class_name() == PROMETHEUS_LOGGER)
        {
            return;
        }
        let Some(hooks) = state.callback_loggers.prometheus() else {
            return;
        };
        let collectors = hooks.collectors();
        let series = PrometheusGuardrails {
            latency: collectors.litellm_guardrail_latency_metric.clone(), // ast-grep-ignore: no-long-names
            requests: collectors.litellm_guardrail_requests_total.clone(), // ast-grep-ignore: no-long-names
            errors: collectors.litellm_guardrail_errors_total.clone(),
        };
        series.record(observation);
    }
}
