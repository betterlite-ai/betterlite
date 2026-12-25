pub mod batch_redis;
pub mod names;
mod tests;

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::sections::guardrail_identity::item::{CallbackArgs, GuardrailValue};
use betterlite_config::types::Config;
use betterlite_guardrails::guardrail_startup::legacy::plan_legacy_callbacks;
use betterlite_logging::registry::error::RegistryError;

use crate::app::callbacks::prometheus_hook::proxy_hook::PrometheusProxyHook;
use crate::guardrails::callback_caps::traits::ProxyCallback;
use crate::state::ServerState;
use batch_redis::BatchRedisHook;
use names::HookName;

// the args map named after the hook in its path, None when that path has none
pub type HookArgs<'args> = Option<&'args BTreeMap<String, GuardrailValue>>;
// None is a name that registers no proxy hook, such as the cache hook the prompt factory serves
pub type HookBuilder<'build> = dyn FnMut(HookName, HookArgs<'_>) -> Result<Option<Arc<dyn ProxyCallback>>, RegistryError>
    + 'build;
type NamedHook = (String, Arc<dyn ProxyCallback>);

// the hooks of litellm_settings.callbacks, then those of the legacy guardrail plan, which LiteLLM appends after them
pub fn configured(
    config: &Config,
    build: &mut HookBuilder<'_>,
) -> Result<Vec<NamedHook>, RegistryError> {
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
                | HookName::VectorStorePreCallHook
                | HookName::Prometheus)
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
) -> Result<Vec<NamedHook>, RegistryError> {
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

// each owner swaps its name for a build call: the limiters and vector_store_pre_call_hook B8749, detect_prompt_injection B8850, azure_content_safety B106, lakera and aporia B107, presidio B10415
pub fn hook_for(
    name: HookName,
    _args: HookArgs<'_>,
    state: &ServerState,
) -> Result<Option<Arc<dyn ProxyCallback>>, RegistryError> {
    match name {
        // a CustomPromptManagement with no proxy hook: B8747's prompt factory serves it
        HookName::AnthropicCacheControlHook => Ok(None),
        // the logger B8655 resolves for the same name, so both write one set of collectors
        HookName::Prometheus => Ok(state
            .callback_loggers
            .prometheus()
            .map(|hooks| -> Arc<dyn ProxyCallback> { Arc::new(PrometheusProxyHook { hooks }) })),
        HookName::BatchRedisRequests => Ok(Some(BatchRedisHook::build(state))),
        HookName::DynamicRateLimiter
        | HookName::DynamicRateLimiterV3
        | HookName::VectorStorePreCallHook
        | HookName::DetectPromptInjection
        | HookName::AzureContentSafety
        | HookName::LakeraPromptInjection
        | HookName::AporiaPromptInjection
        | HookName::Presidio => Err(RegistryError::UnavailableAdapter {
            name: <&str>::from(name).to_owned(),
        }),
    }
}
