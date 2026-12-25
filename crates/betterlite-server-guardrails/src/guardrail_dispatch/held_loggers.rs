mod tests;

use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError};

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_params::records::GuardrailEventHooks;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_deployment::logging_hook::{
    LoggedCall, LoggedResultKind, LoggingHook as _,
};
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_guardrails::guardrail_message_scope::scoped_indices::GlobalSkipFlags;
use betterlite_guardrails::guardrail_records::record::GuardrailSpanSink;
use betterlite_guardrails::guardrail_registry::rows::GuardrailRows;
use betterlite_guardrails::guardrail_translation::{BaseTranslation, GuardrailToApply};
use betterlite_guardrails::unified_dispatch::registry::TranslationRegistry;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::error::LoggerError;
use betterlite_logging::callback_logger::event::{LoggerEvent, SuccessCall};
use betterlite_logging::callback_logger::hook_call::LoggingHookCall;
use betterlite_logging::mcp_tool_hook::types::{McpPostCallResponse, McpToolHookCall};
use betterlite_logging::registry::live::LiveLoggers;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;

use super::callback::LiveCallback;
use super::classes::{GuardrailClasses, ordered};
use super::detect_vendors::response_object;
use super::live::LiveGuardrail;
use super::ports::CallerToolCalls;
use super::scan_vendors::convert;
use crate::guardrails::pipeline_execution::request_principal;
use crate::guardrails::unified_guardrail::apply_record::RecordedGuardrail;

// init_guardrails_v2 appends every held guardrail to litellm.callbacks, so the Logging object reaches each one as a logger
pub struct ClassLoggers<R: GuardrailRows, T> {
    pub classes: Arc<GuardrailClasses<R>>,
    // the registry the apply-path logging_only scan translates the logged call with
    pub translations: Arc<TranslationRegistry<T>>,
    pub global_flags: GlobalSkipFlags,
}

impl<R: GuardrailRows, T> ClassLoggers<R, T> {
    fn held(&self, callback: Arc<LiveCallback>) -> HeldGuardrailLogger<T> {
        let events = if let LiveGuardrail::Vendor(hook) = callback.live.as_ref() {
            hook.callback_logger()
        } else {
            None
        };
        HeldGuardrailLogger {
            name: callback
                .base
                .settings
                .guardrail_name
                .clone()
                .unwrap_or_default(),
            callback,
            events,
            translations: Arc::clone(&self.translations),
            tool_calls: Arc::clone(&self.classes.store.ports.tool_calls),
            sink: Arc::clone(&self.classes.store.ports.sink),
            global_flags: self.global_flags,
        }
    }
}

impl<R, T> LiveLoggers for ClassLoggers<R, T>
where
    R: GuardrailRows + 'static,
    T: BaseTranslation + Send + Sync + 'static,
{
    // the held callbacks in build order, read without the registry handler's async lock
    fn loggers(&self) -> Vec<Arc<dyn CallbackLogger>> {
        let groups = self
            .classes
            .store
            .groups
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let callbacks = ordered(&groups, groups.keys().map(String::as_str));
        drop(groups);
        callbacks
            .into_iter()
            .map(|callback| -> Arc<dyn CallbackLogger> { Arc::new(self.held(callback)) })
            .collect()
    }
}

// one held guardrail as the CustomGuardrail logger LiteLLM's callback list holds
struct HeldGuardrailLogger<T> {
    name: String,
    callback: Arc<LiveCallback>,
    // the CustomLogger the guardrail also is: Rubrik's event logger, Cisco's MCP tool hook
    events: Option<Arc<dyn CallbackLogger>>,
    translations: Arc<TranslationRegistry<T>>,
    // the server's one tool-call store; the logging path has no authenticated key, so the scan reads the identity-less view
    tool_calls: Arc<dyn CallerToolCalls>,
    sink: Arc<dyn GuardrailSpanSink + Send + Sync>,
    global_flags: GlobalSkipFlags,
}

impl<T: BaseTranslation + Send + Sync + 'static> HeldGuardrailLogger<T> {
    async fn hooked(&self, call: LoggingHookCall<'_>) -> Result<(), GuardrailFailure> {
        let LoggingHookCall {
            kwargs: logged_kwargs,
            result: logged_value,
            call_type,
        } = call;
        let logged: Object = convert(&*logged_kwargs)?;
        let logged_result: GuardrailValue = convert(&*logged_value)?;
        let mut kwargs = logged.clone();
        let mut result = logged_result.clone();
        // a class that overrides async_logging_hook runs it, and every other one runs CustomGuardrail's logging_only scan
        let live = self.callback.live.as_ref();
        let own_hook = match live {
            LiveGuardrail::Vendor(hook) => hook.own_logging_hook(),
            LiveGuardrail::Presidio(_) | LiveGuardrail::Xecguard(_) => true,
            LiveGuardrail::ToolPermission(_)
            | LiveGuardrail::ToolPolicy(_)
            | LiveGuardrail::Compression
            | LiveGuardrail::SemanticGuard(_)
            | LiveGuardrail::VigilGuard(_)
            | LiveGuardrail::Typesafe(_) => false,
        };
        if own_hook {
            live.logging_hook(&mut kwargs, &mut result, call_type)
                .await?;
        } else {
            kwargs = self.scanned(kwargs, &result, call_type).await?;
        }
        // only what the hook changed goes back, so every other logged value keeps the shape the pipeline gave it
        for (key, value) in &kwargs {
            if logged.get(key) != Some(value) {
                logged_kwargs.insert(key.clone(), convert(value)?);
            }
        }
        if result != logged_result {
            *logged_value = convert(&result)?;
        }
        Ok(())
    }

    // CustomGuardrail.async_logging_hook: the apply path's scan over copies of the logged call, LiteLLM passing no key
    async fn scanned(
        &self,
        kwargs: Object,
        result: &GuardrailValue,
        call_type: &str,
    ) -> Result<Object, GuardrailFailure> {
        let key = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new()))
            .map_err(|error| GuardrailFailure::Other(error.to_string()))?;
        let callback = &self.callback;
        let guardrail = GuardrailToApply {
            guardrail: Arc::new(RecordedGuardrail {
                guardrail: Arc::clone(&callback.live),
                base: Arc::clone(&callback.base),
                sink: Arc::clone(&self.sink),
                clock: Arc::clone(&callback.clock),
            }),
            guardrail_name: callback.base.settings.guardrail_name.clone(),
            principal: request_principal(&key),
            tool_calls: self.tool_calls.for_key(None),
            skip_flags: callback.scoping_flags(),
            global_flags: self.global_flags,
        };
        let result_kind = if response_object(result) == Some("chat.completion") {
            LoggedResultKind::ModelResponse
        } else {
            LoggedResultKind::Other
        };
        let logged = LoggedCall {
            kwargs,
            result,
            result_kind,
            call_type,
        };
        let base = &callback.base;
        base.logging_hook(&guardrail, &self.translations, logged)
            .await
            .map_err(|error| GuardrailFailure::Other(error.to_string()))
    }
}

#[async_trait]
impl<T: BaseTranslation + Send + Sync + 'static> CallbackLogger for HeldGuardrailLogger<T> {
    fn callback_name(&self) -> &str {
        &self.name
    }

    fn is_custom_guardrail(&self) -> bool {
        true
    }

    fn runs_logging_hook(&self, kwargs: &IndexMap<String, Json>) -> Result<bool, LoggerError> {
        let callback = &self.callback;
        convert::<_, Object>(kwargs)
            .and_then(|data| {
                callback
                    .live
                    .should_run_guardrail(&callback.base, &data, GuardrailEventHooks::LoggingOnly)
                    .map_err(|error| GuardrailFailure::Other(error.to_string()))
            })
            .map_err(|error| LoggerError::Delivery {
                callback: self.name.clone(),
                message: error.to_string(),
            })
    }

    async fn async_logging_hook(&self, call: LoggingHookCall<'_>) -> Result<(), LoggerError> {
        self.hooked(call)
            .await
            .map_err(|error| LoggerError::Delivery {
                callback: self.name.clone(),
                message: error.to_string(),
            })
    }

    fn reads_call_details(&self) -> bool {
        self.events
            .as_ref()
            .is_some_and(|events| events.reads_call_details())
    }

    async fn async_log_success_event(&self, event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        match &self.events {
            Some(events) => events.async_log_success_event(event).await,
            None => Ok(()),
        }
    }

    async fn async_log_success_call(
        &self,
        event: Arc<LoggerEvent>,
        call: Arc<SuccessCall>,
    ) -> Result<(), LoggerError> {
        match &self.events {
            Some(events) => events.async_log_success_call(event, call).await,
            None => Ok(()),
        }
    }

    async fn async_log_failure_event(&self, event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        match &self.events {
            Some(events) => events.async_log_failure_event(event).await,
            None => Ok(()),
        }
    }

    async fn async_post_mcp_tool_call_hook(
        &self,
        call: McpToolHookCall<'_>,
    ) -> Result<Option<McpPostCallResponse>, LoggerError> {
        match &self.events {
            Some(events) => events.async_post_mcp_tool_call_hook(call).await,
            None => Ok(None),
        }
    }
}
