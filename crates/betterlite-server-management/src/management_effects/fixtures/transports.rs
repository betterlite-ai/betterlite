use async_trait::async_trait;
use betterlite_config::sections::alert_settings::types::AlertType;
use betterlite_logging::logging_metadata::exception::ExceptionFacts;
use betterlite_logging::otel::legacy_policy::span_time::SpanTime;
use betterlite_logging::otel::service::management::ManagementPayload;
use betterlite_logging::otel::v2_callback::live_span::LiveSpan;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use opentelemetry::trace::SpanContext;

use crate::management_payload::alerts::ManagementAlertTransport;
use crate::management_payload::otel_span::ManagementSpanTransport;
use crate::model_alerts::key_event::VirtualKeyEvent;

use super::journal::{Effect, Journal};

#[derive(Debug, thiserror::Error)]
pub enum FakeTransportError {
    #[error("the fake transport failed")]
    Failed,
    #[error(transparent)]
    Response(#[from] serde_json::Error),
}

#[derive(Clone, Debug)]
pub struct SentManagementAlert {
    pub created_by_user_id: String,
    pub created_by_user_role: String,
    pub created_by_key_alias: Option<String>,
    pub alert_type: AlertType,
    pub request_kwargs: JsonObject,
}

#[derive(Clone)]
pub struct RecordingAlertTransport {
    pub events: Journal<Effect>,
    pub sent: Journal<SentManagementAlert>,
    pub fails: bool,
}

#[async_trait]
impl ManagementAlertTransport for RecordingAlertTransport {
    type Error = FakeTransportError;

    async fn send_management_event_alert(
        &self,
        key_event: &VirtualKeyEvent,
        alert_type: AlertType,
        _event_name: &str,
    ) -> Result<(), Self::Error> {
        if self.fails {
            return Err(FakeTransportError::Failed);
        }
        self.events.record(Effect::Alert);
        self.sent.record(SentManagementAlert {
            created_by_user_id: key_event.created_by_user_id.clone(),
            created_by_user_role: key_event.created_by_user_role.clone(),
            created_by_key_alias: key_event.created_by_key_alias.clone(),
            alert_type,
            request_kwargs: key_event.request_kwargs.clone(),
        });
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpanHook {
    Success,
    Failure,
}

#[derive(Clone)]
pub struct SentManagementSpan {
    pub hook: SpanHook,
    pub route: String,
    pub response: Option<Json>,
    pub exception: Option<ExceptionFacts>,
    pub start_time: SpanTime,
    pub end_time: SpanTime,
    pub parent: Option<SpanContext>,
}

#[derive(Clone)]
pub struct RecordingSpanTransport {
    pub events: Journal<Effect>,
    pub sent: Journal<SentManagementSpan>,
    pub fails: bool,
}

impl RecordingSpanTransport {
    fn record(
        &self,
        hook: SpanHook,
        payload: &ManagementPayload,
        parent: Option<&LiveSpan>,
    ) -> Result<(), FakeTransportError> {
        if self.fails {
            return Err(FakeTransportError::Failed);
        }
        match hook {
            SpanHook::Success => self.events.record(Effect::SuccessSpan),
            SpanHook::Failure => self.events.record(Effect::FailureSpan),
        }
        self.sent.record(SentManagementSpan {
            hook,
            route: payload.route.clone(),
            response: response_json(payload)?,
            exception: payload.exception.clone(),
            start_time: payload.start_time,
            end_time: payload.end_time,
            parent: parent.map(|span| span.context.clone()),
        });
        Ok(())
    }
}

#[async_trait]
impl ManagementSpanTransport for RecordingSpanTransport {
    type Error = FakeTransportError;

    async fn success_hook(
        &self,
        payload: &ManagementPayload,
        parent_otel_span: Option<&LiveSpan>,
    ) -> Result<(), Self::Error> {
        self.record(SpanHook::Success, payload, parent_otel_span)
    }

    async fn failure_hook(
        &self,
        payload: &ManagementPayload,
        parent_otel_span: Option<&LiveSpan>,
    ) -> Result<(), Self::Error> {
        self.record(SpanHook::Failure, payload, parent_otel_span)
    }
}

// The payload carries the legacy span value type; the fixture compares betterlite's own JSON tree
fn response_json(payload: &ManagementPayload) -> Result<Option<Json>, FakeTransportError> {
    let Some(fields) = payload.response.as_ref() else {
        return Ok(None);
    };
    let tree = serde_json::to_value(fields)?;
    Ok(Some(serde_json::from_value(tree)?))
}
