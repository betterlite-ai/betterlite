use std::sync::{Arc, PoisonError};

use betterlite_core::cost::prompt_cache_scenarios::prompt_cache_prediction::{
    CallbackKind, LoggerTransforms, RequestHook,
};

use crate::proxy_logging::state::{ProxyLogging, listed_callbacks};
use crate::state::sdk_callbacks::Slot as SdkCallbacks;

// has_request_transforms' loggers: a custom proxy callback or an SDK hook that may rewrite the prompt before the call
pub(crate) fn request_transforms(
    logging: &ProxyLogging,
    sdk: &SdkCallbacks,
) -> Vec<LoggerTransforms<'static>> {
    let builtin = logging
        .proxy_hook_mapping
        .read()
        .unwrap_or_else(PoisonError::into_inner);
    let limiter = logging.limiter.get().map(|set| &set.callbacks.proxy_hook);
    let custom = |hooks: &'static [RequestHook]| LoggerTransforms {
        kind: CallbackKind::Custom,
        overridden_hooks: hooks,
    };
    let mut transforms = Vec::new();
    if listed_callbacks(logging).iter().any(|callback| {
        callback.overrides().request.pre_call
            && !builtin
                .values()
                .chain(limiter)
                .any(|hook| Arc::ptr_eq(callback, hook))
    }) {
        transforms.push(custom(&[RequestHook::Call]));
    }
    drop(builtin);
    if let Ok(callbacks) = sdk.snapshot() {
        if !callbacks.pre_request_hooks().is_empty() {
            transforms.push(custom(&[RequestHook::Request]));
        }
        if !callbacks.deployment_hooks().is_empty() {
            transforms.push(custom(&[RequestHook::DeploymentCall]));
        }
    }
    transforms
}
