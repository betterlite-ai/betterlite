use std::sync::Arc;

use betterlite_router::router_observations::RouterObservations;
use betterlite_router::router_observations::counter::CounterSink;
use betterlite_router::router_observations::track::track_deployment_metrics;
use betterlite_sdk::router_completion::ports::RouterMetrics;
use betterlite_sdk::router_completion::types::{Deployment, RouterService};
use chrono::{DateTime, FixedOffset};

use super::errors::{current, text};
use crate::router_source::RouterSource;

// B397's router metric hooks: the deployment usage counter is the only sink a betterlite router has.
pub struct MetricsAdapter {
    source: Arc<dyn RouterSource>,
    counters: Arc<dyn CounterSink>,
}

impl MetricsAdapter {
    #[must_use]
    pub fn new(source: Arc<dyn RouterSource>, counters: Arc<dyn CounterSink>) -> Self {
        Self { source, counters }
    }
}

impl RouterMetrics for MetricsAdapter {
    fn service_success(
        &self,
        _service: RouterService,
        _start: DateTime<FixedOffset>,
        _end: DateTime<FixedOffset>,
    ) {
        let _router = self.source.current();
    }

    fn track_deployment(&self, deployment: &Deployment) {
        if current(self.source.as_ref()).is_err() {
            return;
        }
        let observations = RouterObservations {
            counters: self.counters.as_ref(),
        };
        track_deployment_metrics(&observations, text(&deployment.model_info, "id"), false);
    }
}
