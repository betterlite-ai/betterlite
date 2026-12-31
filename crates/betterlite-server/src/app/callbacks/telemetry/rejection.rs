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
use opentelemetry::{
    Context, KeyValue,
    trace::{Status, TraceContextExt as _},
};
use std::sync::{Arc, Weak};

pub(super) struct Failures {
    pub(super) previous: Arc<dyn AuthFailureHook>,
    pub(super) runtime: Arc<LoggerRuntime>,
}

pub(super) struct Rejection {
    runtime: Arc<LoggerRuntime>,
    class: &'static str,
    code: u16,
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
        let code = rejected.exception().code.parse().unwrap_or(500);
        let failure = Rejection {
            runtime: Arc::clone(&self.runtime),
            class,
            code,
        };
        if let Some(state) = RequestState::current() {
            if let Some(phase) = state.phase.get().and_then(Weak::upgrade) {
                phase.record_error(&failure.error(code));
            }
            // A deferred body error can still replace the authentication rejection.
            let _saved = state.rejection.set(failure);
        } else {
            failure.record(&Context::current(), code);
        }
        self.previous.transform(call).await
    }
}

impl Rejection {
    fn error(&self, status: u16) -> SpanError {
        let class = if status == self.code {
            self.class
        } else {
            "ProxyException"
        };
        SpanError {
            error_type: Some(class.to_owned()),
            message: Some("request rejected".to_owned()),
            code: Some(status.to_string()),
            stack_trace: None,
            llm_provider: None,
        }
    }

    pub(super) fn record(&self, live: &Context, status: u16) {
        let error = self.error(status);
        let class = error.error_type.clone().unwrap_or_default();
        let span = live.span();
        if let Some(callback) = self.runtime.registered.registered_v2_logger() {
            let root = callback.roots.get(span.span_context().span_id());
            let facts = failure_facts(&class, "request rejected".to_owned(), Some(status));
            proxy::record_error_on_span(&callback, root.as_ref(), Some(&facts), status);
        } else {
            span.set_attributes(
                error_attributes(&error)
                    .into_iter()
                    .map(|(key, value)| KeyValue::new(key, value)),
            );
            span.set_status(Status::error("request rejected"));
            span.add_event(
                "exception",
                vec![
                    KeyValue::new("exception.type", class),
                    KeyValue::new("exception.message", "request rejected"),
                ],
            );
        }
    }
}
