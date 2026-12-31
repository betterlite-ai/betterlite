use super::auth::RequestState;
use crate::state::auth_errors::AuthFailureHook;
use async_trait::async_trait;
use betterlite_auth::auth_errors::conversion::{AuthFailure, as_proxy_exception};
use betterlite_auth::auth_errors::ports::{FailureHookCall, HookError};
use betterlite_logging::logging_metadata::exception::failure_facts;
use betterlite_logging::otel::emitter::error_stamping::error_attributes;
use betterlite_logging::otel::logger_runtime::LoggerRuntime;
use betterlite_logging::otel::model::payloads::error::SpanError;
use betterlite_logging::otel::v2_callback::proxy;
use opentelemetry::trace::{Status, TraceContextExt as _};
use opentelemetry::{Context, KeyValue};
use std::sync::{Arc, Weak};

pub(super) struct Failures {
    pub(super) previous: Arc<dyn AuthFailureHook>,
    pub(super) runtime: Arc<LoggerRuntime>,
}

pub(super) struct Rejection {
    runtime: Arc<LoggerRuntime>,
    error: SpanError,
}

#[async_trait]
impl AuthFailureHook for Failures {
    async fn transform(&self, call: FailureHookCall<'_>) -> Result<Option<AuthFailure>, HookError> {
        let class = match call.original {
            AuthFailure::BudgetExceeded { .. } => "BudgetExceededError",
            AuthFailure::Http { .. } | AuthFailure::ModelAccessDenied { .. } => "HTTPException",
            AuthFailure::Proxy { .. } => "ProxyException",
            AuthFailure::Database(_) => "DatabaseError",
            AuthFailure::Other { .. } => "Exception",
        };
        let rejected = as_proxy_exception(call.original);
        let code = &rejected.exception().code;
        let failure = Rejection {
            runtime: Arc::clone(&self.runtime),
            error: SpanError {
                error_type: Some(class.to_owned()),
                message: Some("request rejected".to_owned()),
                code: Some(code.clone()),
                stack_trace: None,
                llm_provider: None,
            },
        };
        if let Some(state) = RequestState::current() {
            if let Some(phase) = state.phase.get().and_then(Weak::upgrade) {
                phase.record_error(&failure.error);
            }
            // A deferred body error can still replace the authentication rejection.
            let _saved = state.rejection.set(failure);
        } else {
            failure.record(&Context::current(), code.parse().unwrap_or(500));
        }
        self.previous.transform(call).await
    }
}

impl Rejection {
    pub(super) fn record(&self, live: &Context, status: u16) {
        let mut error = self.error.clone();
        let code = status.to_string();
        if error.code.as_ref() != Some(&code) {
            error.error_type = Some("ProxyException".to_owned());
            error.code = Some(code);
        }
        let class = error.error_type.as_deref().unwrap_or("Exception");
        let span = live.span();
        if let Some(callback) = self.runtime.registered.registered_v2_logger() {
            let root = callback.roots.get(span.span_context().span_id());
            let facts = failure_facts(class, "request rejected".to_owned(), Some(status));
            proxy::record_error_on_span(&callback, root.as_ref(), Some(&facts), status);
        } else {
            let attributes = error_attributes(&error).into_iter();
            span.set_attributes(attributes.map(|(key, value)| KeyValue::new(key, value)));
            span.set_status(Status::error("request rejected"));
            span.add_event(
                "exception",
                vec![
                    KeyValue::new("exception.type", class.to_owned()),
                    KeyValue::new("exception.message", "request rejected"),
                ],
            );
        }
    }
}
