use std::sync::Arc;

use betterlite_config::sections::guardrail_params::records::GuardrailEventHooks;
use betterlite_config::sections::lakera_callback::decode_args;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_registry::callback::CallbackScoping;
use betterlite_guardrails::lakera::{LegacyLakeraModeration, LegacyLakeraModerationParams};
use betterlite_server_guardrails::guardrail_dispatch::builtin_kinds::lakera::LegacyLakeraVendor;
use betterlite_server_guardrails::guardrail_dispatch::callback::LiveCallback;
use betterlite_server_guardrails::guardrail_dispatch::live::LiveGuardrail;

use super::error::BuildError;
use super::legacy_settings;
use crate::app::callbacks::hooks::HookArgs;
use crate::state::ServerState;

// lakeraAI_Moderation(**callback_specific_params): the held class's vendor, which also reports the moderation_check during_call_hook reads
pub async fn build(
    state: &ServerState,
    args: HookArgs<'_>,
) -> Result<Arc<LiveCallback>, BuildError> {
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
    let moderation = LegacyLakeraModeration::with_secrets(
        LegacyLakeraModerationParams {
            moderation_check: Some(params.moderation_check),
            category_thresholds: params.category_thresholds,
            api_base: params.api_base,
            api_key: params.api_key,
        },
        &ports.secrets,
        &state.shared.environment,
        ports.client.client.clone(),
    )
    .await
    .map_err(BuildError::LakeraBase)?;
    let vendor = LegacyLakeraVendor::new(
        moderation,
        base.clone(),
        &ports.legacy_guardrails,
        ports.add_function_to_prompt,
    );
    let live = LiveGuardrail::Vendor(Box::new(vendor));
    Ok(Arc::new(ports.live_callback(
        live,
        base,
        CallbackScoping::default(),
    )))
}
