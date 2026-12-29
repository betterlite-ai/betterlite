use std::sync::{Arc, Mutex, PoisonError, RwLock};

use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::types::Config;
use betterlite_env::number;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::source::CatalogStore;
use betterlite_reporting::safe_proxy_config::ConfigValue;
use betterlite_router_ports::proxy_router::error::ProxyRouterError;
use betterlite_router_ports::proxy_router::model_info::RouterMetadata;
use betterlite_router_ports::proxy_router::parts::RouterParts;
use betterlite_server_management::model_reconcile_lock::ModelReconcileLock;
use serde_json::Number;

use super::router::ProxyRouter;
use crate::routing::routing_budgets::Slot;

// Only RouterHandle::install may fill the slot, so a database load cannot replace a configured router.
#[derive(Debug, Default)]
pub struct RouterSlot {
    held: RwLock<Option<Arc<ProxyRouter>>>,
    model_cost: Mutex<Option<Arc<CatalogStore>>>,
}

#[derive(Debug, Default)]
pub struct RouterHandle {
    pub budgets: Arc<Slot>,
    pub slot: RouterSlot,
    pub reconcile_lock: ModelReconcileLock,
}

impl From<Arc<CatalogStore>> for RouterHandle {
    fn from(model_cost: Arc<CatalogStore>) -> Self {
        Self {
            budgets: Arc::default(),
            slot: RouterSlot {
                held: RwLock::default(),
                model_cost: Mutex::new(Some(model_cost)),
            },
            reconcile_lock: ModelReconcileLock::default(),
        }
    }
}

impl RouterHandle {
    #[must_use]
    pub fn new(router: Option<ProxyRouter>) -> Self {
        Self {
            budgets: Arc::default(),
            reconcile_lock: ModelReconcileLock::default(),
            slot: RouterSlot {
                held: RwLock::new(router.map(Arc::new)),
                model_cost: Mutex::default(),
            },
        }
    }

    #[must_use]
    pub fn cost_store(&self) -> Arc<CatalogStore> {
        if let Some(router) = self.get() {
            return Arc::clone(&router.lookup.model_cost);
        }
        let mut held = self
            .slot
            .model_cost
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        Arc::clone(held.get_or_insert_with(|| Arc::new(CatalogStore::bundled())))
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
        // A reload between construction and installation saw an empty slot.
        let current = router.lookup.model_cost.load();
        if !Arc::ptr_eq(&current, &router.lookup_snapshot)
            && let Err(error) = router.follow(&current)
        {
            tracing::error!(%error, "could not catch up with the catalog during installation");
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
        let router =
            ProxyRouter::build_over(parts, self.cost_store(), RouterMetadata::CostMapOnly)?;
        Ok(self.install(router))
    }
}

pub(crate) fn restore_chat_params(parts: &mut RouterParts, config: &Config) {
    let declarations = &config.sections.deployment_construction.deployments;
    for (index, entry) in parts.entries.iter_mut().enumerate() {
        if let Some(flag) = declarations.get(index).and_then(|row| row.db_model) {
            entry
                .model_info
                .insert("db_model".to_owned(), Json::Bool(flag));
        }
        if let Some(loaded) = chat_params(config, index) {
            entry.litellm_params = loaded;
        }
    }
}

pub(crate) fn chat_params(config: &Config, index: usize) -> Option<JsonObject> {
    let identity = &config.sections.deployment_identity;
    let mut params = identity.loaded_params(&config.document, index)?;
    for (name, value) in &mut params {
        let Json::Text(text) = value else { continue };
        let numeric = match name.as_str() {
            "timeout" | "stream_timeout" => number(name, text).ok()?.and_then(Number::from_f64),
            "rpm" | "tpm" | "weight" | "max_retries" => {
                number::<u32>(name, text).ok()?.map(Number::from)
            }
            "itpm" | "otpm" => number::<i64>(name, text).ok()?.map(Number::from),
            _ => continue,
        };
        *value = numeric.map_or(Json::Null, Json::Number);
    }
    let ConfigValue::List(rows) = config.document.values.get("model_list")? else {
        return None;
    };
    let ConfigValue::Object(row) = rows.get(index)? else {
        return None;
    };
    for limit in ["rpm", "tpm"] {
        if matches!(params.get(limit), None | Some(Json::Null))
            && let Some(ConfigValue::Number(count)) = row.get(limit)
        {
            params.insert(limit.to_owned(), Json::Number(count.clone()));
        }
    }
    Some(params)
}
