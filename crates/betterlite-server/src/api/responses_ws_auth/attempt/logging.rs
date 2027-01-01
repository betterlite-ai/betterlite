use std::sync::{Arc, Mutex, PoisonError};

use betterlite_core::api::realtime_session_logging::PreCallSettings;
use betterlite_core::api::responses_ws_native::logging::{WsCallUpdate, WsNativeLogging};
use betterlite_core::cost::realtime::{
    RealtimeBilling,
    pricing::{RealtimeCostRequest, stream_cost},
};
use betterlite_error::error::{ErrorClass, class_message};
use betterlite_logging::dynamic_callbacks::DynamicCallbackLists;
use betterlite_logging::fields::usage::Usage as LoggedUsage;
// ast-grep-ignore: no-long-names - B3632's public partial usage function
use betterlite_logging::logging_failure::partial_usage::record_partial_usage_for_failure as record_partial;
use betterlite_logging::logging_failure::{
    FailureCall, FailureRecord, FailureReport, callbacks::FailureCallbacks,
};
use betterlite_logging::logging_metadata::exception::failure_facts;
use betterlite_logging::logging_pre_post::args::{AdditionalArgs, RawBody};
use betterlite_logging::logging_pre_post::env::{PrePostEnv, TracingSink};
use betterlite_logging::logging_pre_post::pre_call::{PreCall, pre_call};
use betterlite_logging::logging_state::{
    LoggingState, LoggingStateError,
    updates::{CallUpdate, update_from_kwargs, update_messages},
};
use betterlite_logging::logging_success::types::{SuccessRequest, SuccessResult};
use betterlite_logging::passthrough_stream_logging::object::StreamLoggingObject;
use betterlite_logging::payload::lifecycle::LoggingLifecycle;
use betterlite_models::decisions::Json;
use betterlite_models::usage_sum::Usage;
use betterlite_router::model_catalog_lookup::fields::text;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::{class_name, class_status, plain_error};
use chrono::Utc;
use rust_decimal::Decimal;

use super::{ResponsesAttempt, plan::Plan};
use crate::api::realtime_websocket_route::provider::logging;
use crate::state::ServerState;

enum Terminal {
    Success(Box<SuccessRequest>),
    Failure(FailureReport, bool),
}

pub(crate) struct Native<'call> {
    server: &'call ServerState,
    slot: &'call StreamLoggingObject,
    plan: &'call Plan,
    lifecycle: Arc<LoggingLifecycle>,
    terminal: Mutex<Option<Terminal>>,
}

impl<'call> Native<'call> {
    pub(crate) fn start(
        attempt: &'call ResponsesAttempt,
        plan: &'call Plan,
        args: &RequestMap,
    ) -> Result<Self, ErrorClass> {
        let (lifecycle, _) =
            logging(&attempt.server).map_err(|error| plain_error(&error.to_string()))?;
        let native = Self {
            server: &attempt.server,
            slot: &attempt.call.logging,
            plan,
            lifecycle,
            terminal: Mutex::default(),
        };
        native
            .update_from_kwargs(WsCallUpdate {
                kwargs: args,
                model: &plan.name,
                user: text(args, "user"),
                litellm_params: &plan.data,
                custom_llm_provider: Some(plan.provider),
            })
            .map_err(|error| plain_error(&error.to_string()))?;
        Ok(native)
    }

    pub(crate) fn connecting(&self) {
        let headers = self
            .plan
            .headers
            .iter()
            .filter_map(|(name, value)| {
                Some((
                    name.to_string(),
                    Json::Text(value.to_str().ok()?.to_owned()),
                ))
            })
            .collect();
        let body = RequestMap::from([(
            "mode".to_owned(),
            Json::Text("responses_websocket".to_owned()),
        )]);
        self.record(PreCall {
            input: Json::Null,
            model: None,
            additional_args: AdditionalArgs {
                api_base: Some(self.plan.url.to_string()),
                headers: Some(headers),
                complete_input_dict: Some(RawBody::Object(body)),
                request_str: None,
                openai_sdk: None,
                passthrough: RequestMap::new(),
            },
        });
    }

    fn record(&self, call: PreCall) {
        let settings = PreCallSettings::default();
        let env = PrePostEnv {
            debug: settings.debug,
            globals: settings.globals,
            decision: settings.decision,
            redactor: &self.server.executor.redactor,
            log: &TracingSink,
            input_callbacks: &[],
            sentry: None,
            logger_fn: None,
            now: Utc::now().fixed_offset(),
        };
        self.slot.edit(&mut |state| {
            if let Err(error) = pre_call(state, &call, &env) {
                tracing::warn!(%error, "Responses websocket pre-call log failed");
            }
        });
    }

    // Finish terminal callbacks before returning the logging state to the router.
    pub(crate) async fn finish(self) {
        let Some(event) = self
            .terminal
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner)
        else {
            return;
        };
        let slot = &self.slot.slot;
        let Some(mut item) = slot.lock().unwrap_or_else(PoisonError::into_inner).take() else {
            return;
        };
        let state = &mut item.logging;
        match event {
            Terminal::Success(request) => {
                self.lifecycle
                    .success(state, &mut item.correlation, &request)
                    .await;
            }
            Terminal::Failure(report, prefer_async) => {
                let dynamic = DynamicCallbackLists::from(&state.dynamic_callbacks);
                let callbacks = FailureCallbacks {
                    registry: &self.server.shared.callbacks,
                    dynamic: Some(&dynamic),
                };
                let mut call = FailureCall {
                    state,
                    record: &mut FailureRecord::default(),
                    context: &mut item.correlation,
                };
                self.lifecycle
                    .failure(&mut call, &report, &callbacks, prefer_async)
                    .await;
            }
        }
        *slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(item);
    }
}

impl WsNativeLogging for Native<'_> {
    fn update_from_kwargs(&self, update: WsCallUpdate<'_>) -> Result<(), LoggingStateError> {
        let mut outcome = Ok(());
        self.slot.edit(&mut |state| {
            state.custom_llm_provider = update.custom_llm_provider.map(str::to_owned);
            let call = CallUpdate {
                model: Some(update.model.to_owned()),
                user: update.user.map(str::to_owned),
                optional_params: state.optional_params.clone(),
                additional_params: RequestMap::new(),
            };
            outcome = update_from_kwargs(state, update.kwargs, Some(update.litellm_params), call);
        });
        outcome
    }

    fn pre_call(&self, input: &str, _api_key: &str) {
        self.record(PreCall {
            input: Json::Text(input.to_owned()),
            model: None,
            additional_args: AdditionalArgs::default(),
        });
    }

    fn record_input_messages(&self, messages: &[RequestMap]) {
        self.slot.edit(&mut |state| {
            update_messages(state, messages.iter().cloned().map(Json::Object).collect())
        });
    }

    fn dispatch_success(&self, messages: Vec<RequestMap>, prefer_async: bool) {
        let transcript = Json::List(messages.into_iter().map(Json::Object).collect());
        let request = SuccessRequest {
            result: SuccessResult::Other(transcript),
            start_time: None,
            end_time: None,
            cache_hit: None,
            prefer_async_handlers: prefer_async,
            standard_logging_object: None,
            guardrail_snapshot: None,
        };
        *self.terminal.lock().unwrap_or_else(PoisonError::into_inner) =
            Some(Terminal::Success(Box::new(request)));
    }

    fn response_cost(&self, billing: &RealtimeBilling) -> Option<Decimal> {
        let service = self.server.cost_service.service.as_ref().ok()?;
        let request = RealtimeCostRequest {
            results: &billing.results,
            combined_usage: &billing.usage,
            custom_llm_provider: self.plan.provider,
            litellm_model_name: &self.plan.name,
            data_residency: None,
            custom_pricing_model: None,
            base_pricing_model: None,
            moment: Utc::now(),
        };
        stream_cost::<LoggingState>(&request, &service.lookup, &service.database, None).ok()
    }

    fn record_partial_usage(&self, usage: &Usage, response_cost: Decimal) {
        let partial = LoggedUsage {
            prompt_tokens: usage.prompt_tokens,
            completion_tokens: usage.completion_tokens,
            total_tokens: usage.total_tokens,
            prompt_tokens_details: None,
            completion_tokens_details: None,
            server_tool_use: None,
            cost: None,
            extras: RequestMap::new(),
        };
        self.slot
            .edit(&mut |state| record_partial(state, &partial, response_cost));
    }

    fn dispatch_failure(&self, exception: ErrorClass, traceback: String, prefer_async: bool) {
        let facts = failure_facts(
            class_name(&exception),
            class_message(&exception),
            class_status(&exception),
        );
        let report = FailureReport {
            exception: Arc::new(facts),
            traceback,
            start_time: None,
            end_time: None,
        };
        *self.terminal.lock().unwrap_or_else(PoisonError::into_inner) =
            Some(Terminal::Failure(report, prefer_async));
    }
}
