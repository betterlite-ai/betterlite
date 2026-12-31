use super::{ManagementTelemetry, auth::RequestState};
use crate::state::auth_errors::AuthFailureHook;
use async_trait::async_trait;
use betterlite_auth::auth_errors::conversion::{AuthFailure, ClientFailure, as_proxy_exception};
use betterlite_auth::auth_errors::ports::{FailureHookCall, HookError};
use betterlite_auth::auth_model_patterns::denial::model_denied_client_message;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_logging::logging_metadata::exception::failure_facts;
use betterlite_logging::otel::emitter::error_stamping::error_attributes;
use betterlite_logging::otel::model::metadata::wire::payload::Auth;
use betterlite_logging::otel::model::payloads::error::SpanError;
use betterlite_logging::otel::service::post_call::{
    PostCallFailure, ProxyCallKey, async_post_call_failure_hook,
};
use betterlite_logging::otel::v2_callback::{callback::V2Callback, phase::PhaseSpan, proxy};
use betterlite_logging::otel::vocabulary::constants::attribute_keys::exception_event;
use betterlite_models::decisions::Json;
use opentelemetry::trace::{Status, TraceContextExt as _};
use opentelemetry::{Context, KeyValue};
use std::sync::Arc;

const MESSAGE: &str = "request rejected";
const MODEL_DENIED: &str = "ModelAccessDeniedHTTPException";

pub(super) enum Mode {
    Legacy(Arc<ManagementTelemetry>),
    Global(Arc<V2Callback>),
    PostCall,
}
pub(super) struct Failures {
    pub(super) previous: Arc<dyn AuthFailureHook>,
    pub(super) mode: Mode,
}
pub(super) struct Rejection {
    global: Option<Arc<V2Callback>>,
    original: &'static str,
    model_denial_status: Option<u16>,
    phase: Option<Arc<PhaseSpan>>,
}

fn original_class(call: &FailureHookCall<'_>) -> &'static str {
    match call.original {
        AuthFailure::BudgetExceeded { .. } => "BudgetExceededError",
        AuthFailure::Http { .. } => "HTTPException",
        AuthFailure::ModelAccessDenied { .. } => MODEL_DENIED,
        // Backend dispatch already projected the JWT denial to its public exception.
        AuthFailure::Proxy { exception, .. } => {
            if exception.code == "403"
                && exception.error_type == call.error_type.to_string()
                && let Some(Json::Text(model)) = call.request_data.get("model")
                && exception.message == model_denied_client_message(model)
            {
                return MODEL_DENIED;
            }
            "ProxyException"
        }
        AuthFailure::Database(_) => "DatabaseError",
        AuthFailure::Other { .. } => "Exception",
    }
}
#[async_trait]
impl AuthFailureHook for Failures {
    async fn transform(&self, call: FailureHookCall<'_>) -> Result<Option<AuthFailure>, HookError> {
        let raised = call.original;
        let original = original_class(&call);
        let active = RequestState::current();
        let global = match &self.mode {
            Mode::Legacy(logger) => {
                if let Some(state) = active {
                    logger.reject(&state, &call, original);
                }
                return self.previous.transform(call).await;
            }
            Mode::Global(logger) => Some(Arc::clone(logger)),
            Mode::PostCall => None,
        };
        let outcome = self.previous.transform(call).await;
        let changed = outcome.as_ref().ok().and_then(Option::as_ref);
        let converted = as_proxy_exception(changed.unwrap_or(raised));
        let code = converted.exception().code.parse().unwrap_or(500);
        let denied = matches!(converted, ClientFailure::ModelAccessDenied(_))
            || (changed.is_none() && original == MODEL_DENIED);
        let failure = Rejection {
            global,
            original,
            model_denial_status: denied.then_some(code),
            phase: active
                .as_ref()
                .and_then(|state| state.phase.get()?.upgrade()),
        };
        if let Some(state) = active {
            // A deferred body error can still replace the transformed rejection.
            let _saved = state.rejection.set(failure);
        } else {
            failure.record(&Context::current(), code);
        }
        outcome
    }
}
impl ManagementTelemetry {
    fn reject(&self, state: &RequestState, call: &FailureHookCall<'_>, class: &str) {
        let identity: Auth = transcode(call.identity).unwrap_or_default();
        let key = ProxyCallKey {
            parent_span: state.legacy.get(),
            team_id: identity.team_id.as_deref(),
            team_alias: identity.team_alias.as_deref(),
        };
        let facts = call.original.marker_facts();
        let status = if let AuthFailure::BudgetExceeded { status_code, .. } = call.original {
            *status_code
        } else {
            facts.status_code.or_else(|| facts.code?.parse().ok())
        };
        let failure = PostCallFailure {
            request_data: &transcode(call.request_data).unwrap_or_default(),
            exception: Some(&failure_facts(class, MESSAGE.to_owned(), status)),
            key: &key,
            traceback: None,
            info: &self.error_info,
        };
        if let Err(error) = async_post_call_failure_hook(&self.lifecycle, &failure) {
            tracing::debug!(%error, "legacy failure hook failed");
        }
    }
}
impl Rejection {
    pub(super) fn record(&self, live: &Context, status: u16) {
        let class = if self.model_denial_status == Some(status) {
            "ModelAccessDeniedProxyException"
        } else {
            "ProxyException"
        };
        let error = SpanError {
            error_type: Some(class.to_owned()),
            message: Some(MESSAGE.to_owned()),
            code: Some(status.to_string()),
            stack_trace: None,
            llm_provider: None,
        };
        if let Some(phase) = &self.phase {
            phase.record_error(&error);
        }
        let span = live.span();
        if let Some(logger) = &self.global {
            let root = logger.roots.get(span.span_context().span_id());
            let facts = failure_facts(class, MESSAGE.to_owned(), Some(status));
            return proxy::record_error_on_span(logger, root.as_ref(), Some(&facts), status);
        }
        // The SDK appends duplicate keys, so write the final attributes once and preserve the original event.
        let attributes = error_attributes(&error).into_iter();
        span.set_attributes(attributes.map(|(key, value)| KeyValue::new(key, value)));
        span.set_status(Status::error(MESSAGE));
        let kind = KeyValue::new(exception_event::TYPE, self.original);
        let message = KeyValue::new(exception_event::MESSAGE, MESSAGE);
        span.add_event(exception_event::NAME, vec![kind, message]);
    }
}
