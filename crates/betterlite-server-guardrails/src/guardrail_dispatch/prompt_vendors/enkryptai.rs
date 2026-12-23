use std::sync::Arc;
use std::time::SystemTime;

use betterlite_config::sections::enkryptai_detection::{Configured, DEFAULT_API_BASE};
use betterlite_config::sections::guardrail_params::records::GuardrailEventHooks::{
    DuringCall, PostCall, PreCall,
};
use betterlite_guardrails::enkryptai::EnkryptAiGuardrail;
use betterlite_guardrails::enkryptai::hooks as enkryptai_hooks;
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::inputs::{GuardrailApiInputs, GuardrailLogTarget};
use betterlite_guardrails::hook_registry::kinds::EnkryptaiArgs;

use super::{
    ClassBuildError, ClassPorts, DEFAULT_TIMEOUT, GuardrailBase, GuardrailValue, HookFuture,
    HookOverrides, LiveGuardrail, MOD, Object, POST, PRE, PreCallOutcome, PromptVendorError,
    STREAM, SharedEnvironment, UserAPIKeyAuth, VendorHook, VendorStream, api_base_or_default,
    forward_items, hook_moderation, hook_post_success, hook_pre_call, hook_streaming_iterator,
    optional_duration, overrides, qualified_api_key,
};

const API_KEY_VARIABLE: &str = "ENKRYPTAI_API_KEY";
const API_BASE_VARIABLE: &str = "ENKRYPTAI_API_BASE";

struct EnkryptAiVendorHook {
    guard: EnkryptAiGuardrail,
}

impl VendorHook for EnkryptAiVendorHook {
    fn class_name(&self) -> &'static str {
        "EnkryptAIGuardrails"
    }

    fn overrides(&self) -> HookOverrides {
        let mut hooks = overrides(PRE | MOD | POST | STREAM);
        hooks.apply_guardrail = true;
        hooks
    }

    hook_pre_call!(this, _key, data, _call_type, {
        let texts = enkryptai_hooks::message_texts(data);
        enkryptai_hooks::inspect_for_event(&this.guard, &mut *data, PreCall, texts, false).await
    });
    hook_moderation!(this, _key, data, _call_type, {
        let texts = enkryptai_hooks::message_texts(data);
        enkryptai_hooks::inspect_for_event(&this.guard, &mut *data, DuringCall, texts, false).await
    });
    hook_post_success!(this, _key, data, response, {
        enkryptai_hooks::async_post_call_success_hook(&this.guard, &mut *data, &*response).await?;
        Ok(None)
    });
    hook_streaming_iterator!(this, stream, {
        let VendorStream {
            key: _key,
            data,
            mut input,
            output,
        } = stream;
        let mut items = Vec::new();
        while let Some(item) = input.recv().await {
            items.push(item);
        }
        enkryptai_hooks::inspect_for_event(
            &this.guard,
            &mut *data,
            PostCall,
            enkryptai_hooks::stream_texts(&items),
            true,
        )
        .await?;
        forward_items(&output, items).await;
        Ok(None)
    });

    fn apply_guardrail<'call>(
        &'call self,
        inputs: GuardrailApiInputs,
        data: &'call mut Object,
        _input_type: GuardrailInputType,
        log: Option<&'call mut GuardrailLogTarget>,
    ) -> HookFuture<'call, GuardrailApiInputs> {
        Box::pin(async move { self.guard.apply(inputs, &mut *data, log).await })
    }
}

pub(crate) fn build(
    ports: &ClassPorts,
    args: &EnkryptaiArgs,
    base: &GuardrailBase,
) -> Result<LiveGuardrail, ClassBuildError> {
    let timeout = optional_duration(args.base.timeout, "timeout")?.unwrap_or(DEFAULT_TIMEOUT);
    let environment = SharedEnvironment(Arc::clone(&ports.environment));
    let explicit_key = args.base.api_key.as_ref();
    let api_key = qualified_api_key(&environment, explicit_key, "EnkryptAI", API_KEY_VARIABLE)?;
    let api_base = api_base_or_default(
        &environment,
        args.base.api_base.as_deref(),
        API_BASE_VARIABLE,
        DEFAULT_API_BASE,
    );
    let mut guard = EnkryptAiGuardrail::new(
        Configured {
            guardrail_name: args.base.guardrail_name.clone(),
            api_key,
            api_base,
            policy_name: args.policy_name.clone(),
            deployment_name: args.deployment_name.clone(),
            detectors: args.detectors.clone(),
            block_on_violation: args.block_on_violation,
            mode: Some(args.base.event_hook.clone()),
            timeout,
        },
        ports.client.client.clone(),
        SystemTime::now,
        Arc::clone(&ports.sink),
        ports.strict_modes,
    )
    .map_err(PromptVendorError::from)?;
    guard.base = base.clone();
    Ok(LiveGuardrail::Vendor(Box::new(EnkryptAiVendorHook {
        guard,
    })))
}
