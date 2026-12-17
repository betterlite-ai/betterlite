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
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_deployment::hook_target::PreCallOutcome;
use betterlite_guardrails::guardrail_initializers::lakera_v2::LakeraV2Args;
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_guardrails::guardrail_message_scope::scoped_indices::{GlobalSkipFlags, ScopeFlags};
use betterlite_guardrails::guardrail_records::invocation::GuardrailInvocation;
use betterlite_guardrails::guardrail_records::record::GuardrailSpanSink;
use betterlite_guardrails::guardrail_registry::classes::ClassBuildError;
use betterlite_guardrails::guardrail_registry::classes::builtin_error::BuiltinBuildError;
use betterlite_guardrails::lakera_v2::guardrail::{LakeraV2Guardrail, construction};
use betterlite_guardrails::lakera_v2::hooks::during_call::during_call as lakera_during_call;
use betterlite_guardrails::lakera_v2::hooks::post_call::post_call as lakera_post_call;
use betterlite_guardrails::lakera_v2::hooks::pre_call::pre_call as lakera_pre_call;
use betterlite_guardrails::lakera_v2::hooks::{HookContext, HookOutcome};
use std::collections::BTreeSet;
use std::sync::Arc;
struct LakeraV2Vendor {
    guardrail: LakeraV2Guardrail,
    sink: Arc<dyn GuardrailSpanSink + Send + Sync>,
    clock: Arc<dyn InvocationClock>,
}
impl LakeraV2Vendor {
    async fn input_hook(
        &self,
        data: &mut Object,
        event: LakeraV2InputHook,
    ) -> Result<(), GuardrailFailure> {
        let outcome = match event {
            LakeraV2InputHook::PreCall => {
                let suppressed = BTreeSet::new();
                let mut invocation = self.invocation(GuardrailEventHooks::PreCall);
                let mut context = self.context(&suppressed, &mut invocation);
                lakera_pre_call(&self.guardrail, data, &mut context).await?
            }
            LakeraV2InputHook::Moderation => {
                let suppressed = BTreeSet::new();
                let mut invocation = self.invocation(GuardrailEventHooks::DuringCall);
                let mut context = self.context(&suppressed, &mut invocation);
                lakera_during_call(&self.guardrail, data, &mut context).await?
            }
        };
        MetadataGuardrailRecorder.record(data, outcome.applied_guardrail.as_deref());
        Ok(())
    }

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
        suppressed: &'context BTreeSet<String>,
        invocation: &'context mut GuardrailInvocation,
    ) -> HookContext<'context> {
        HookContext {
            scope: ScopeFlags::resolve(&self.guardrail.skip_flags, &GlobalSkipFlags::default()),
            suppressed,
            invocation,
            sink: self.sink.as_ref(),
            log_target: None,
        }
    }
}

enum LakeraV2InputHook {
    PreCall,
    Moderation,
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
        data: &'call mut Object,
        _call_type: &'call str,
    ) -> HookFuture<'call, PreCallOutcome> {
        Box::pin(async move {
            self.input_hook(data, LakeraV2InputHook::PreCall).await?;
            Ok(PreCallOutcome::Data(data.clone()))
        })
    }
    fn moderation<'call>(
        &'call self,
        _key: Option<&'call UserAPIKeyAuth>,
        data: &'call mut Object,
        _call_type: &'call str,
    ) -> HookFuture<'call, ()> {
        Box::pin(async move { self.input_hook(data, LakeraV2InputHook::Moderation).await })
    }
    fn post_call_success<'call>(
        &'call self,
        _key: Option<&'call UserAPIKeyAuth>,
        data: &'call mut Object,
        response: &'call mut GuardrailValue,
    ) -> HookFuture<'call, Option<GuardrailValue>> {
        Box::pin(async move {
            let GuardrailValue::Object(mut body) = response.clone() else {
                return Ok(None);
            };
            let suppressed = BTreeSet::new();
            let mut invocation = self.invocation(GuardrailEventHooks::PostCall);
            let mut context = self.context(&suppressed, &mut invocation);
            let outcome: HookOutcome =
                lakera_post_call(&self.guardrail, data, &mut body, &mut context).await?;
            MetadataGuardrailRecorder.record(data, outcome.applied_guardrail.as_deref());
            let updated = GuardrailValue::Object(body);
            *response = updated.clone();
            Ok(Some(updated))
        })
    }
}
pub(super) fn build(
    ports: &ClassPorts,
    args: &LakeraV2Args,
    base: &GuardrailBase,
) -> Result<LiveGuardrail, ClassBuildError> {
    let guardrail = construction::new(
        args.clone(),
        base.clone(),
        ports.client.client.clone(),
        &*ports.environment,
    )
    .map_err(BuiltinBuildError::from)?;
    Ok(LiveGuardrail::Vendor(Box::new(LakeraV2Vendor {
        guardrail,
        sink: Arc::clone(&ports.sink),
        clock: Arc::clone(&ports.clock),
    })))
}
