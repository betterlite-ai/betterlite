use std::sync::{Arc, PoisonError};

use crate::guardrails::callback_caps::traits::ProxyCallback;
use crate::guardrails::pre_call_hook::prompt::PromptTemplates;
use crate::proxy_logging::ports::{ProxyHooks, RequestStatusWriter};
use crate::proxy_logging::state::{
    CallbackEntry, GuardrailCallbackSource, GuardrailOnlyCallback, ProxyCallbackSource,
    ProxyLogging,
};

pub fn add_guardrail_callbacks(logging: &ProxyLogging, source: Arc<dyn GuardrailCallbackSource>) {
    logging
        .guardrail_sources
        .write()
        .unwrap_or_else(PoisonError::into_inner)
        .push(source);
}

pub fn add_proxy_callbacks(logging: &ProxyLogging, source: Arc<dyn ProxyCallbackSource>) {
    logging
        .proxy_callback_sources
        .write()
        .unwrap_or_else(PoisonError::into_inner)
        .push(source);
}

pub async fn callbacks(logging: &ProxyLogging) -> Vec<Arc<dyn ProxyCallback>> {
    let mut listed: Vec<Arc<dyn ProxyCallback>> = logging
        .callbacks
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .filter_map(|entry| match entry {
            CallbackEntry::Named(_) => None,
            CallbackEntry::Built(callback) => Some(Arc::clone(callback)),
        })
        .collect();
    let guardrails = logging
        .guardrail_sources
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    for source in guardrails {
        for guardrail in source.callbacks().await {
            listed.push(Arc::new(GuardrailOnlyCallback { guardrail }));
        }
    }
    let proxies = logging
        .proxy_callback_sources
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    for source in proxies {
        listed.extend(source.callbacks().await);
    }
    listed
}

pub fn install_hooks_service(logging: &ProxyLogging, hooks: Arc<dyn ProxyHooks>) {
    logging
        .hooks
        .write()
        .unwrap_or_else(PoisonError::into_inner)
        .replace(hooks);
}

// B8395's alerts service goes in once the composition has built it
pub fn install_request_status_writer(logging: &ProxyLogging, writer: Arc<dyn RequestStatusWriter>) {
    logging
        .request_status_writer
        .write()
        .unwrap_or_else(PoisonError::into_inner)
        .replace(writer);
}

#[must_use]
pub fn installed_hooks(logging: &ProxyLogging) -> Option<Arc<dyn ProxyHooks>> {
    let stored = logging.hooks.read().unwrap_or_else(PoisonError::into_inner);
    stored.clone()
}

// B4058's registry adapter loads after callback initialization, so the installed hooks take it late
pub fn set_prompt_templates(logging: &ProxyLogging, templates: Arc<dyn PromptTemplates>) {
    let Some(hooks) = installed_hooks(logging) else {
        return;
    };
    hooks.set_prompt_templates(templates);
}

#[must_use]
pub fn get_proxy_hook(logging: &ProxyLogging, name: &str) -> Option<Arc<dyn ProxyCallback>> {
    let mapping = &logging.proxy_hook_mapping;
    let stored = mapping.read().unwrap_or_else(PoisonError::into_inner);
    stored.get(name).map(Arc::clone)
}
