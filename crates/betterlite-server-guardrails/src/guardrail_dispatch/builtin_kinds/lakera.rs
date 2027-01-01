use super::super::live::LiveGuardrail;
use super::super::ports::ClassPorts;
use super::super::vendor_hook::{HookFuture, VendorHook};
use crate::guardrails::callback_caps::traits::HookOverrides;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_params::records::GuardrailEventHooks;
use betterlite_config::sections::lakera_callback::ModerationCheck;
use betterlite_config::sections::legacy_guardrails;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_deployment::hook_target::PreCallOutcome;
use betterlite_guardrails::guardrail_initializers::lakera::LakeraArgs;
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_guardrails::guardrail_registry::classes::ClassBuildError;
use betterlite_guardrails::guardrail_registry::classes::builtin_error::BuiltinBuildError;
use betterlite_guardrails::guardrail_selection::gate::GuardrailSelection as _;
use betterlite_guardrails::lakera::{LegacyLakeraModeration, LegacyLakeraModerationParams};
use betterlite_guardrails::third_party_hooks_a::error::ThirdPartyHookError;
use betterlite_guardrails::third_party_hooks_a::lakera::{
    LakeraGate, LakeraHook, LakeraSelection, LegacyLakeraHooks,
};
use futures_util::FutureExt as _;
use futures_util::future::BoxFuture;
use std::collections::BTreeSet;
pub struct LegacyLakeraVendor {
    hooks: LegacyLakeraHooks,
    base: GuardrailBase,
}
impl LegacyLakeraVendor {
    #[must_use]
    pub fn new(
        moderation: LegacyLakeraModeration,
        base: GuardrailBase,
        legacy: &legacy_guardrails::Settings,
        add_function_to_prompt: bool,
    ) -> Self {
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
}
impl VendorHook for LegacyLakeraVendor {
    fn class_name(&self) -> &'static str {
        "lakeraAI_Moderation"
    }
    fn moderation_check(&self) -> Option<&'static str> {
        Some(match self.hooks.moderation.moderation_check {
            ModerationCheck::PreCall => "pre_call",
            ModerationCheck::InParallel => "in_parallel",
        })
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
        Box::pin(
            self.check(LakeraHook::PreCall, data, GuardrailEventHooks::PreCall)
                .map(|result| result.map(|()| PreCallOutcome::Unchanged)),
        )
    }
    fn moderation<'call>(
        &'call self,
        _: Option<&'call UserAPIKeyAuth>,
        data: &'call mut Object,
        _: &'call str,
    ) -> BoxFuture<'call, Result<(), GuardrailFailure>> {
        Box::pin(self.check(
            LakeraHook::Moderation,
            data,
            GuardrailEventHooks::DuringCall,
        ))
    }
}
pub async fn build(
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
    let moderation = LegacyLakeraModeration::with_secrets(
        params,
        &ports.secrets,
        &*ports.environment,
        ports.client.client.clone(),
    )
    .await
    .map_err(BuiltinBuildError::from)?;
    let vendor = LegacyLakeraVendor::new(
        moderation,
        base.clone(),
        &ports.legacy_guardrails,
        ports.add_function_to_prompt,
    );
    Ok(LiveGuardrail::Vendor(Box::new(vendor)))
}
fn third_party_failure(error: ThirdPartyHookError) -> GuardrailFailure {
    match error {
        ThirdPartyHookError::Rejection { status, detail, .. } => {
            rejection_failure(status.as_u16(), detail)
        }
        other @ (ThirdPartyHookError::Failure { .. }
        | ThirdPartyHookError::ConductMissingPackage(_)
        | ThirdPartyHookError::Aim(_)
        | ThirdPartyHookError::Akto(_)
        | ThirdPartyHookError::Lakera(_)
        | ThirdPartyHookError::Lasso(_)) => GuardrailFailure::Http {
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
        other @ (GuardrailValue::Null
        | GuardrailValue::Boolean(_)
        | GuardrailValue::SignedInteger(_)
        | GuardrailValue::UnsignedInteger(_)
        | GuardrailValue::Decimal(_)
        | GuardrailValue::Array(_)) => GuardrailFailure::Http {
            status,
            detail: serde_json::to_string(&other).unwrap_or_default(),
        },
    }
}
