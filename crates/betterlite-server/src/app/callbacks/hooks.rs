pub mod batch_redis;
pub mod names;
pub mod rate_limit;
mod tests;

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::sections::guardrail_identity::item::{CallbackArgs, GuardrailValue};
use betterlite_config::types::Config;
use betterlite_guardrails::guardrail_startup::legacy::plan_legacy_callbacks;
use betterlite_logging::registry::error::RegistryError;

use crate::app::callbacks::third_party_legacy::{aporia, lakera};
use crate::app::callbacks::{azure_content_safety, prompt_injection, third_party_legacy};
use crate::guardrails::callback_caps::traits::ProxyCallback;
use crate::state::ServerState;
use batch_redis::BatchRedisHook;
use names::HookName;

// the args map named after the hook in its path, None when that path has none
pub type HookArgs<'args> = Option<&'args BTreeMap<String, GuardrailValue>>;
// None is a name that registers no proxy hook, such as the cache hook the prompt factory serves
pub type HookBuilder<'build> =
    dyn FnMut(HookName, HookArgs<'_>) -> Result<Option<Arc<dyn ProxyCallback>>, HookError> + 'build;
type NamedHook = (String, Arc<dyn ProxyCallback>);

#[derive(Debug, thiserror::Error)]
pub enum HookError {
    #[error(transparent)]
    Registry(#[from] RegistryError),
    // its message already names azure_content_safety
    #[error(transparent)]
    AzureContentSafety(#[from] azure_content_safety::BuildError),
    // LiteLLM stops startup with update_environment's own PromptInjectionDetection text
    #[error(transparent)]
    PromptInjection(#[from] prompt_injection::BuildError),
    // its message names lakera_prompt_injection or aporia_prompt_injection, or is CustomGuardrail's own event_hook text
    #[error(transparent)]
    ThirdPartyLegacy(#[from] third_party_legacy::error::BuildError),
}

// the hooks of litellm_settings.callbacks, then those of the legacy guardrail plan, which LiteLLM appends after them
pub fn configured(
    config: &Config,
    build: &mut HookBuilder<'_>,
) -> Result<Vec<NamedHook>, HookError> {
    let sections = &config.sections;
    let callbacks = &sections.callback_settings.callbacks;
    let mut hooks = path_hooks(callbacks, &sections.hook_callback_args.args, build)?;
    // init_guardrails.py's `not in litellm.callbacks` only matches the hooks LiteLLM keeps as text in litellm.callbacks until startup
    let is_started = |callback: &str| {
        matches!(
            HookName::try_from(callback),
            Ok(HookName::DynamicRateLimiter
                | HookName::DynamicRateLimiterV3
                | HookName::AnthropicCacheControlHook
                | HookName::VectorStorePreCallHook)
        ) && callbacks.iter().any(|name| name == callback)
    };
    let legacy = plan_legacy_callbacks(&sections.legacy_guardrails.items, &is_started);
    hooks.extend(path_hooks(&legacy.callbacks, &legacy.callback_args, build)?);
    Ok(hooks)
}

// one path builds a name once and hands its Arc to each position of that name
fn path_hooks(
    names: &[String],
    args: &CallbackArgs,
    build: &mut HookBuilder<'_>,
) -> Result<Vec<NamedHook>, HookError> {
    let mut prepared: Vec<(HookName, Option<Arc<dyn ProxyCallback>>)> = Vec::new();
    let mut hooks = Vec::new();
    for name in names {
        let Ok(hook) = HookName::try_from(name.as_str()) else {
            continue;
        };
        let callback = if let Some((_, ready)) = prepared.iter().find(|(seen, _)| *seen == hook) {
            ready.as_ref().map(Arc::clone)
        } else {
            let fresh = build(hook, args.get(name))?;
            prepared.push((hook, fresh.as_ref().map(Arc::clone)));
            fresh
        };
        if let Some(registered) = callback {
            hooks.push((name.clone(), registered));
        }
    }
    Ok(hooks)
}

// each owner swaps its name for a build call: presidio B10415; vector_store_pre_call_hook stays unavailable (B8742)
pub fn hook_for(
    name: HookName,
    args: HookArgs<'_>,
    state: &Arc<ServerState>,
) -> Result<Option<Arc<dyn ProxyCallback>>, HookError> {
    let limiters = &state.callback_loggers.limiters;
    match name {
        // a CustomPromptManagement with no proxy hook: B8747's prompt factory serves it
        HookName::AnthropicCacheControlHook => Ok(None),
        HookName::BatchRedisRequests => {
            let hook: Arc<dyn ProxyCallback> = BatchRedisHook::build(state);
            Ok(Some(hook))
        }
        HookName::DynamicRateLimiter => {
            let hook: Arc<dyn ProxyCallback> = limiters.legacy();
            Ok(Some(hook))
        }
        // the logger resolver hands out this same build for the token accounting
        HookName::DynamicRateLimiterV3 => {
            let hook: Arc<dyn ProxyCallback> = limiters.v3();
            Ok(Some(hook))
        }
        // the arm reads litellm_settings.azure_content_safety_params, never its HookArgs
        HookName::AzureContentSafety => {
            let hook: Arc<dyn ProxyCallback> = azure_content_safety::build(state)?;
            Ok(Some(hook))
        }
        // the arm reads litellm_settings.prompt_injection_params, never its HookArgs
        HookName::DetectPromptInjection => {
            let hook: Arc<dyn ProxyCallback> = prompt_injection::build(state)?;
            Ok(Some(hook))
        }
        // callback_settings.lakera_prompt_injection, or the callback_args of the legacy item that lists it
        HookName::LakeraPromptInjection => {
            let hook: Arc<dyn ProxyCallback> = lakera::build(state, args)?;
            Ok(Some(hook))
        }
        // AporiaGuardrail() is built without params, so the arm never reads its HookArgs
        HookName::AporiaPromptInjection => {
            let hook: Arc<dyn ProxyCallback> = aporia::build(state)?;
            Ok(Some(hook))
        }
        HookName::BatchRedisRequests => Ok(Some(BatchRedisHook::build(state))),
        HookName::VectorStorePreCallHook | HookName::Presidio => {
            Err(HookError::from(RegistryError::UnavailableAdapter {
                name: <&str>::from(name).to_owned(),
            }))
        }
    }
}
