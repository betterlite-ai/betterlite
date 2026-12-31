use super::auth::RequestState;
use crate::state::auth_errors::AuthFailureHook;
use async_trait::async_trait;
use betterlite_auth::auth_errors::conversion::{AuthFailure, as_proxy_exception};
use betterlite_auth::auth_errors::ports::{FailureHookCall, HookError};
use betterlite_logging::logging_metadata::exception::{ExceptionFacts, failure_facts};
use betterlite_logging::otel::emitter::error_stamping::{
    ErrorStamp, error_attributes, stamp_error,
};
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
        let status = rejected.exception().code.parse::<u16>().ok();
        let mut failure = failure_facts(class, "request rejected".to_owned(), status);
        failure.code = status.map(|code| code.to_string());
        let error = SpanError {
            error_type: Some(class.to_owned()),
            message: failure.message.clone(),
            code: failure.code.clone(),
            stack_trace: None,
            llm_provider: None,
        };
        self.record(&failure, &error, class);
        self.previous.transform(call).await
    }
}
impl Failures {
    fn record(&self, failure: &ExceptionFacts, error: &SpanError, class: &'static str) {
        let current = Context::current();
        let state = current.get::<Arc<RequestState>>();
        if let Some(phase) = state
            .and_then(|active| active.phase.get())
            .and_then(Weak::upgrade)
        {
            phase.record_error(error);
        }
        if let Some(callback) = self.runtime.registered.registered_v2_logger() {
            let trace = self.runtime.trace.trace_context();
            proxy::async_post_call_failure_hook(&callback, Some(failure), None, None, &trace);
        } else if let Some(root) = state.and_then(|active| active.legacy.get()) {
            let _stamped = stamp_error(&mut *root.lock(), error, ErrorStamp::FULL);
        } else {
            let span = state.map_or(&current, |active| &active.server).span();
            span.set_attributes(
                error_attributes(error)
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
