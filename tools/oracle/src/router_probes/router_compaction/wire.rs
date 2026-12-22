use betterlite_models::decisions::Json;
use betterlite_router::router_predicates::JsonMap;
use serde::{Deserialize, Serialize};
use serde_json::Number;

// an armed chat call routed to one target deployment with one compactor group, or reject_recursive_compactor when recursive
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    pub(super) recursive: bool,
    pub(super) model: String,
    pub(super) messages: Vec<Json>,
    pub(super) extra: JsonMap,
    pub(super) target_window: i64,
    pub(super) target_output: i64,
    pub(super) compactor_model: String,
    pub(super) compactor_window: i64,
    pub(super) compactor_output: i64,
    pub(super) native: Vec<String>,
    pub(super) summary: Option<String>,
    pub(super) trigger_ratio: Number,
    pub(super) max_tokens: i64,
    pub(super) timeout_seconds: Number,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Ok,
    BadRequest,
    ContextWindowExceeded,
    Timeout,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reply {
    pub(super) outcome: Outcome,
    pub(super) messages: Option<Json>,
    pub(super) reason: Option<String>,
    pub(super) summary_metadata: Option<Json>,
}
