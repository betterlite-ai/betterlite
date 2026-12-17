use super::super::live::LiveGuardrail;
use super::super::ports::ClassPorts;
use super::super::vendor_hook::{HookFuture, VendorHook};
use crate::guardrails::callback_caps::traits::HookOverrides;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::loader::EnvironmentLookup;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_params::records::GuardrailEventHooks;
use betterlite_config::sections::legacy_guardrails;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_deployment::hook_target::PreCallOutcome;
use betterlite_guardrails::guardrail_initializers::lakera::LakeraArgs;
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_guardrails::guardrail_registry::classes::ClassBuildError;
use betterlite_guardrails::guardrail_selection::gate::GuardrailSelection as _;
use betterlite_guardrails::lakera::{LegacyLakeraModeration, LegacyLakeraModerationParams};
use betterlite_guardrails::third_party_hooks_a::error::ThirdPartyHookError;
use betterlite_guardrails::third_party_hooks_a::lakera::{
    LakeraGate, LakeraHook, LakeraSelection, LegacyLakeraHooks,
};
use std::collections::BTreeSet;
pub struct LegacyLakeraVendor {
    hooks: LegacyLakeraHooks,
    base: GuardrailBase,
}
impl LegacyLakeraVendor {
    #[must_use]
    pub fn new(
        params: LegacyLakeraModerationParams,
        base: GuardrailBase,
        legacy: &legacy_guardrails::Settings,
        add_function_to_prompt: bool,
        environment: &dyn EnvironmentLookup,
        client: reqwest::Client,
    ) -> Self {
        let moderation = LegacyLakeraModeration::new(params, environment, client);
        Self {
            hooks: LegacyLakeraHooks::new(moderation, legacy, add_function_to_prompt),
            base,
        }
    }
    async fn check(
        &self,
        hook: LakeraHook,
        data: &Object,
        event: GuardrailEventHooks,
    ) -> Result<(), GuardrailFailure> {
        let should_run = self
            .base
            .should_run_guardrail(data, event, &BTreeSet::new())?;
        let gate = if self.base.settings.event_hook.is_some() {
            LakeraGate::Checked(should_run)
        } else {
            LakeraGate::Legacy
        };
        let selection = LakeraSelection {
            should_proceed: should_run,
            dynamic_params: &self.base,
        };
        self.hooks
            .hook(hook, data, gate, &selection)
            .await
            .map_err(third_party_failure)
    }

    fn run_hook<'call>(
        &'call self,
        hook: LakeraHook,
        data: &'call Object,
        event: GuardrailEventHooks,
    ) -> HookFuture<'call, ()> {
        Box::pin(async move { self.check(hook, data, event).await })
    }
}
impl VendorHook for LegacyLakeraVendor {
    fn class_name(&self) -> &'static str {
        "lakeraAI_Moderation"
    }
    fn overrides(&self) -> HookOverrides {
        let mut hooks = HookOverrides::default();
        hooks.request.pre_call = true;
        hooks.request.moderation = true;
        hooks
    }
    fn pre_call<'call>(
        &'call self,
        _key: &'call UserAPIKeyAuth,
        data: &'call mut Object,
        _call_type: &'call str,
    ) -> HookFuture<'call, PreCallOutcome> {
        Box::pin(async move {
            self.run_hook(LakeraHook::PreCall, data, GuardrailEventHooks::PreCall)
                .await?;
            Ok(PreCallOutcome::Unchanged)
        })
    }
    fn moderation<'call>(
        &'call self,
        _key: Option<&'call UserAPIKeyAuth>,
        data: &'call mut Object,
        _call_type: &'call str,
    ) -> HookFuture<'call, ()> {
        self.run_hook(
            LakeraHook::Moderation,
            data,
            GuardrailEventHooks::DuringCall,
        )
    }
}
pub(super) fn build(
    ports: &ClassPorts,
    args: &LakeraArgs,
    base: &GuardrailBase,
) -> Result<LiveGuardrail, ClassBuildError> {
    let params = LegacyLakeraModerationParams {
        moderation_check: None,
        category_thresholds: args.category_thresholds,
        api_base: args.api_base.clone(),
        api_key: args.api_key.clone(),
    };
    let vendor = LegacyLakeraVendor::new(
        params,
        base.clone(),
        &ports.legacy_guardrails,
        ports.add_function_to_prompt,
        &*ports.environment,
        ports.client.client.clone(),
    );
    Ok(LiveGuardrail::Vendor(Box::new(vendor)))
}
fn third_party_failure(error: ThirdPartyHookError) -> GuardrailFailure {
    match error {
        ThirdPartyHookError::Rejection {
            status,
            detail,
            openai_code: _,
        } => rejection_failure(status.as_u16(), detail),
        other => GuardrailFailure::Http {
            status: other.status_code().as_u16(),
            detail: other.to_string(),
        },
    }
}
fn rejection_failure(status: u16, detail: GuardrailValue) -> GuardrailFailure {
    match detail {
        GuardrailValue::Object(fields) => GuardrailFailure::HttpObject {
            status,
            detail: fields.into_iter().collect(),
        },
        GuardrailValue::Text(text) => GuardrailFailure::Http {
            status,
            detail: text,
        },
        other => GuardrailFailure::Http {
            status,
            detail: serde_json::to_string(&other).unwrap_or_default(),
        },
    }
}
