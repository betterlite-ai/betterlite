use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::guardrail_params::records::GuardrailEventHooks;
use betterlite_config::sections::lakera_callback::{ModerationCheck, decode_args};
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_message_scope::scoped_indices::GuardrailSkipFlags;
use betterlite_guardrails::guardrail_registry::callback::CallbackScoping;
use betterlite_guardrails::lakera::{LegacyLakeraModeration, LegacyLakeraModerationParams};
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_server_guardrails::guardrail_dispatch::builtin_kinds::lakera::LegacyLakeraVendor;
use betterlite_server_guardrails::guardrail_dispatch::callback::LiveCallback;
use betterlite_server_guardrails::guardrail_dispatch::live::LiveGuardrail;

use super::error::BuildError;
use super::legacy_settings;
use crate::app::callbacks::hooks::HookArgs;
use crate::guardrails::callback_caps::errors::{GuardrailGateError, ProxyHookError};
use crate::guardrails::callback_caps::traits::{
    GuardrailCallback, GuardrailEvent, HookOverrides, PreCallReturn, ProxyCallback,
};
use crate::state::ServerState;

// lakeraAI_Moderation built from its args map: the held class's hooks, plus the moderation_check during_call_hook reads without an event_hook
pub struct LakeraCallback {
    live: LiveCallback,
    moderation_check: ModerationCheck,
}

pub fn build(state: &ServerState, args: HookArgs<'_>) -> Result<Arc<LakeraCallback>, BuildError> {
    let params = decode_args(args).map_err(BuildError::LakeraArgs)?;
    let ports = state.shared.guardrails.classes.ports();
    // lakeraAI_Moderation's __init__ hands get_supported_event_hooks to CustomGuardrail with the other keyword arguments
    let base = GuardrailBase::new(
        legacy_settings(
            params.guardrail_name,
            vec![
                GuardrailEventHooks::PreCall,
                GuardrailEventHooks::DuringCall,
            ],
            params.event_hook,
            params.default_on,
        ),
        ports.strict_modes,
    )?;
    let moderation = LegacyLakeraModeration::with_environment(
        LegacyLakeraModerationParams {
            moderation_check: Some(params.moderation_check),
            category_thresholds: params.category_thresholds,
            api_base: params.api_base,
            api_key: params.api_key,
        },
        &state.shared.environment,
        state.shared.client.client.clone(),
    );
    let vendor = LegacyLakeraVendor::new(
        moderation,
        base.clone(),
        &ports.legacy_guardrails,
        ports.add_function_to_prompt,
    );
    let live = LiveGuardrail::Vendor(Box::new(vendor));
    Ok(Arc::new(LakeraCallback {
        live: ports.live_callback(live, base, CallbackScoping::default()),
        moderation_check: params.moderation_check,
    }))
}

impl GuardrailCallback for LakeraCallback {
    fn guardrail_name(&self) -> Option<&str> {
        self.live.guardrail_name()
    }
    fn run_in_parallel(&self) -> bool {
        self.live.run_in_parallel()
    }
    fn scan_raw_request(&self) -> bool {
        self.live.scan_raw_request()
    }
    fn use_native_during_call_hook(&self) -> bool {
        self.live.use_native_during_call_hook()
    }
    fn event_hook_is_set(&self) -> bool {
        self.live.event_hook_is_set()
    }
    fn moderation_check(&self) -> Option<&str> {
        Some(match self.moderation_check {
            ModerationCheck::PreCall => "pre_call",
            ModerationCheck::InParallel => "in_parallel",
        })
    }
    fn should_run_guardrail(
        &self,
        data: &JsonMap,
        event: GuardrailEvent,
    ) -> Result<bool, GuardrailGateError> {
        self.live.should_run_guardrail(data, event)
    }
    fn mark_pre_call_hook_ran(&self, data: &mut JsonMap) {
        self.live.mark_pre_call_hook_ran(data);
    }
    fn skip_flags(&self) -> GuardrailSkipFlags {
        self.live.skip_flags()
    }
    fn mask_response_content(&self) -> bool {
        self.live.mask_response_content()
    }
    fn base(&self) -> Option<Arc<GuardrailBase>> {
        self.live.base()
    }
}

// the class defines async_pre_call_hook and async_moderation_hook only, and the held class runs both against Lakera
#[async_trait]
impl ProxyCallback for LakeraCallback {
    fn overrides(&self) -> HookOverrides {
        self.live.overrides()
    }
    fn class_name(&self) -> &str {
        self.live.class_name()
    }
    fn is_base_logger(&self) -> bool {
        self.live.is_base_logger()
    }
    fn enforces_request_content(&self) -> bool {
        self.live.enforces_request_content()
    }
    fn use_native_lifecycle_hooks(&self) -> bool {
        self.live.use_native_lifecycle_hooks()
    }
    fn guardrail(&self) -> Option<&dyn GuardrailCallback> {
        Some(self)
    }
    async fn pre_call(
        &self,
        user_api_key_dict: &UserAPIKeyAuth,
        data: &mut JsonMap,
        call_type: HookCallType,
    ) -> Result<PreCallReturn, ProxyHookError> {
        self.live.pre_call(user_api_key_dict, data, call_type).await
    }
    async fn moderation(
        &self,
        data: &mut JsonMap,
        user_api_key_dict: Option<&UserAPIKeyAuth>,
        call_type: HookCallType,
    ) -> Result<(), ProxyHookError> {
        self.live
            .moderation(data, user_api_key_dict, call_type)
            .await
    }
}
