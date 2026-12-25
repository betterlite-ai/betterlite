use std::collections::BTreeMap;

use betterlite_config::sections::tier_definitions::TierPool as WireTierPool;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::ChatMessage;
use betterlite_router::complexity_scoring::decision::RoutingDecision;
use betterlite_router::router_predicates::JsonMap;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

// the two gates the hook applies after a complexity placement
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum GateKind {
    Modality,
    Health,
}

// one Router model_list row: the group it serves, its provider model and what it declares about images
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DeploymentInput {
    pub group: String,
    pub model: Option<String>,
    pub supports_vision: Option<bool>,
}

// one _RequestContextFit window fact: a declared window, and whether any deployment hides one
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct WindowInput {
    pub window: Option<u64>,
    pub has_unknown: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct FitInput {
    pub facts: BTreeMap<String, WindowInput>,
    pub needed: Option<u64>,
}

// the routed response the gate starts from, minus the fields no gate reads
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ResponseInput {
    pub model: String,
    pub routing_decision: Option<RoutingDecision>,
    pub session_affinity_ttl_seconds: Option<u32>,
}

// a gate flag the case sends as a bare bool; the newtype keeps three bools out of one bool-counted struct
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub(super) struct GateFlag(pub(super) bool);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Input {
    pub gate: GateKind,
    pub modality_routing: GateFlag,
    pub modality_pin_override: GateFlag,
    pub plugins: GateFlag,
    pub plan_mode_min_tier: Option<String>,
    pub tiers: IndexMap<String, WireTierPool>,
    pub default_model: Option<String>,
    pub deployments: Vec<DeploymentInput>,
    pub vision: BTreeMap<String, bool>,
    pub resolved: Vec<ChatMessage>,
    #[serde(rename = "native_input")]
    pub native: Option<Json>,
    pub request_kwargs: JsonMap,
    pub fit: FitInput,
    pub response: ResponseInput,
    pub answers: BTreeMap<String, String>,
}

// one async_get_healthy_deployments call the gate made, with the copy of the routing bookkeeping it saw
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ProbeRecord {
    pub group: String,
    pub health_check_probe: bool,
    pub messages: Option<usize>,
    pub native_input: Option<Json>,
    pub request_kwargs: JsonMap,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ErrorOutput {
    pub status_code: u16,
    pub error_type: String,
    pub code: Option<String>,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Output {
    pub model: String,
    pub routing_decision: Option<RoutingDecision>,
    pub session_affinity_ttl_seconds: Option<u32>,
    pub litellm_params: Option<JsonMap>,
    pub request_kwargs: JsonMap,
    pub probes: Vec<ProbeRecord>,
    pub error: Option<ErrorOutput>,
}
