use super::{ManagementTelemetry, auth::RequestState};
use crate::{auth::auth_errors::ModelDenial, state::auth_errors::AuthFailureHook};
use async_trait::async_trait;
use betterlite_auth::auth_errors::conversion::{AuthFailure, ClientFailure, as_proxy_exception};
use betterlite_auth::auth_errors::ports::{FailureHookCall, HookError};
use betterlite_auth::auth_model_patterns::denial::model_denied_client_message;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_logging::logging_metadata::exception::failure_facts;
use betterlite_logging::otel::emitter::error_stamping::error_attributes;
use betterlite_logging::otel::model::{metadata::wire::payload::Auth, payloads::error::SpanError};
use betterlite_logging::otel::service::error_attributes::record_error_attributes;
use betterlite_logging::otel::service::post_call::{self, PostCallFailure, ProxyCallKey};
use betterlite_logging::otel::v2_callback::{callback::V2Callback, phase::PhaseSpan, proxy};
use betterlite_logging::otel::vocabulary::constants::attribute_keys::exception_event;
use betterlite_models::decisions::Json;
use opentelemetry::trace::{Status, TraceContextExt as _};
use opentelemetry::{Context, KeyValue};
use std::sync::Arc;

const MESSAGE: &str = "request rejected";
const MODEL_PROXY_ERROR: &str = "ModelAccessDeniedProxyException";
const MODEL_HTTP_ERROR: &str = "ModelAccessDeniedHTTPException";

#[derive(Clone)]
pub(super) enum Mode {
    Legacy(Arc<ManagementTelemetry>),
    Generic(Arc<V2Callback>),
    Wrapped,
}
pub(super) struct Failures {
    pub(super) previous: Arc<dyn AuthFailureHook>,
    pub(super) mode: Mode,
    pub(super) post_call: bool,
}
pub(super) struct Rejection {
    mode: Mode,
    original: Option<&'static str>,
    model_denial_status: Option<u16>,
    phase: Option<Arc<PhaseSpan>>,
}

fn original_class(call: &FailureHookCall<'_>) -> &'static str {
    match call.original {
        AuthFailure::BudgetExceeded { .. } => "BudgetExceededError",
        AuthFailure::Http { .. } => "HTTPException",
        AuthFailure::ModelAccessDenied { .. } => MODEL_HTTP_ERROR,
        AuthFailure::Proxy { exception, .. } => {
            let denied = Context::current().get::<ModelDenial>().is_some();
            let projected = exception.code == "403"
                && matches!(
                    call.request_data.get("model"),
                    Some(Json::Text(model)) if exception.message == model_denied_client_message(model)
                );
            if projected && exception.error_type == call.error_type.to_string() {
                return MODEL_HTTP_ERROR;
            }
            let grant = exception.param.as_deref() == Some("model")
                && exception.error_type.ends_with("_model_access_denied");
            if denied || (projected && grant) {
                MODEL_PROXY_ERROR
            } else {
                "ProxyException"
            }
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
        if let (true, Mode::Legacy(logger), Some(state)) = (self.post_call, &self.mode, &active) {
            logger.reject(state, &call, original);
            return self.previous.transform(call).await;
        }
        let outcome = self.previous.transform(call).await;
        let changed = outcome.as_ref().ok().and_then(Option::as_ref);
        let converted = as_proxy_exception(changed.unwrap_or(raised));
        let code = converted.exception().code.parse().unwrap_or(500);
        let denied = matches!(converted, ClientFailure::ModelAccessDenied(_))
            || (changed.is_none() && matches!(original, MODEL_HTTP_ERROR | MODEL_PROXY_ERROR));
        let phase = active
            .as_ref()
            .and_then(|state| state.phase.get()?.upgrade());
        let failure = Rejection {
            mode: self.mode.clone(),
            original: self.post_call.then_some(original),
            model_denial_status: denied.then_some(code),
            phase,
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
        let mut exception = failure_facts(class, MESSAGE.to_owned(), facts.status_code);
        exception.code = facts.code.map(str::to_owned);
        if let AuthFailure::BudgetExceeded { status_code, .. } = call.original {
            exception.status_code = *status_code;
            exception.llm_provider = call.original.client_error_facts().llm_provider;
        }
        let failure = PostCallFailure {
            request_data: &transcode(call.request_data).unwrap_or_default(),
            exception: Some(&exception),
            key: &key,
            traceback: None,
            info: &self.error_info,
        };
        if let Err(error) = post_call::async_post_call_failure_hook(&self.lifecycle, &failure) {
            tracing::debug!(%error, "legacy failure hook failed");
        }
    }
}
impl Rejection {
    pub(super) fn record(&self, live: &Context, status: u16) {
        let class = if self.model_denial_status == Some(status) {
            MODEL_PROXY_ERROR
        } else {
            "ProxyException"
        };
        let span = live.span();
        if let Mode::Legacy(logger) = &self.mode {
            let root = logger.lifecycle.live.get(span.span_context().span_id());
            let facts = failure_facts(class, MESSAGE.to_owned(), Some(status));
            let info = &logger.error_info;
            record_error_attributes(root.as_ref(), Some(&facts), i64::from(status), info);
            span.set_status(Status::error(""));
            return span.end();
        }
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
        if let (None, Mode::Generic(logger)) = (self.original, &self.mode) {
            let root = logger.roots.get(span.span_context().span_id());
            let facts = failure_facts(class, MESSAGE.to_owned(), Some(status));
            return proxy::record_error_on_span(logger, root.as_ref(), Some(&facts), status);
        }
        // The SDK appends duplicate keys, so write the final attributes once and preserve the original event.
        let attributes = error_attributes(&error).into_iter();
        span.set_attributes(attributes.map(|(key, value)| KeyValue::new(key, value)));
        span.set_status(Status::error(MESSAGE));
        let kind = KeyValue::new(exception_event::TYPE, self.original.unwrap_or(class));
        let message = KeyValue::new(exception_event::MESSAGE, MESSAGE);
        span.add_event(exception_event::NAME, vec![kind, message]);
    }
}
