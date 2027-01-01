use std::sync::{Arc, Mutex, PoisonError};

use crate::app::inference::router_calls::websocket_executors::WebsocketAttempt as _;
use crate::cost_service::success_cost::ProxySuccessCost;
use crate::routing::router_core::strategy_state::loggers::least_busy::InputHooks;
use betterlite_core::api::realtime_session_logging::PreCallSettings;
use betterlite_core::api::responses_ws_native::logging::{WsCallUpdate, WsNativeLogging};
use betterlite_core::cost::completion::usage::logging_usage;
use betterlite_core::cost::realtime::RealtimeBilling;
use betterlite_error::error::{ErrorClass, class_message};
use betterlite_logging::dynamic_callbacks::DynamicCallbackLists;
use betterlite_logging::fields::usage::Usage as LoggedUsage;
use betterlite_logging::logging_pre_post::error::PrePostError;
use betterlite_logging::logging_pre_post::hooks::{InputCallback, InputEventSink, PreCallEvent};
use betterlite_logging::registry::phases::CallbackPhase;
use betterlite_logging::registry::sink::CallbackEvent;
use tokio::task::JoinHandle;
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

#[derive(Default)]
struct Pending {
    transcript: Option<SuccessResult>,
    usage: Option<LoggedUsage>,
    task: Option<JoinHandle<()>>,
}

pub(crate) struct Native<'call> {
    server: &'call Arc<ServerState>,
    slot: &'call Arc<StreamLoggingObject>,
    plan: &'call Plan,
    lifecycle: Arc<LoggingLifecycle>,
    pending: Mutex<Pending>,
}

impl<'call> Native<'call> {
    pub(crate) fn start(
        attempt: &'call ResponsesAttempt,
        plan: &'call Plan,
        args: &RequestMap,
    ) -> Result<Self, ErrorClass> {
        let server = &attempt.server;
        let cost = ProxySuccessCost::from_state(server);
        let (lifecycle, _) =
            logging(server, cost).map_err(|error| plain_error(&error.to_string()))?;
        let native = Self {
            server,
            slot: &attempt.call.logging,
            plan,
            lifecycle,
            pending: Mutex::default(),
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
        let mut headers = RequestMap::new();
        for (name, value) in &self.plan.headers {
            if let Ok(raw) = value.to_str() {
                headers.insert(name.to_string(), Json::Text(raw.to_owned()));
            }
        }
        let mode = Json::Text("responses_websocket".to_owned());
        let body = RequestMap::from([("mode".to_owned(), mode)]);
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
            input_callbacks: &[InputCallback::InputEvent(self)],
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

    fn submit(&self, event: Terminal) {
        let server = Arc::clone(self.server);
        let object = Arc::clone(self.slot);
        let lifecycle = Arc::clone(&self.lifecycle);
        let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        let partial = pending.transcript.take().zip(pending.usage.take());
        pending.task = Some(self.server.shared.http.tracker.spawn(async move {
            let slot = &object.slot;
            let Some(mut item) = slot.lock().unwrap_or_else(PoisonError::into_inner).take() else {
                return;
            };
            let state = &mut item.logging;
            let context = &mut item.correlation;
            if let Some((transcript, usage)) = partial {
                let cost = partial_cost(&server, state, &transcript).await;
                record_partial(state, &usage, cost);
            }
            match event {
                Terminal::Success(request) => {
                    lifecycle.success(state, context, &request).await;
                }
                Terminal::Failure(report, prefer_async) => {
                    let dynamic = DynamicCallbackLists::from(&state.dynamic_callbacks);
                    let callbacks = FailureCallbacks {
                        registry: &server.shared.callbacks,
                        dynamic: Some(&dynamic),
                    };
                    let mut call = FailureCall {
                        state,
                        record: &mut FailureRecord::default(),
                        context,
                    };
                    lifecycle
                        .failure(&mut call, &report, &callbacks, prefer_async)
                        .await;
                }
            }
            *slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(item);
        }));
    }

    pub(crate) async fn finish(self) {
        let pending = self
            .pending
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(task) = pending.task
            && let Err(error) = task.await
        {
            tracing::warn!(%error, "Responses websocket dispatch failed");
        }
    }
}

async fn partial_cost(
    server: &ServerState,
    state: &mut LoggingState,
    result: &SuccessResult,
) -> Decimal {
    let Some(port) = ProxySuccessCost::from_state(server) else {
        return Decimal::ZERO;
    };
    port.response_cost(state, result).await.unwrap_or_default()
}

impl InputEventSink for Native<'_> {
    fn log_input_event(&self, event: &PreCallEvent<'_>) -> Result<(), PrePostError> {
        let hooks = InputHooks::of_server(self.server);
        if let Json::Object(fields) = event.details
            && let Some(Json::Object(params)) = fields.get("litellm_params")
        {
            hooks.log_pre_api_call(params);
        }
        let live = hooks.registry.read();
        let registry = live.unwrap_or_else(PoisonError::into_inner);
        registry.deliver(&CallbackEvent {
            phase: CallbackPhase::Input,
        });
        Ok(())
    }
}

impl WsNativeLogging for Native<'_> {
    fn update_from_kwargs(&self, update: WsCallUpdate<'_>) -> Result<(), LoggingStateError> {
        let mut outcome = Ok(());
        self.slot.edit(&mut |state| {
            ResponsesAttempt::NAME.clone_into(&mut state.call_type);
            state.stream = Some(false);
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
        self.submit(Terminal::Success(Box::new(request)));
    }

    // Pricing needs the async calculator and the deployment context held by the dispatch task.
    fn response_cost(&self, billing: &RealtimeBilling) -> Option<Decimal> {
        let events = Json::List(billing.results.iter().cloned().map(Json::Object).collect());
        let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        pending.transcript = Some(SuccessResult::Other(events));
        None
    }

    fn record_partial_usage(&self, usage: &Usage, _response_cost: Decimal) {
        let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        pending.usage = logging_usage(usage).ok();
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
        self.submit(Terminal::Failure(report, prefer_async));
    }
}
