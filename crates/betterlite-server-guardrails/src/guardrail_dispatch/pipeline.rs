use super::callback::LiveCallback;
use super::classes::GuardrailClasses;
use super::live::LiveGuardrail;
use crate::guardrails::pipeline_executor::hooks::{
    HookFuture, OwnGuardrailHooks, OwnPostCall, OwnPreCall, PipelineGuardrail,
};
use crate::guardrails::unified_guardrail::apply_record::InvocationClock;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_core::guardrails::streaming_rewrite::traits::{
    ApplySurface, HookSurface, PostCallSurface,
};
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::contract::GuardrailContract;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::inputs::{GuardrailApiInputs, GuardrailLogTarget};
use betterlite_guardrails::guardrail_deployment::hook_target::PreCallOutcome;
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_guardrails::guardrail_message_scope::scoped_indices::GuardrailSkipFlags;
use betterlite_guardrails::guardrail_records::error::GuardrailRecordError;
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

async fn selected_callback<'classes, R: GuardrailRows + 'static>(
    classes: &'classes GuardrailClasses<R>,
    pipeline: Option<&'classes dyn PipelineGuardrail>,
    name: &'classes str,
) -> Result<SelectedCallback<'classes>, GuardrailFailure> {
    let callback = match pipeline {
        Some(pipeline) => pipeline.live_callback().map(SelectedCallback::Held),
        None => classes.selected(name).await.map(SelectedCallback::Resolved),
    };
    callback.ok_or_else(|| GuardrailFailure::Other(format!("Guardrail '{name}' not found")))
}

enum OwnHookCall<'call> {
    Pre(OwnPreCall<'call>),
    Post(OwnPostCall<'call>),
}

enum OwnHookResult {
    Pre(Result<PreCallOutcome, GuardrailFailure>),
    Post(Result<Option<GuardrailValue>, GuardrailFailure>),
}

async fn dispatch_own_hook<'classes, R: GuardrailRows + 'static>(
    classes: &'classes GuardrailClasses<R>,
    call: OwnHookCall<'classes>,
) -> Result<OwnHookResult, GuardrailFailure> {
    let (name, pipeline) = match &call {
        OwnHookCall::Pre(call) => (call.guardrail_name, call.callback),
        OwnHookCall::Post(call) => (call.guardrail_name, call.callback),
    };
    let selected = selected_callback(classes, pipeline, name).await?;
    let callback = selected.callback();
    let should_record = matches!(
        callback.live.as_ref(),
        LiveGuardrail::SemanticGuard(_) | LiveGuardrail::ToolPermission(_)
    );

    match call {
        OwnHookCall::Pre(call) => {
            if !should_record {
                return callback
                    .live
                    .pre_call(call.data, call.call_type)
                    .await
                    .map(OwnHookResult::Pre);
            }
            let started = GuardrailInvocation::begin(
                GuardrailHookName::PreCall,
                call.data,
                None,
                classes.ports.clock.now(),
            );
            let outcome = callback.live.pre_call(call.data, call.call_type).await;
            let recorded = match &outcome {
                Ok(PreCallOutcome::Data(data)) => Ok(Some(GuardrailValue::Object(data.clone()))),
                Ok(PreCallOutcome::Text(text)) => Ok(Some(GuardrailValue::Text(text.clone()))),
                Ok(PreCallOutcome::Unchanged | PreCallOutcome::Failure(_)) => Ok(None),
                Err(failure) => Err(failure),
            };
            if let Err(error) = close_record(
                callback,
                call.data,
                started,
                recorded,
                classes.ports.clock.as_ref(),
                classes.ports.sink.as_ref(),
            ) {
                tracing::warn!("the guardrail hook call was not recorded: {error}");
            }
            let outcome = match outcome {
                Ok(PreCallOutcome::Data(_)) => Ok(PreCallOutcome::Data(call.data.clone())),
                other => other,
            };
            Ok(OwnHookResult::Pre(outcome))
        }
        OwnHookCall::Post(call) => {
            if !should_record {
                return callback
                    .live
                    .post_call_success(call.data, call.response.as_mut())
                    .await
                    .map(OwnHookResult::Post);
            }
            let started = GuardrailInvocation::begin(
                GuardrailHookName::PostCallSuccess,
                call.data,
                None,
                classes.ports.clock.now(),
            );
            let outcome = callback
                .live
                .post_call_success(call.data, call.response.as_mut())
                .await;
            let recorded = match &outcome {
                Ok(response) => Ok(response.as_ref().cloned()),
                Err(failure) => Err(failure),
            };
            if let Err(error) = close_record(
                callback,
                call.data,
                started,
                recorded,
                classes.ports.clock.as_ref(),
                classes.ports.sink.as_ref(),
            ) {
                tracing::warn!("the guardrail hook call was not recorded: {error}");
            }
            Ok(OwnHookResult::Post(outcome))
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
            Self::ToolPermission(_) | Self::Compression | Self::SemanticGuard(_) => Ok(inputs),
        }
    }
}

impl<R: GuardrailRows + 'static> OwnGuardrailHooks for GuardrailClasses<R> {
    fn pre_call<'entry>(
        &'entry self,
        call: OwnPreCall<'entry>,
    ) -> HookFuture<'entry, Result<PreCallOutcome, GuardrailFailure>> {
        Box::pin(async move {
            match dispatch_own_hook(self, OwnHookCall::Pre(call)).await? {
                OwnHookResult::Pre(result) => result,
                OwnHookResult::Post(_) => Err(GuardrailFailure::Other(
                    "own-hook dispatcher returned post-call output for pre-call".to_owned(),
                )),
            }
        })
    }
    fn post_call_success<'hook>(
        &'hook self,
        call: OwnPostCall<'hook>,
    ) -> HookFuture<'hook, Result<Option<GuardrailValue>, GuardrailFailure>> {
        Box::pin(async move {
            match dispatch_own_hook(self, OwnHookCall::Post(call)).await? {
                OwnHookResult::Post(result) => result,
                OwnHookResult::Pre(_) => Err(GuardrailFailure::Other(
                    "own-hook dispatcher returned pre-call output for post-call".to_owned(),
                )),
            }
        })
    }
}

fn close_record(
    callback: &LiveCallback,
    data: &mut Object,
    started: Result<GuardrailInvocation, GuardrailRecordError>,
    outcome: Result<Option<GuardrailValue>, &GuardrailFailure>,
    clock: &dyn InvocationClock,
    sink: &dyn betterlite_guardrails::guardrail_records::record::GuardrailSpanSink,
) -> Result<(), GuardrailRecordError> {
    let invocation = started?;
    let mut context = GuardrailRecordContext {
        base: &callback.base,
        request_data: data,
        log_target: None,
        sink,
    };
    match outcome {
        Ok(response) => invocation.finish_success(&mut context, response.as_ref(), clock.now()),
        Err(failure) => {
            invocation.finish_failure(&mut context, failure.clone(), clock.now())?;
            Ok(())
        }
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
        LiveCallback::skip_flags(self)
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
