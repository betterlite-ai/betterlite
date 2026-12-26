use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_config::sections::callback_settings::names::CallbackName;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::routes::CallType;
use betterlite_logging::alert_settings::trace::{LangfuseTraceContext, langfuse_trace_url};
use betterlite_logging::logging_failure::{FailureClock as _, FailureReport};
use betterlite_logging::logging_pre_post::args::AdditionalArgs;
use betterlite_logging::logging_pre_post::env::{
    DebugSettings, GlobalFlags, PrePostEnv, TracingSink,
};
use betterlite_logging::logging_pre_post::pre_call::{PreCall, pre_call};
use betterlite_logging::logging_privacy::request::Decision;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_state::updates::{CallUpdate, update_environment_variables};
use betterlite_logging::registry::phases::CallbackPhase;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;

use super::details::model_call_details;
use super::dispatch::{FailureEntry, StateRun, dispatch_on_state, run_failure};
use super::facts::hook_error_facts;
use super::json::{decision, decisions, text};
use super::runtime::FailureRuntime;
use crate::failure_hook::lift::{ModelCallDetails, NO_UPSTREAM_LLM_CALL_KEY, call_type_name};
use crate::failure_hook::ports::{CallEnvironment, FailureInput, FailureLogging};
use crate::guardrails::callback_caps::errors::ProxyHookError;

// LiteLLM's Logging object for one request; B10353 hands in the request's own pre-call state
pub struct ProxyFailureLogging {
    pub state: Arc<Mutex<LoggingState>>,
    pub runtime: Arc<FailureRuntime>,
}

// the input pre_call logs: what the body carried, or LiteLLM's "" when it carried none of the three
fn input_json(input: &FailureInput) -> Json {
    match input {
        FailureInput::Messages(items) | FailureInput::Embedding(items) => {
            decision(&JsonValue::Array(items.clone()))
        }
        FailureInput::Prompt(text) => Json::Text(text.clone()),
        FailureInput::Empty => Json::Text(String::new()),
    }
}

impl ProxyFailureLogging {
    // Logging.async_failure_handler over the request's state, for a caller that holds a report
    pub async fn async_report(&self, report: FailureReport) {
        let run = StateRun {
            runtime: Arc::clone(&self.runtime),
            state: Arc::clone(&self.state),
        };
        dispatch_on_state(run, report, FailureEntry::Async).await;
    }
}

fn failure_report(error: &ProxyHookError, traceback: &str) -> FailureReport {
    FailureReport {
        exception: Arc::new(hook_error_facts(error)),
        traceback: traceback.to_owned(),
        start_time: None,
        end_time: None,
    }
}

#[async_trait]
impl FailureLogging for ProxyFailureLogging {
    fn details(&self) -> ModelCallDetails {
        model_call_details(&self.state.lock().unwrap_or_else(PoisonError::into_inner))
    }

    fn call_type(&self) -> Option<String> {
        Some(
            self.state
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .call_type
                .clone(),
        )
    }

    fn set_call_type(&self, call_type: CallType) {
        let Some(name) = call_type_name(call_type) else {
            return;
        };
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.call_type.clone_from(&name);
        state
            .model_call_details
            .insert("call_type".to_owned(), Json::Text(name));
    }

    fn record_input(&self, input: &FailureInput) {
        if *input == FailureInput::Empty {
            return;
        }
        let value = input_json(input);
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .model_call_details
            .insert(input.detail_name().to_owned(), value);
    }

    fn mark_no_upstream_llm_call(&self) {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .model_call_details
            .insert(NO_UPSTREAM_LLM_CALL_KEY.to_owned(), Json::Bool(true));
    }

    fn update_environment_variables(&self, environment: CallEnvironment) {
        let litellm_params = decisions(&environment.litellm_params);
        let mut additional_params = IndexMap::new();
        if let Some(provider) = environment.custom_llm_provider {
            additional_params.insert("custom_llm_provider".to_owned(), Json::Text(provider));
        }
        let update = CallUpdate {
            model: Some(environment.model),
            user: Some(environment.user),
            optional_params: decisions(&environment.optional_params),
            additional_params,
        };
        let updated = update_environment_variables(
            &mut self.state.lock().unwrap_or_else(PoisonError::into_inner),
            &litellm_params,
            update,
        );
        if let Err(error) = updated {
            tracing::warn!(%error, "the proxy-only failure's call environment was not recorded");
        }
    }

    fn has_baseline_context(&self) -> bool {
        self.runtime.baseline.is_some()
    }

    async fn invalidate_baseline_estimate(&self, reason: &str, _completed: bool) {
        let Some(baseline) = &self.runtime.baseline else {
            return;
        };
        if let Err(error) = baseline.invalidate_baseline(reason).await {
            tracing::warn!(%error, "the baseline cache estimate could not be invalidated");
        }
    }

    // LiteLLM's pre_call(input=..., api_key=""): the key is only masked into the debug log, which reads none here
    async fn pre_call(&self, input: &FailureInput, _api_key: &str) {
        let call = PreCall {
            input: input_json(input),
            model: None,
            additional_args: AdditionalArgs::default(),
        };
        let env = PrePostEnv {
            debug: DebugSettings::default(),
            globals: GlobalFlags::default(),
            decision: Decision {
                content: false,
                key_info: false,
            },
            redactor: &self.runtime.redactor,
            log: &TracingSink,
            input_callbacks: &[],
            sentry: None,
            logger_fn: None,
            now: self.runtime.clock.now(),
        };
        let logged = pre_call(
            &mut self.state.lock().unwrap_or_else(PoisonError::into_inner),
            &call,
            &env,
        );
        if let Err(error) = logged {
            tracing::warn!(%error, "the proxy-only failure's pre-call log failed");
        }
    }

    async fn async_failure_handler(&self, error: &ProxyHookError, traceback: &str) {
        self.async_report(failure_report(error, traceback)).await;
    }

    fn failure_handler(&self, error: &ProxyHookError, traceback: &str) {
        let report = failure_report(error, traceback);
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        run_failure(&self.runtime, &mut state, &report, None);
    }

    async fn langfuse_trace_url(&self) -> Option<String> {
        let dynamic_host = text(
            self.state
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .callback_dynamic_params
                .get("langfuse_host"),
        );
        let registered = {
            let registry = self
                .runtime
                .registry
                .read()
                .unwrap_or_else(PoisonError::into_inner);
            [CallbackPhase::Success, CallbackPhase::Failure]
                .into_iter()
                .flat_map(|phase| registry.loggers(phase))
                .any(|logger| logger.callback_name() == CallbackName::Langfuse.as_str())
        };
        let context = LangfuseTraceContext {
            langfuse_registered: registered,
            dynamic_host: dynamic_host.as_deref(),
            instance_host: None,
        };
        // the Langfuse logger keeps its trace-id cache to itself, so no trace source reaches the alert yet
        langfuse_trace_url(&self.runtime.langfuse, context, None).await
    }
}
