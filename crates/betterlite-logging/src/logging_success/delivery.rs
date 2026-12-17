use std::sync::Arc;

use betterlite_config::sections::logging_privacy::Settings;
use betterlite_http::proxy::UpstreamResponse;

use super::assembled::ASYNC_STREAM_RESPONSE_KEY;
use super::prepare::Prepared;
use super::request_redaction::should_redact_message_logging;
use super::types::SuccessMode;
use crate::callback_logger::CallbackLogger;
use crate::callback_logger::error::LoggerError;
use crate::callback_logger::event::{LoggerEvent, SuccessCall, UpstreamExchange, UpstreamRequest};
use crate::dynamic_callbacks::DynamicCallback;
use crate::logging_state::LoggingState;
use crate::logging_state::callbacks::{CallbackKind, should_run_callback};
use crate::registry::CallbackRegistry;
use crate::registry::phases::CallbackPhase;

pub(super) struct DeliveryPlan {
    pub(super) prepared: Prepared,
    pub(super) callbacks: Vec<DynamicCallback>,
    pub(super) stream_event: bool,
    pub(super) redaction: Redaction,
}

// The one redaction decision: logger opt-outs redact the stored payload, a redacted request redacts both
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Redaction {
    None,
    LoggersOptedOut,
    MessageLogging,
}

impl Redaction {
    #[must_use]
    pub(super) const fn stored_payload_is_redacted(self) -> bool {
        match self {
            Self::None => false,
            Self::LoggersOptedOut | Self::MessageLogging => true,
        }
    }

    #[must_use]
    pub(super) const fn message_logging_redacted(self) -> bool {
        match self {
            Self::None | Self::LoggersOptedOut => false,
            Self::MessageLogging => true,
        }
    }
}

pub(super) fn global_loggers(registry: &CallbackRegistry) -> Vec<DynamicCallback> {
    registry
        .loggers(CallbackPhase::Success)
        .into_iter()
        .map(DynamicCallback::Logger)
        .collect()
}

const PROXY_CALLBACK_MARKER: &str = "_PROXY_";

pub(super) fn may_run_callback(state: &LoggingState, logger: &dyn CallbackLogger) -> bool {
    let kind = if logger.callback_name().contains(PROXY_CALLBACK_MARKER) {
        CallbackKind::ProxyInternal
    } else {
        CallbackKind::External
    };
    should_run_callback(state, kind, &state.litellm_params)
}

pub(super) fn callback_logger(callback: &DynamicCallback) -> Option<&Arc<dyn CallbackLogger>> {
    match callback {
        DynamicCallback::Logger(logger) => Some(logger),
        DynamicCallback::Name(name) => {
            tracing::warn!(
                callback = %name,
                "no native logger answers to this callback name; skipping its success event"
            );
            None
        }
    }
}

pub(super) fn deliver_sync(
    logger: &dyn CallbackLogger,
    event: &LoggerEvent,
    stream_event: bool,
) -> Result<(), LoggerError> {
    if stream_event {
        return logger.log_stream_event(event);
    }
    logger.log_success_event(event)
}

pub(super) async fn deliver_async(
    logger: &dyn CallbackLogger,
    event: Arc<LoggerEvent>,
    stream_event: bool,
    call: Option<Arc<SuccessCall>>,
) -> Result<(), LoggerError> {
    if stream_event {
        return logger.async_log_stream_event(event).await;
    }
    match call {
        Some(shared) => logger.async_log_success_call(event, shared).await,
        None => logger.async_log_success_event(event).await,
    }
}

// One SuccessCall serves every logger that reads it, built on the first such logger and shared after
pub(super) fn shared_success_call(
    shared: &mut Option<Arc<SuccessCall>>,
    state: &LoggingState,
    plan: &DeliveryPlan,
) -> Arc<SuccessCall> {
    if let Some(call) = shared {
        return Arc::clone(call);
    }
    let call = Arc::new(success_call(state, plan));
    *shared = Some(Arc::clone(&call));
    call
}

fn success_call(state: &LoggingState, plan: &DeliveryPlan) -> SuccessCall {
    let response = state
        .model_call_details
        .get(ASYNC_STREAM_RESPONSE_KEY)
        .map_or_else(|| plan.prepared.result.response().clone(), Clone::clone);
    let upstream = upstream_exchange(
        state.upstream_request.as_ref(),
        state.httpx_response.as_ref(),
    );
    SuccessCall {
        call_details: state.model_call_details.clone(),
        response,
        message_logging_redacted: plan.redaction.message_logging_redacted(),
        upstream,
    }
}

// the observer reads both halves of the exchange, so an unpaired request or status stays absent
pub(crate) fn upstream_exchange(
    request: Option<&UpstreamRequest>,
    response: Option<&UpstreamResponse>,
) -> Option<Arc<UpstreamExchange>> {
    let (upstream_request, upstream_response) = request.zip(response)?;
    Some(Arc::new(UpstreamExchange {
        request: upstream_request.clone(),
        status_code: upstream_response.status,
    }))
}

// the async hook loop redacts the shared payload for every logger once one has message_logging off
pub(super) fn plan_redaction(
    state: &LoggingState,
    privacy: Settings,
    callbacks: &[DynamicCallback],
    mode: SuccessMode,
) -> Redaction {
    let opted_out = mode == SuccessMode::Async
        && callbacks
            .iter()
            .filter_map(callback_logger)
            .any(|logger| !logger.message_logging());
    if should_redact_message_logging(state, privacy) {
        Redaction::MessageLogging
    } else if opted_out {
        Redaction::LoggersOptedOut
    } else {
        Redaction::None
    }
}

#[cfg(test)]
mod regression_tests {
    use std::time::Duration;

    use betterlite_http::proxy::UpstreamResponse;
    use betterlite_models::decisions::Json;
    use chrono::DateTime;
    use http::{HeaderMap, HeaderValue};
    use rstest::rstest;
    use url::Url;

    use super::{DeliveryPlan, Redaction, shared_success_call};
    use crate::callback_logger::event::UpstreamRequest;
    use crate::logging_state::correlation::{
        CorrelationContext, CorrelationSettings, CorrelationSetup,
    };
    use crate::logging_state::{LoggingInit, LoggingState};
    use crate::logging_success::prepare::Prepared;
    use crate::logging_success::types::SuccessResult;

    fn state() -> LoggingState {
        let init = LoggingInit {
            model: "model".to_owned(),
            call_type: "completion".to_owned(),
            start_time: DateTime::parse_from_rfc3339("2024-01-01T00:00:00+00:00").unwrap(),
            litellm_call_id: "call-1".to_owned(),
            function_id: "function-1".to_owned(),
            messages: None,
            stream: Some(false),
            litellm_trace_id: Some("trace-1".to_owned()),
            kwargs: Default::default(),
            litellm_params: Default::default(),
            callback_dynamic_params: Default::default(),
            trusted_callback_vars: Vec::new(),
            standard_built_in_tools_params: Default::default(),
            dynamic_callbacks: Default::default(),
            applied_guardrails: None,
            request_logging: Default::default(),
            callback_policy: Default::default(),
        };
        let mut context = CorrelationContext::default();
        let setup = CorrelationSetup {
            context: &mut context,
            settings: CorrelationSettings::default(),
        };
        LoggingState::new(
            init,
            setup,
            &betterlite_redact::secret::Redactor::new(16).unwrap(),
            || "trace-generated".to_owned(),
            || Duration::ZERO,
        )
        .unwrap()
    }

    fn plan(state: &LoggingState) -> DeliveryPlan {
        DeliveryPlan {
            prepared: Prepared {
                start_time: state.start_time.clone(),
                end_time: state.start_time.clone(),
                result: SuccessResult::Other(Json::Null),
                guardrail_snapshot: None,
            },
            callbacks: Vec::new(),
            stream_event: false,
            redaction: Redaction::None,
        }
    }

    fn request() -> UpstreamRequest {
        let mut headers = HeaderMap::new();
        headers.insert("content-type", HeaderValue::from_static("application/json"));
        UpstreamRequest {
            url: Url::parse("https://api.anthropic.com/v1/messages").unwrap(),
            headers,
            body: b"request-body".to_vec(),
        }
    }

    #[rstest]
    #[case::paired(true, true, true)]
    #[case::request_only(true, false, false)]
    #[case::response_only(false, true, false)]
    #[test]
    fn success_call_carries_upstream_exchange_only_when_paired(
        #[case] has_request: bool,
        #[case] has_response: bool,
        #[case] expect_exchange: bool,
    ) {
        let mut state = state();
        let request = request();
        if has_request {
            state.upstream_request = Some(request.clone());
        }
        if has_response {
            state.httpx_response = Some(UpstreamResponse {
                status: 201,
                headers: HeaderMap::new(),
                body: b"response-body".to_vec(),
            });
        }
        let plan = plan(&state);
        let mut shared = None;
        let call = shared_success_call(&mut shared, &state, &plan);
        assert_eq!(call.upstream.is_some(), expect_exchange);
        if expect_exchange {
            let exchange = call
                .upstream
                .as_ref()
                .expect("the request and response pair");
            assert_eq!(exchange.request.url, request.url);
            assert_eq!(exchange.request.headers, request.headers);
            assert_eq!(exchange.request.body, request.body);
            assert_eq!(exchange.status_code, 201);
        }
    }
}
