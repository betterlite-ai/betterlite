use std::collections::{BTreeMap, BTreeSet};

use betterlite_router::model_group_info::group::{Capability, ModelGroupInfo};
use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Function {
    LegacyModelHub,
    ModelHubList,
    ModelHubFacet,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum HealthMode {
    Ok,
    Failure,
}

// Every key is required, so a case spells out the whole request instead of relying on defaults.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    pub(crate) function: Function,
    pub(crate) groups: Option<BTreeMap<String, GroupInput>>,
    pub(crate) public_model_groups: Option<Vec<String>>,
    pub(crate) database: bool,
    pub(crate) health_mode: HealthMode,
    pub(crate) health: Vec<HealthInput>,
    pub(crate) query: String,
    pub(crate) facet: String,
}

// One router record the case seeds: the fields _get_model_group_info copies into a proxy row.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct GroupInput {
    model_group: Option<String>,
    providers: Vec<String>,
    mode: Option<String>,
    max_input_tokens: Option<Decimal>,
    max_output_tokens: Option<Decimal>,
    input_cost_per_token: Option<Decimal>,
    output_cost_per_token: Option<Decimal>,
    input_cost_per_pixel: Option<Decimal>,
    tpm: Option<i64>,
    rpm: Option<i64>,
    itpm: Option<i64>,
    otpm: Option<i64>,
    supports: Vec<String>,
    supports_fast_mode: bool,
    supported_openai_params: Option<Vec<String>>,
}

// One stored health check: model_id keys the legacy map, model_name the v1 page.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct HealthInput {
    pub(crate) model_name: String,
    pub(crate) model_id: Option<String>,
    pub(crate) status: String,
    pub(crate) response_time_ms: Option<f64>,
    pub(crate) checked_at: DateTime<Utc>,
}

#[derive(Serialize)]
pub(crate) struct Answer {
    pub(crate) status: u16,
    pub(crate) content_type: String,
    pub(crate) problem: Option<ProblemAnswer>,
    pub(crate) body: Option<Value>,
}

// Only the fields both sides must agree on: the source's sort problem quotes the rejected names.
#[derive(Deserialize, Serialize)]
pub(crate) struct ProblemAnswer {
    r#type: String,
    title: String,
    status: u16,
    #[serde(default)]
    allowed: Option<Vec<String>>,
}

impl GroupInput {
    pub(crate) fn info(&self, name: &str) -> ModelGroupInfo {
        ModelGroupInfo {
            model_group: self.model_group.clone().unwrap_or_else(|| name.to_owned()),
            providers: self.providers.clone(),
            max_input_tokens: self.max_input_tokens,
            max_output_tokens: self.max_output_tokens,
            input_cost_per_token: self.input_cost_per_token,
            output_cost_per_token: self.output_cost_per_token,
            input_cost_per_pixel: self.input_cost_per_pixel,
            mode: self.mode.clone(),
            tpm: self.tpm,
            rpm: self.rpm,
            itpm: self.itpm,
            otpm: self.otpm,
            capabilities: capabilities(&self.supports),
            supports_fast_mode: self.supports_fast_mode,
            supported_reasoning_efforts: None,
            supported_openai_params: self.supported_openai_params.clone(),
            clientside_auth: None,
        }
    }
}

fn capabilities(names: &[String]) -> BTreeSet<Capability> {
    names
        .iter()
        .filter_map(|name| capability(name.as_str()))
        .collect()
}

fn capability(name: &str) -> Option<Capability> {
    match name {
        "parallel_function_calling" => Some(Capability::ParallelFunctionCalling),
        "vision" => Some(Capability::Vision),
        "web_search" => Some(Capability::WebSearch),
        "url_context" => Some(Capability::UrlContext),
        "reasoning" => Some(Capability::Reasoning),
        "function_calling" => Some(Capability::FunctionCalling),
        _ => None,
    }
}
