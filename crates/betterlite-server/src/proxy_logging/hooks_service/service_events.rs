use std::sync::Arc;

use async_trait::async_trait;
use betterlite_logging::logging_service_events::pipeline::ServicePipeline;
use betterlite_logging::logging_service_events::types::{
    ServiceEvent, ServiceLoggerPayload, ServiceType,
};
use chrono::{DateTime, Utc};

use crate::guardrails::pre_call_hook::walk::ports::{PreCallServiceEvent, PreCallServiceLogging};

// LiteLLM's ServiceLogging.async_service_success_hook for PROXY_PRE_CALL, over the server's one service pipeline
pub struct ServiceLogPreCall {
    pub pipeline: Arc<ServicePipeline>,
}

#[async_trait]
impl PreCallServiceLogging for ServiceLogPreCall {
    // the service hook takes no call id, so the event records none, as the pod lock events do
    async fn async_service_success_hook(&self, event: PreCallServiceEvent<'_>) {
        self.pipeline.record(ServiceEvent {
            call_id: String::new(),
            payload: ServiceLoggerPayload {
                is_error: false,
                error: None,
                service: ServiceType::ProxyPreCall,
                duration: event.duration.as_secs_f64(),
                call_type: event.class_name.to_owned(),
                caller: None,
                event_metadata: None,
            },
            start_time: DateTime::<Utc>::from(event.start_time).fixed_offset(),
            end_time: DateTime::<Utc>::from(event.end_time).fixed_offset(),
        });
    }
}
