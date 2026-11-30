use std::sync::{Arc, PoisonError};

use crate::guardrails::callback_caps::traits::ProxyCallback;
use crate::guardrails::pre_call_hook::prompt::PromptTemplates;
use crate::proxy_logging::ports::{ProxyHooks, RequestStatusWriter};
use crate::proxy_logging::state::{
    CallbackEntry, GuardrailCallbackSource, GuardrailOnlyCallback, ProxyCallbackSource,
    ProxyLogging,
};

impl ProxyLogging {
    pub fn add_guardrail_callbacks(&self, source: Arc<dyn GuardrailCallbackSource>) {
        self.guardrail_sources
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .push(source);
    }

    pub fn add_proxy_callbacks(&self, source: Arc<dyn ProxyCallbackSource>) {
        self.proxy_callback_sources
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .push(source);
    }

    pub async fn callbacks(&self) -> Vec<Arc<dyn ProxyCallback>> {
        let mut listed: Vec<Arc<dyn ProxyCallback>> = self
            .callbacks
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .filter_map(|entry| match entry {
                CallbackEntry::Named(_) => None,
                CallbackEntry::Built(callback) => Some(Arc::clone(callback)),
            })
            .collect();
        let guardrails = self
            .guardrail_sources
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        for source in guardrails {
            for guardrail in source.callbacks().await {
                let callback: Arc<dyn ProxyCallback> =
                    Arc::new(GuardrailOnlyCallback { guardrail });
                listed.push(callback);
            }
        }
        let proxies = self
            .proxy_callback_sources
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        for source in proxies {
            listed.extend(source.callbacks().await);
        }
        listed
    }

    pub fn install_hooks_service(&self, hooks: Arc<dyn ProxyHooks>) {
        self.hooks
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .replace(hooks);
    }

    // B8395's alerts service goes in once the composition has built it
    pub fn install_request_status_writer(&self, writer: Arc<dyn RequestStatusWriter>) {
        self.request_status_writer
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .replace(writer);
    }

    #[must_use]
    pub fn installed_hooks(&self) -> Option<Arc<dyn ProxyHooks>> {
        self.hooks
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    // B4058's registry adapter loads after callback initialization, so the installed hooks take it late
    pub fn set_prompt_templates(&self, templates: Arc<dyn PromptTemplates>) {
        let Some(hooks) = self.installed_hooks() else {
            return;
        };
        hooks.set_prompt_templates(templates);
    }

    #[must_use]
    pub fn get_proxy_hook(&self, name: &str) -> Option<Arc<dyn ProxyCallback>> {
        self.proxy_hook_mapping
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(name)
            .map(Arc::clone)
    }
}
