use std::sync::{Arc, PoisonError, RwLock};

use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::types::Config;
use betterlite_models::decisions::Json;
use betterlite_router_ports::proxy_router::error::ProxyRouterError;
use betterlite_router_ports::proxy_router::parts::RouterParts;

use super::router::ProxyRouter;
use crate::routing::routing_budgets::Slot;

// Only RouterHandle::install may fill the slot, so a database load cannot replace a configured router.
#[derive(Debug, Default)]
pub struct RouterSlot {
    held: RwLock<Option<Arc<ProxyRouter>>>,
}

#[derive(Debug, Default)]
pub struct RouterHandle {
    pub budgets: Arc<Slot>,
    pub slot: RouterSlot,
}

impl RouterHandle {
    #[must_use]
    pub fn new(router: Option<ProxyRouter>) -> Self {
        Self {
            budgets: Arc::default(),
            slot: RouterSlot {
                held: RwLock::new(router.map(Arc::new)),
            },
        }
    }

    #[must_use]
    pub fn get(&self) -> Option<Arc<ProxyRouter>> {
        let held = self
            .slot
            .held
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        let router = held.clone();
        drop(held);
        router
    }

    // The database sync installs a router only while the handle is empty, so a loaded config always wins.
    #[must_use]
    pub fn install(&self, router: ProxyRouter) -> bool {
        let mut held = self
            .slot
            .held
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        if held.is_some() {
            return false;
        }
        *held = Some(Arc::new(router));
        true
    }

    // RouterParts::from_config drops the deployment default limits, so the auth limit section supplies them by model_list position.
    pub fn install_from_config(
        &self,
        config: &Config,
        cache_enabled: bool,
        construction: RouterConstruction,
    ) -> Result<bool, ProxyRouterError> {
        let mut parts = RouterParts::from_config(config, cache_enabled, construction);
        restore_chat_params(&mut parts, config);
        let limits = &config.sections.auth_limit_inputs.deployments;
        for (entry, declared) in parts.entries.iter_mut().zip(limits) {
            if let Some(value) = &declared.default_api_key_rpm_limit {
                entry
                    .litellm_params
                    .insert("default_api_key_rpm_limit".to_owned(), value.clone());
            }
            if let Some(value) = &declared.default_api_key_tpm_limit {
                entry
                    .litellm_params
                    .insert("default_api_key_tpm_limit".to_owned(), value.clone());
            }
        }
        let router = ProxyRouter::build(parts)?;
        Ok(self.install(router))
    }
}

// The typed router projection omits these fields, which can be the only difference between rows.
pub(crate) fn restore_chat_params(parts: &mut RouterParts, config: &Config) {
    let identity = &config.sections.deployment_identity;
    let declarations = &config.sections.deployment_construction.deployments;
    for (index, entry) in parts.entries.iter_mut().enumerate() {
        if let Some(flag) = declarations.get(index).and_then(|row| row.db_model) {
            entry
                .model_info
                .insert("db_model".to_owned(), Json::Bool(flag));
        }
        let Some(mut loaded) = identity.loaded_params(&config.document, index) else {
            continue;
        };
        for key in ["request_timeout", "mock_response", "mock_timeout"] {
            if let Some(value) = loaded.shift_remove(key) {
                entry.litellm_params.insert(key.to_owned(), value);
            }
        }
    }
}
