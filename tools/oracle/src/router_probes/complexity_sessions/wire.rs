use std::collections::BTreeMap;

use betterlite_models::decisions::Json;
use betterlite_router::complexity_scoring::decision::RoutingDecision;
use betterlite_router::router_predicates::JsonMap;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

// one probe run: the session configuration, the tiers, the pins already stored and every turn
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Input {
    #[serde(default)]
    pub classification_mode: Option<String>,
    #[serde(default)]
    pub session_affinity: Option<bool>,
    #[serde(default)]
    pub plugins: bool,
    #[serde(default)]
    pub plan_mode_min_tier: Option<String>,
    #[serde(default)]
    pub tiers: IndexMap<String, TierValue>,
    #[serde(default)]
    pub pins: BTreeMap<String, Json>,
    #[serde(default)]
    pub expired_pins: Vec<String>,
    #[serde(default)]
    pub steps: Vec<StepInput>,
}

// one configured tier: a bare model name is picked without a draw, a list is chosen from
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub(super) enum TierValue {
    Single(String),
    Pool(Vec<String>),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct StepInput {
    #[serde(default)]
    pub messages: Vec<MessageInput>,
    #[serde(default)]
    pub request_kwargs: JsonMap,
    #[serde(default)]
    pub classified: Option<ClassifiedInput>,
    #[serde(default)]
    pub cancel_writes: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct MessageInput {
    pub role: String,
    pub content: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ClassifiedInput {
    pub model: String,
    #[serde(default)]
    pub decision: JsonMap,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Output {
    pub steps: Vec<StepOutput>,
    pub cache: Vec<CacheEntry>,
    pub classifier_calls: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct StepOutput {
    pub model: Option<String>,
    pub decision: Option<RoutingDecision>,
    pub session_affinity_ttl_seconds: Option<u32>,
    pub litellm_params: Option<JsonMap>,
    pub writes: Vec<CacheWrite>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct CacheWrite {
    pub key: String,
    pub value: Json,
    pub ttl: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct CacheEntry {
    pub key: String,
    pub value: Json,
}
