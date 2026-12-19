use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::ChatMessage;
use betterlite_router::affinity_claims::AffinityClaims;
use betterlite_router::affinity_claims::local::LocalPins;
use betterlite_router::cache_cost_routing::PreRoutingResponse;
use betterlite_router::complexity_sessions::error::SessionCacheError;
use betterlite_router::complexity_sessions::ports::{
    CacheAdjust, CacheAdjustRequest, ClassifyRequest, ClassifyRoute, GateRequest, ResponseGates,
    SessionPinCache,
};
use betterlite_router::context_placement::error::PlacementError;
use betterlite_router::context_placement::facts::{ModelLimitKey, RouterModelInfo};
use betterlite_router::context_placement::request::RequestCounter;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::routing_value_store::StoreSettings;
use betterlite_router::tier_definitions::model::{TierModelEntry, TierPool, TierSet};
use indexmap::IndexMap;

use super::super::wire::{CacheEntry, CacheWrite, TierValue};
use crate::router_probes::error::OperationError;

// the world's configured tiers, each pool shaped as the session router picks from it
pub(super) fn tier_set(tiers: &IndexMap<String, TierValue>) -> TierSet {
    TierSet {
        definitions: None,
        pools: tiers
            .iter()
            .map(|(name, value)| (name.clone(), tier_pool(value)))
            .collect(),
        labels: BTreeMap::new(),
        non_reasoning: false,
        fallback: None,
    }
}

fn tier_pool(value: &TierValue) -> TierPool {
    match value {
        TierValue::Single(model) => TierPool::Single(tier_entry(model)),
        TierValue::Pool(models) => {
            TierPool::Pool(models.iter().map(|model| tier_entry(model)).collect())
        }
    }
}

fn tier_entry(model: &str) -> TierModelEntry {
    TierModelEntry {
        model_name: model.to_owned(),
        params: IndexMap::new(),
    }
}

// the pin store B372 backs, empty and with no clock behind it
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

struct Entry {
    value: Json,
    expired: bool,
}

// a router cache holding the seeded pins and the writes of every earlier step
pub(super) struct ProbeCache {
    entries: Mutex<BTreeMap<String, Entry>>,
    pub(super) writes: Mutex<Vec<CacheWrite>>,
    pub(super) cancelled: AtomicBool,
}

impl ProbeCache {
    pub(super) fn new(pins: &BTreeMap<String, Json>, expired: &[String]) -> Self {
        let entries = pins
            .iter()
            .map(|(key, value)| {
                (
                    key.clone(),
                    Entry {
                        value: value.clone(),
                        expired: expired.contains(key),
                    },
                )
            })
            .collect();
        Self {
            entries: Mutex::new(entries),
            writes: Mutex::new(Vec::new()),
            cancelled: AtomicBool::new(false),
        }
    }

    pub(super) fn snapshot(&self) -> Vec<CacheEntry> {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|(key, entry)| CacheEntry {
                key: key.clone(),
                value: entry.value.clone(),
            })
            .collect()
    }
}

#[async_trait]
impl SessionPinCache for ProbeCache {
    async fn get(&self, key: &str) -> Result<Option<Json>, SessionCacheError> {
        Ok(self
            .entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(key)
            .filter(|entry| !entry.expired)
            .map(|entry| entry.value.clone()))
    }

    async fn set(&self, key: &str, value: Json, ttl_seconds: u32) -> Result<(), SessionCacheError> {
        if self.cancelled.load(Ordering::SeqCst) {
            return Err(SessionCacheError::WriteCancelled);
        }
        self.writes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(CacheWrite {
                key: key.to_owned(),
                value: value.clone(),
                ttl: ttl_seconds,
            });
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(
                key.to_owned(),
                Entry {
                    value,
                    expired: false,
                },
            );
        Ok(())
    }
}

// the classifier B366 will compose, canned per step so the probe records whether it was asked
pub(super) struct ProbeClassifier {
    pub(super) response: Mutex<Option<PreRoutingResponse>>,
    pub(super) calls: AtomicUsize,
}

impl ProbeClassifier {
    pub(super) const fn new() -> Self {
        Self {
            response: Mutex::new(None),
            calls: AtomicUsize::new(0),
        }
    }
}

#[async_trait]
impl ClassifyRoute for ProbeClassifier {
    async fn classify_route(&self, _request: ClassifyRequest<'_>) -> Option<PreRoutingResponse> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.response
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

// the prompt-cache and modality/health gates belong to other tasks; this probe passes their answers through
pub(super) struct Identity;

#[async_trait]
impl CacheAdjust for Identity {
    async fn adjust(&self, request: CacheAdjustRequest<'_>) -> Option<PreRoutingResponse> {
        request.response
    }
}

#[async_trait]
impl ResponseGates for Identity {
    async fn gate(
        &self,
        response: PreRoutingResponse,
        _request: GateRequest<'_>,
    ) -> PreRoutingResponse {
        response
    }
}

pub(super) static IDENTITY: Identity = Identity;

pub(super) struct NoLimits;

impl RouterModelInfo for NoLimits {
    fn limit(
        &self,
        _group: &str,
        _deployment: &DeploymentSpec,
        _key: ModelLimitKey,
    ) -> Option<u64> {
        None
    }
}

pub(super) struct NoCounter;

#[async_trait]
impl RequestCounter for NoCounter {
    async fn count(&self, _messages: &[ChatMessage], _text: &str) -> Result<u64, PlacementError> {
        Ok(0)
    }
}
