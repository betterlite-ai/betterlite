use super::auth::RequestState;
use crate::state::auth_errors::AuthFailureHook;
use async_trait::async_trait;
use betterlite_auth::auth_errors::conversion::{AuthFailure, as_proxy_exception};
use betterlite_auth::auth_errors::ports::{FailureHookCall, HookError};
use betterlite_logging::otel::emitter::error_stamping::error_attributes;
use betterlite_logging::otel::model::payloads::error::SpanError;
use betterlite_logging::otel::v2_callback::phase::PhaseSpan;
use betterlite_logging::otel::vocabulary::constants::attribute_keys::exception_event;
use opentelemetry::trace::{Status, TraceContextExt as _};
use opentelemetry::{Context, KeyValue};
use std::sync::Arc;

const MESSAGE: &str = "request rejected";

pub(super) struct Failures {
    pub(super) previous: Arc<dyn AuthFailureHook>,
}

pub(super) struct Rejection {
    original: &'static str,
    phase: Option<Arc<PhaseSpan>>,
}

#[async_trait]
impl AuthFailureHook for Failures {
    async fn transform(&self, call: FailureHookCall<'_>) -> Result<Option<AuthFailure>, HookError> {
        let raised = call.original;
        let original = match raised {
            AuthFailure::BudgetExceeded { .. } => "BudgetExceededError",
            AuthFailure::Http { .. } | AuthFailure::ModelAccessDenied { .. } => "HTTPException",
            AuthFailure::Proxy { .. } => "ProxyException",
            AuthFailure::Database(_) => "DatabaseError",
            AuthFailure::Other { .. } => "Exception",
        };
        let outcome = self.previous.transform(call).await;
        let active = RequestState::current();
        let phase = active
            .as_ref()
            .and_then(|state| state.phase.get()?.upgrade());
        let failure = Rejection { original, phase };
        if let Some(state) = active {
            // A deferred body error can still replace the transformed rejection.
            let _saved = state.rejection.set(failure);
        } else {
            let selected = match &outcome {
                Ok(Some(changed)) => changed,
                Ok(None) | Err(_) => raised,
            };
            let converted = as_proxy_exception(selected);
            let code = converted.exception().code.parse().unwrap_or(500);
            failure.record(&Context::current(), code);
        }
        outcome
    }
}

impl Rejection {
    pub(super) fn record(&self, live: &Context, status: u16) {
        let error = SpanError {
            error_type: Some("ProxyException".to_owned()),
            message: Some(MESSAGE.to_owned()),
            code: Some(status.to_string()),
            stack_trace: None,
            llm_provider: None,
        };
        if let Some(phase) = &self.phase {
            phase.record_error(&error);
        }
        // The SDK appends duplicate keys, so write the final attributes once and preserve the original event.
        let span = live.span();
        let attributes = error_attributes(&error).into_iter();
        span.set_attributes(attributes.map(|(key, value)| KeyValue::new(key, value)));
        span.set_status(Status::error(MESSAGE));
        let kind = KeyValue::new(exception_event::TYPE, self.original);
        let message = KeyValue::new(exception_event::MESSAGE, MESSAGE);
        span.add_event(exception_event::NAME, vec![kind, message]);
    }
}
