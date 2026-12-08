use std::collections::{BTreeMap, BTreeSet};

use betterlite_logging::fields::payload::StandardLoggingPayload;
use betterlite_models::decisions::Json;
use betterlite_server_inference::shadow_eval_job_loading::jobs::{
    ActiveShadowEvalJob, ShadowEvalDirection,
};
use chrono::{DateTime, Utc};
use indexmap::IndexMap;
use rust_decimal::Decimal;
use serde::Deserialize;

// One success event through the hook: the call details it reads, the payload it targets, the response
// it samples, and the scripted state of every dependency
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    #[serde(default)]
    pub(crate) call_details: IndexMap<String, Json>,
    pub(crate) payload: Box<StandardLoggingPayload>,
    pub(crate) response: Json,
    #[serde(default)]
    pub(crate) message_logging_redacted: bool,
    #[serde(default)]
    pub(crate) snapshot: Option<SnapshotInput>,
    #[serde(default)]
    pub(crate) jobs: Vec<JobInput>,
    #[serde(default)]
    pub(crate) model_group_alias: Option<BTreeMap<String, String>>,
    #[serde(default)]
    pub(crate) in_flight: usize,
    #[serde(default)]
    pub(crate) job_starts: BTreeMap<String, i64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SnapshotInput {
    pub(crate) body: IndexMap<String, Json>,
    pub(crate) metadata: IndexMap<String, Json>,
}

// A job row with the target it hangs under; the fields are ActiveShadowEvalJob's own
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct JobInput {
    pub(crate) target_type: String,
    pub(crate) target_id: String,
    pub(crate) id: String,
    pub(crate) router_name: String,
    #[serde(default)]
    pub(crate) arm_router_names: Vec<String>,
    #[serde(default)]
    pub(crate) models: BTreeSet<String>,
    pub(crate) direction: ShadowEvalDirection,
    #[serde(default)]
    pub(crate) baseline_model: Option<String>,
    pub(crate) shadow_percentage: f64,
    pub(crate) judge_model: String,
    pub(crate) max_turns: i64,
    #[serde(default)]
    pub(crate) max_budget: Option<Decimal>,
    pub(crate) ends_at: DateTime<Utc>,
    #[serde(default)]
    pub(crate) attempts: i64,
    #[serde(default)]
    pub(crate) spend: Decimal,
}

impl JobInput {
    pub(crate) fn active(&self) -> ActiveShadowEvalJob {
        ActiveShadowEvalJob {
            id: self.id.clone(),
            router_name: self.router_name.clone(),
            arm_router_names: self.arm_router_names.clone(),
            models: self.models.clone(),
            direction: self.direction,
            baseline_model: self.baseline_model.clone(),
            shadow_percentage: self.shadow_percentage,
            judge_model: self.judge_model.clone(),
            max_turns: self.max_turns,
            max_budget: self.max_budget,
            ends_at: self.ends_at,
            attempts: self.attempts,
            spend: self.spend,
        }
    }
}
