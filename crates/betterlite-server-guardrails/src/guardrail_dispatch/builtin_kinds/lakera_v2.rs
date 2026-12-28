use super::super::live::LiveGuardrail;
use super::super::ports::ClassPorts;
use super::super::vendor_hook::{HookFuture, VendorHook};
use crate::guardrails::callback_caps::traits::HookOverrides;
use crate::guardrails::unified_guardrail::apply_record::InvocationClock;
use crate::guardrails::unified_guardrail::recorder::AppliedGuardrailRecorder as _;
use crate::guardrails::unified_guardrail::recorder::MetadataGuardrailRecorder;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_params::records::GuardrailEventHooks;
use betterlite_guardrails::guardrail_base::{GuardrailBase, failure::GuardrailFailure};
use betterlite_guardrails::guardrail_deployment::hook_target::PreCallOutcome;
use betterlite_guardrails::guardrail_initializers::lakera_v2::LakeraV2Args;
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_guardrails::guardrail_message_scope::scoped_indices::{GlobalSkipFlags, ScopeFlags};
use betterlite_guardrails::guardrail_records::{
    invocation::GuardrailInvocation, record::GuardrailSpanSink,
};
use betterlite_guardrails::guardrail_registry::classes::{
    ClassBuildError, builtin_error::BuiltinBuildError,
};
use betterlite_guardrails::lakera_v2::guardrail::{LakeraV2Guardrail, construction};
use betterlite_guardrails::lakera_v2::hooks::during_call::during_call as lakera_during_call;
use betterlite_guardrails::lakera_v2::hooks::post_call::post_call as lakera_post_call;
use betterlite_guardrails::lakera_v2::hooks::pre_call::pre_call as lakera_pre_call;
use betterlite_guardrails::lakera_v2::hooks::{HookContext, HookOutcome};
use futures_util::future::BoxFuture;
use std::{collections::BTreeSet, sync::Arc};
struct LakeraV2Vendor {
    guardrail: LakeraV2Guardrail,
    sink: Arc<dyn GuardrailSpanSink + Send + Sync>,
    clock: Arc<dyn InvocationClock>,
    suppressed: BTreeSet<String>,
}
impl LakeraV2Vendor {
    fn invocation(&self, event: GuardrailEventHooks) -> GuardrailInvocation {
        GuardrailInvocation {
            self_recorded: false,
            event_type: Some(event),
            baseline: None,
            started_at: self.clock.now(),
        }
    }
    fn context<'context>(
        &'context self,
        invocation: &'context mut GuardrailInvocation,
    ) -> HookContext<'context> {
        HookContext {
            scope: ScopeFlags::resolve(&self.guardrail.skip_flags, &GlobalSkipFlags::default()),
            suppressed: &self.suppressed,
            invocation,
            sink: self.sink.as_ref(),
            log_target: None,
        }
    }
}

impl VendorHook for LakeraV2Vendor {
    fn class_name(&self) -> &'static str {
        "LakeraAIGuardrail"
    }
    fn overrides(&self) -> HookOverrides {
        let mut hooks = HookOverrides::default();
        hooks.request.pre_call = true;
        hooks.request.moderation = true;
        hooks.post_call.success = true;
        hooks
    }
    fn pre_call<'call>(
        &'call self,
        _key: &'call UserAPIKeyAuth,
        request: &'call mut Object,
        _route: &'call str,
    ) -> HookFuture<'call, PreCallOutcome> {
        Box::pin(async move {
            let mut before = self.invocation(GuardrailEventHooks::PreCall);
            let mut hook_context = self.context(&mut before);
            let applied = lakera_pre_call(&self.guardrail, request, &mut hook_context)
                .await
                .map(|outcome| outcome.applied_guardrail)?;
            MetadataGuardrailRecorder.record(request, applied.as_deref());
            Ok(PreCallOutcome::Data(request.clone()))
        })
    }
    fn moderation<'hook>(
        &'hook self,
        _auth: Option<&'hook UserAPIKeyAuth>,
        payload: &'hook mut Object,
        _kind: &'hook str,
    ) -> HookFuture<'hook, ()> {
        Box::pin(async move {
            let outcome = lakera_during_call(
                &self.guardrail,
                payload,
                &mut self.context(&mut self.invocation(GuardrailEventHooks::DuringCall)),
            )
            .await?;
            MetadataGuardrailRecorder.record(payload, outcome.applied_guardrail.as_deref());
            Ok(())
        })
    }
    fn post_call_success<'run>(
        &'run self,
        _: Option<&'run UserAPIKeyAuth>,
        original: &'run mut Object,
        reply: &'run mut GuardrailValue,
    ) -> BoxFuture<'run, Result<Option<GuardrailValue>, GuardrailFailure>> {
        Box::pin(async move {
            let GuardrailValue::Object(body) = &mut *reply else {
                return Ok(None);
            };
            let mut after = self.invocation(GuardrailEventHooks::PostCall);
            let mut hook_context = self.context(&mut after);
            let result: HookOutcome =
                lakera_post_call(&self.guardrail, original, body, &mut hook_context).await?;
            MetadataGuardrailRecorder.record(original, result.applied_guardrail.as_deref());
            Ok(Some(reply.clone()))
        })
    }
}
pub(in crate::guardrail_dispatch) async fn build(
    ports: &ClassPorts,
    args: &LakeraV2Args,
    base: &GuardrailBase,
) -> Result<LiveGuardrail, ClassBuildError> {
    let guardrail = construction::new(
        args.clone(),
        base.clone(),
        ports.client.client.clone(),
        &ports.secrets,
        &*ports.environment,
    )
    .await
    .map_err(BuiltinBuildError::from)?;
    Ok(LiveGuardrail::Vendor(Box::new(LakeraV2Vendor {
        guardrail,
        sink: Arc::clone(&ports.sink),
        clock: Arc::clone(&ports.clock),
        suppressed: BTreeSet::new(),
    })))
}
