use super::callback::LiveCallback;
use super::classes::GuardrailClasses;
use super::live::LiveGuardrail;
use super::ports::ClassPorts;
use crate::guardrails::pipeline_executor::hooks::{
    HookFuture, OwnGuardrailHooks, OwnPostCall, OwnPreCall, PipelineGuardrail,
};
use betterlite_auth::resolved_key::auth::{AuthError, AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_core::guardrails::streaming_rewrite::traits::{
    ApplySurface, HookSurface, PostCallSurface, UserApiKey,
};
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::contract::GuardrailContract;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::inputs::{GuardrailApiInputs, GuardrailLogTarget};
use betterlite_guardrails::guardrail_deployment::hook_target::PreCallOutcome;
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_guardrails::guardrail_message_scope::scoped_indices::GuardrailSkipFlags;
use betterlite_guardrails::guardrail_records::invocation::{
    GuardrailHookName, GuardrailInvocation,
};
use betterlite_guardrails::guardrail_records::record::GuardrailRecordContext;
use betterlite_guardrails::guardrail_registry::rows::GuardrailRows;
use std::sync::Arc;

enum SelectedCallback<'callback> {
    Held(&'callback LiveCallback),
    Resolved(Arc<LiveCallback>),
}

impl SelectedCallback<'_> {
    fn callback(&self) -> &LiveCallback {
        match self {
            Self::Held(callback) => callback,
            Self::Resolved(callback) => callback,
        }
    }
}

async fn selected_callback<'held, R>(
    classes: &GuardrailClasses<R>,
    pipeline: Option<&'held dyn PipelineGuardrail>,
    name: &str,
) -> Result<SelectedCallback<'held>, GuardrailFailure>
where
    R: GuardrailRows + 'static,
{
    let callback = match pipeline {
        Some(handle) => handle.live_callback().map(SelectedCallback::Held),
        None => classes.selected(name).await.map(SelectedCallback::Resolved),
    };
    callback.ok_or_else(|| GuardrailFailure::Other(format!("Guardrail '{name}' not found")))
}

// The pipeline carries the caller as user_key_dict's map, and a vendor hook reads it as LiteLLM's UserAPIKeyAuth
fn caller_key(fields: &UserApiKey) -> Result<UserAPIKeyAuth, GuardrailFailure> {
    serde_json::to_string(fields)
        .and_then(|text| serde_json::from_str(&text).map(AuthInput::Dict))
        .map_err(AuthError::Json)
        .and_then(UserAPIKeyAuth::construct)
        .map_err(|error| GuardrailFailure::Http {
            status: 500,
            detail: error.to_string(),
        })
}

struct HookRecord<'call> {
    ports: &'call ClassPorts,
    base: &'call GuardrailBase,
    invocation: GuardrailInvocation,
}

impl<'call> HookRecord<'call> {
    fn begin(
        ports: &'call ClassPorts,
        callback: &'call LiveCallback,
        hook: GuardrailHookName,
        data: &Object,
    ) -> Option<Self> {
        // Only these classes decorate their own pre-call and post-call hooks.
        if !matches!(
            callback.live.as_ref(),
            LiveGuardrail::SemanticGuard(_) | LiveGuardrail::ToolPermission(_)
        ) {
            return None;
        }
        let invocation = GuardrailInvocation::begin(hook, data, None, ports.clock.now())
            .inspect_err(|error| tracing::warn!("could not start guardrail record: {error}"))
            .ok()?;
        Some(Self {
            ports,
            base: &callback.base,
            invocation,
        })
    }

    fn finish(
        self,
        data: &mut Object,
        outcome: Result<Option<&GuardrailValue>, &GuardrailFailure>,
    ) {
        let mut context = GuardrailRecordContext {
            base: self.base,
            request_data: data,
            log_target: None,
            sink: self.ports.sink.as_ref(),
        };
        let finished = self.ports.clock.now();
        let recorded = match outcome {
            Ok(response) => self
                .invocation
                .finish_success(&mut context, response, finished),
            Err(failure) => self
                .invocation
                .finish_failure(&mut context, failure.clone(), finished)
                .map(|_returned| ()),
        };
        if let Err(error) = recorded {
            tracing::warn!("the guardrail hook call was not recorded: {error}");
        }
    }
}

impl GuardrailContract for LiveGuardrail {
    async fn apply_guardrail(
        &self,
        inputs: GuardrailApiInputs,
        data: &mut Object,
        kind: GuardrailInputType,
        log: Option<&mut GuardrailLogTarget>,
    ) -> Result<GuardrailApiInputs, GuardrailFailure> {
        match self {
            Self::ToolPolicy(guard) => guard.apply_guardrail(inputs, data, kind, log).await,
            Self::Presidio(guard) => guard.apply_guardrail(inputs, data, kind, log).await,
            Self::VigilGuard(guard) => guard.apply_guardrail(inputs, data, kind, log).await,
            Self::Xecguard(guard) => guard.apply_guardrail(inputs, data, kind, log).await,
            Self::Typesafe(guard) => guard.apply_guardrail(inputs, data, kind, log).await,
            Self::Vendor(hook) => hook.apply_guardrail(inputs, data, kind, log).await,
            Self::ToolPermission(_) | Self::Compression | Self::SemanticGuard(_) => Ok(inputs),
        }
    }

    fn messages_cover_full_request(&self) -> bool {
        match self {
            Self::Vendor(hook) => hook.messages_cover_full_request(),
            Self::ToolPermission(_)
            | Self::ToolPolicy(_)
            | Self::Compression
            | Self::Presidio(_)
            | Self::SemanticGuard(_)
            | Self::VigilGuard(_)
            | Self::Typesafe(_)
            | Self::Xecguard(_) => false,
        }
    }
}

impl<R: GuardrailRows + 'static> OwnGuardrailHooks for GuardrailClasses<R> {
    fn pre_call<'entry>(
        &'entry self,
        call: OwnPreCall<'entry>,
    ) -> HookFuture<'entry, Result<PreCallOutcome, GuardrailFailure>> {
        Box::pin(async move {
            let selected = selected_callback(self, call.callback, call.guardrail_name).await?;
            let callback = selected.callback();
            let key = caller_key(call.user_api_key_dict)?;
            let record = HookRecord::begin(
                &self.store.ports,
                callback,
                GuardrailHookName::PreCall,
                call.data,
            );
            let outcome = callback
                .live
                .pre_call(&key, call.data, call.call_type)
                .await;
            let Some(started) = record else {
                return outcome;
            };
            match outcome {
                Ok(PreCallOutcome::Data(data)) => {
                    started.finish(call.data, Ok(Some(&GuardrailValue::Object(data))));
                    Ok(PreCallOutcome::Data(call.data.clone()))
                }
                Ok(PreCallOutcome::Text(text)) => {
                    started.finish(call.data, Ok(Some(&GuardrailValue::Text(text.clone()))));
                    Ok(PreCallOutcome::Text(text))
                }
                Ok(PreCallOutcome::Unchanged | PreCallOutcome::Failure(_)) => {
                    started.finish(call.data, Ok(None));
                    outcome
                }
                Err(failure) => {
                    started.finish(call.data, Err(&failure));
                    Err(failure)
                }
            }
        })
    }

    fn post_call_success<'hook>(
        &'hook self,
        call: OwnPostCall<'hook>,
    ) -> HookFuture<'hook, Result<Option<GuardrailValue>, GuardrailFailure>> {
        Box::pin(async move {
            let selected = selected_callback(self, call.callback, call.guardrail_name).await?;
            let callback = selected.callback();
            let key = caller_key(call.user_api_key_dict)?;
            let record = HookRecord::begin(
                &self.store.ports,
                callback,
                GuardrailHookName::PostCallSuccess,
                call.data,
            );
            let outcome = callback
                .live
                .post_call_success(Some(&key), call.data, call.response.as_mut())
                .await;
            if let Some(started) = record {
                started.finish(call.data, outcome.as_ref().map(Option::as_ref));
            }
            outcome
        })
    }
}

impl PipelineGuardrail for LiveCallback {
    fn guardrail_name(&self) -> Option<&str> {
        self.base.settings.guardrail_name.as_deref()
    }
    fn guardrail_base(&self) -> &Arc<GuardrailBase> {
        &self.base
    }
    fn hook_surface(&self) -> HookSurface {
        let hooks = self.live.overrides();
        HookSurface {
            apply: ApplySurface {
                own_apply_guardrail: hooks.apply_guardrail,
                use_native_lifecycle_hooks: self.base.settings.switches.use_native_lifecycle_hooks,
            },
            post_call: PostCallSurface {
                own_success_hook: hooks.post_call.success,
                own_streaming_iterator_hook: hooks.streaming.iterator,
            },
        }
    }
    fn records_own_information(&self) -> bool {
        self.base.settings.switches.records_own_information
    }
    fn messages_cover_full_request(&self) -> bool {
        self.live.messages_cover_full_request()
    }
    fn scan_raw_request(&self) -> bool {
        self.base.settings.scan_raw_request
    }
    fn skip_flags(&self) -> GuardrailSkipFlags {
        self.scoping_flags()
    }
    fn live_callback(&self) -> Option<&LiveCallback> {
        Some(self)
    }
    fn apply_guardrail<'guardrail>(
        &'guardrail self,
        inputs: GuardrailApiInputs,
        request_data: &'guardrail mut Object,
        input_type: GuardrailInputType,
        logging_obj: Option<&'guardrail mut GuardrailLogTarget>,
    ) -> HookFuture<'guardrail, Result<GuardrailApiInputs, GuardrailFailure>> {
        Box::pin(
            self.live
                .apply_guardrail(inputs, request_data, input_type, logging_obj),
        )
    }
}
