use std::collections::BTreeMap;
use std::fmt::Display;
use std::sync::Arc;

use betterlite_config::sections::tier_definitions::{TierEntry, TierPool as WireTierPool};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::affinity_claims::AffinityClaims;
use betterlite_router::affinity_claims::local::LocalPins;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::context_placement::facts::WindowFacts;
use betterlite_router::context_placement::fit::ContextFit;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::routing_value_store::StoreSettings;
use betterlite_router::tier_definitions::model::{TierModelEntry, TierPool, TierSet};
use indexmap::IndexMap;

use super::wire::{DeploymentInput, FitInput};
use crate::router_probes::error::OperationError;

const BUFFER: f64 = 0.95_f64;

pub(super) fn tier_set(tiers: &IndexMap<String, WireTierPool>) -> TierSet {
    let pools = tiers
        .iter()
        .map(|(name, pool)| (name.clone(), tier_pool(pool)))
        .collect();
    TierSet {
        definitions: None,
        pools,
        labels: BTreeMap::new(),
        non_reasoning: false,
        fallback: None,
    }
}

fn tier_pool(pool: &WireTierPool) -> TierPool {
    match pool {
        WireTierPool::Single(entry) => TierPool::Single(tier_entry(entry)),
        WireTierPool::Pool(entries) => TierPool::Pool(entries.iter().map(tier_entry).collect()),
    }
}

fn tier_entry(entry: &TierEntry) -> TierModelEntry {
    match entry {
        TierEntry::Model(name) => TierModelEntry {
            model_name: name.clone(),
            params: IndexMap::new(),
        },
        TierEntry::Detailed(detailed) => TierModelEntry {
            model_name: detailed.model_name.clone(),
            params: detailed.litellm_params.clone(),
        },
    }
}

pub(super) fn deployments(entries: &[DeploymentInput]) -> DeploymentCatalog {
    let mut catalog = DeploymentCatalog::default();
    for source in entries {
        let model = source.model.clone().unwrap_or_else(|| source.group.clone());
        let mut params = JsonObject::new();
        params.insert("model".to_owned(), Json::Text(model));
        let mut model_info = JsonObject::new();
        if let Some(declared) = source.supports_vision {
            model_info.insert("supports_vision".to_owned(), Json::Bool(declared));
        }
        catalog.push(DeploymentSpec {
            model_name: source.group.clone(),
            litellm_params: params,
            model_info,
            extra: JsonObject::new(),
        });
    }
    catalog
}

pub(super) fn claims() -> Result<AffinityClaims, OperationError> {
    let local = LocalPins::new(
        StoreSettings {
            max_size_in_memory: None,
            default_ttl_seconds: None,
            max_size_per_item: Some(1024_i64),
            loaded_max_size_per_item_kib: 1024_i64,
        },
        Arc::new(|| 0.0_f64),
    )
    .map_err(|error| OperationError::InvalidRequest {
        message: format!("the probe pin store could not start: {error}"),
    })?;
    Ok(AffinityClaims {
        local,
        shared: None,
    })
}

pub(super) fn context_fit(fit: &FitInput) -> ContextFit {
    let facts = fit
        .facts
        .iter()
        .map(|(model, fact)| {
            (
                model.clone(),
                WindowFacts {
                    window: fact.window,
                    has_unknown: fact.has_unknown,
                },
            )
        })
        .collect();
    ContextFit {
        facts,
        needed: fit.needed,
        buffer: BUFFER,
    }
}

pub(super) fn invalid<E>(error: E) -> OperationError
where
    E: Display,
{
    OperationError::InvalidRequest {
        message: error.to_string(),
    }
}
