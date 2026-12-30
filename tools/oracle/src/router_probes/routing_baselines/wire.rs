use std::collections::BTreeMap;

use betterlite_models::baseline_history::model::{BaselineObservation, Outcome};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::routing_baselines::collector::{BaselineLog, CapturedObservation};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive as _;
use serde::{Deserialize, Serialize};

pub(super) const SCOPE_PREFIX: &str = "autorouter-baseline:v3:";
const MILLIS_PER_SECOND: i64 = 1_000;

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Input {
    pub(super) caller_hash: String,
    pub(super) request_id: String,
    #[serde(default)]
    pub(super) catalog: BTreeMap<String, JsonObject>,
    #[serde(default)]
    pub(super) deployments: Vec<DeploymentInput>,
    #[serde(default)]
    pub(super) tiers: BTreeMap<String, Vec<String>>,
    pub(super) route: Option<RouteInput>,
    #[serde(default)]
    pub(super) steps: Vec<StepInput>,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DeploymentInput {
    pub(super) model_name: String,
    pub(super) model: String,
    pub(super) id: Option<String>,
    pub(super) api_key: Option<String>,
    pub(super) api_base: Option<String>,
    pub(super) custom_llm_provider: Option<String>,
    pub(super) base_model: Option<String>,
    pub(super) info_base_model: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RouteInput {
    pub(super) router_name: String,
    pub(super) baseline_model: String,
    pub(super) baseline_deployment_id: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum StepKind {
    Select,
    Retry,
    Finish,
    Invalidate,
}

// A bool on the step wire; the newtype keeps clippy::struct_excessive_bools off the step record
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
#[serde(transparent)]
pub(super) struct StepFlag(pub(super) bool);

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct StepInput {
    pub(super) kind: StepKind,
    pub(super) status_code: u16,
    pub(super) provider: String,
    pub(super) body: String,
    #[serde(default)]
    pub(super) now_millis: i64,
    #[serde(default)]
    pub(super) started_millis: i64,
    #[serde(default)]
    pub(super) completion_millis: i64,
    pub(super) session: Option<String>,
    #[serde(default)]
    pub(super) stream: StepFlag,
    #[serde(default)]
    pub(super) complete_stream: StepFlag,
    #[serde(default)]
    pub(super) cache_hit: StepFlag,
    pub(super) router_model_id: Option<String>,
    #[serde(default)]
    pub(super) prompt_tokens: i64,
    #[serde(default)]
    pub(super) completion_tokens: i64,
    #[serde(default)]
    pub(super) reason: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Output {
    pub(super) baseline: Option<BaselineView>,
    pub(super) steps: Vec<StepView>,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct BaselineView {
    pub(super) model: String,
    pub(super) deployment_id: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct StepView {
    pub(super) capture: Option<CaptureView>,
    pub(super) observation: Option<ObservationView>,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CaptureView {
    pub(super) scope_prefix: bool,
    pub(super) scope_length: usize,
    pub(super) api_key: String,
    pub(super) session_id: String,
    pub(super) router_name: String,
    pub(super) baseline_model: String,
    pub(super) model: String,
    pub(super) prices_key: Option<String>,
    pub(super) observation: ObservationView,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ObservationView {
    pub(super) request_id: String,
    pub(super) started_millis: i64,
    pub(super) available_millis: i64,
    pub(super) outcome: String,
    pub(super) baseline_equivalent: bool,
    pub(super) minimum_cache_tokens: i64,
    pub(super) reason: Option<String>,
    pub(super) prompt_tokens: Option<i64>,
    pub(super) plan_total_tokens: Option<i64>,
    pub(super) plan_prefix_tokens: Vec<i64>,
}

pub(super) fn seconds(millis: i64) -> f64 {
    Decimal::from(millis)
        .checked_div(Decimal::from(MILLIS_PER_SECOND))
        .and_then(|value| value.to_f64())
        .unwrap_or_default()
}

fn millis(at: f64) -> i64 {
    Decimal::from_f64_retain(at)
        .and_then(|value| value.checked_mul(Decimal::from(MILLIS_PER_SECOND)))
        .map(|value| value.round())
        .and_then(|value| value.to_i64())
        .unwrap_or_default()
}

const fn outcome_name(outcome: Outcome) -> &'static str {
    match outcome {
        Outcome::Complete => "complete",
        Outcome::Uncertain => "uncertain",
        Outcome::ResponseCache => "response_cache",
    }
}

fn observation_view(observation: &BaselineObservation) -> ObservationView {
    ObservationView {
        request_id: observation.request_id.clone(),
        started_millis: millis(observation.started_at),
        available_millis: millis(observation.available_at),
        outcome: outcome_name(observation.outcome).to_owned(),
        baseline_equivalent: observation.baseline_equivalent,
        minimum_cache_tokens: observation.minimum_cache_tokens,
        reason: observation.reason.clone(),
        prompt_tokens: observation.usage.as_ref().map(|usage| usage.prompt_tokens),
        plan_total_tokens: observation.plan.as_ref().map(|plan| plan.total_tokens),
        plan_prefix_tokens: observation.plan.as_ref().map_or_else(Vec::new, |plan| {
            plan.breakpoints
                .iter()
                .map(|marker| marker.prefix_tokens)
                .collect()
        }),
    }
}

pub(super) fn capture_view(capture: &CapturedObservation) -> CaptureView {
    CaptureView {
        scope_prefix: capture.scope.starts_with(SCOPE_PREFIX),
        scope_length: capture.scope.len(),
        api_key: capture.api_key_hash.clone(),
        session_id: capture.session_id.clone(),
        router_name: capture.router_name.clone(),
        baseline_model: capture.baseline_model.clone(),
        model: capture.model.clone(),
        prices_key: capture
            .prices
            .as_ref()
            .and_then(|prices| match prices.get("key") {
                Some(Json::Text(key)) => Some(key.clone()),
                Some(
                    Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_),
                )
                | None => None,
            }),
        observation: observation_view(&capture.observation),
    }
}

pub(super) fn observed(log: &BaselineLog) -> StepView {
    StepView {
        capture: None,
        observation: log
            .observation
            .as_ref()
            .map(|capture| observation_view(&capture.observation)),
    }
}
