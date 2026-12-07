use std::collections::BTreeMap;

use betterlite_logging::datadog_llm_privacy::router_span::ROUTER_PROMPT_FIELDS;
use betterlite_logging::spend_bodies::redaction::should_redact_message_logging;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use serde_json::Number;
use thiserror::Error;

use crate::capability_forecast::forecast::Forecast;
use crate::classifier_verdict::call::RequestKwargs;
use crate::complexity_scoring::decision::RoutingDecision;

use super::outcome::{boundary_name, rule_name};

// LLM_V2_PROMPT_VERSION: the prompt version every llm_v2 decision records
pub const LLM_V2_PROMPT_VERSION: &str = "llm-v2-1";

#[derive(Debug, Error)]
pub enum DecisionError {
    #[error("the classifier forecast field {field} is not a finite number")]
    NonFinite { field: &'static str },
}

// JevVerdict: the per-tier probabilities and the verdict's confidence, copied into the decision
#[derive(Debug, Clone, PartialEq)]
pub struct JevForecast {
    pub probabilities: BTreeMap<String, f64>,
    pub confidence: f64,
}

// LLMV2Decision: the two raw forecasts, the applied quality gap and the calibrated pair
#[derive(Debug, Clone, PartialEq)]
pub struct LlmV2Forecast {
    pub efficient_p_solve: f64,
    pub capable_p_solve: f64,
    pub max_quality_gap: f64,
    pub efficient: f64,
    pub capable: f64,
    pub calibration_version: Option<String>,
}

// the forecasts a ClassificationOutcome may carry, in _with_classifier_forecast's precedence order
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Forecasts {
    pub heuristic_v2_forecast: Option<Json>,
    pub jev_verdict: Option<JevForecast>,
    pub llm_v2_forecast: Option<LlmV2Forecast>,
    pub capability_forecast: Option<Forecast>,
}

// _with_classifier_forecast: attach the first forecast the outcome carries and its applied policy
pub fn with_classifier_forecast(
    decision: RoutingDecision,
    forecasts: &Forecasts,
) -> Result<RoutingDecision, DecisionError> {
    if let Some(forecast) = &forecasts.heuristic_v2_forecast {
        let mut enriched = decision;
        enriched.insert("heuristic_v2_forecast".to_owned(), forecast.clone());
        return Ok(enriched);
    }
    if let Some(jev) = &forecasts.jev_verdict {
        return with_jev_forecast(decision, jev);
    }
    if let Some(llm_v2) = &forecasts.llm_v2_forecast {
        return with_llm_v2_forecast(decision, llm_v2);
    }
    let Some(forecast) = &forecasts.capability_forecast else {
        return Ok(decision);
    };
    with_capability_forecast(decision, forecast)
}

fn with_jev_forecast(
    mut decision: RoutingDecision,
    forecast: &JevForecast,
) -> Result<RoutingDecision, DecisionError> {
    decision.insert(
        "classifier_probabilities".to_owned(),
        probabilities(&forecast.probabilities)?,
    );
    decision.insert(
        "classifier_confidence".to_owned(),
        number(forecast.confidence, "classifier_confidence")?,
    );
    Ok(decision)
}

// _with_llm_v2_forecast: keep both raw forecasts at full precision and add the calibrated pair
fn with_llm_v2_forecast(
    mut decision: RoutingDecision,
    forecast: &LlmV2Forecast,
) -> Result<RoutingDecision, DecisionError> {
    decision.insert(
        "classifier_efficient_p_solve".to_owned(),
        number(forecast.efficient_p_solve, "classifier_efficient_p_solve")?,
    );
    decision.insert(
        "classifier_capable_p_solve".to_owned(),
        number(forecast.capable_p_solve, "classifier_capable_p_solve")?,
    );
    decision.insert(
        "classifier_max_quality_gap".to_owned(),
        number(forecast.max_quality_gap, "classifier_max_quality_gap")?,
    );
    decision.insert(
        "classifier_prompt_version".to_owned(),
        Json::Text(LLM_V2_PROMPT_VERSION.to_owned()),
    );
    let Some(version) = &forecast.calibration_version else {
        return Ok(decision);
    };
    decision.insert(
        "classifier_calibrated_efficient_p_solve".to_owned(),
        number(
            forecast.efficient,
            "classifier_calibrated_efficient_p_solve",
        )?,
    );
    decision.insert(
        "classifier_calibrated_capable_p_solve".to_owned(),
        number(forecast.capable, "classifier_calibrated_capable_p_solve")?,
    );
    decision.insert(
        "classifier_calibration_version".to_owned(),
        Json::Text(version.clone()),
    );
    Ok(decision)
}

// the capability branch: the verdict, its applied threshold, and the calibrated probability when fitted
fn with_capability_forecast(
    mut decision: RoutingDecision,
    forecast: &Forecast,
) -> Result<RoutingDecision, DecisionError> {
    let verdict = &forecast.verdict;
    decision.insert(
        "classifier_crux".to_owned(),
        Json::Text(verdict.crux.clone()),
    );
    decision.insert(
        "classifier_primary_rule".to_owned(),
        Json::Text(rule_name(verdict.primary_rule).to_owned()),
    );
    decision.insert(
        "classifier_capability_boundary".to_owned(),
        Json::Text(boundary_name(verdict.capability_boundary).to_owned()),
    );
    decision.insert(
        "classifier_p_solve".to_owned(),
        number(verdict.p_solve, "classifier_p_solve")?,
    );
    decision.insert(
        "classifier_threshold".to_owned(),
        number(forecast.threshold, "classifier_threshold")?,
    );
    let Some(version) = &forecast.calibration_version else {
        return Ok(decision);
    };
    decision.insert(
        "classifier_calibrated_p_solve".to_owned(),
        number(forecast.p_solve, "classifier_calibrated_p_solve")?,
    );
    decision.insert(
        "classifier_calibration_version".to_owned(),
        Json::Text(version.clone()),
    );
    Ok(decision)
}

fn probabilities(values: &BTreeMap<String, f64>) -> Result<Json, DecisionError> {
    let mut fields = IndexMap::with_capacity(values.len());
    for (name, value) in values {
        fields.insert(name.clone(), number(*value, "classifier_probabilities")?);
    }
    Ok(Json::Object(fields))
}

fn number(value: f64, field: &'static str) -> Result<Json, DecisionError> {
    Number::from_f64(value)
        .map(Json::Number)
        .ok_or(DecisionError::NonFinite { field })
}

// _redact_prompt_text_if_needed: drop the fields that quote the prompt, keep the derived ones
#[must_use]
pub fn redact_prompt_text(
    decision: RoutingDecision,
    request_kwargs: Option<&RequestKwargs>,
    global: bool,
) -> RoutingDecision {
    let dynamic =
        request_kwargs.and_then(
            |kwargs| match kwargs.get("standard_callback_dynamic_params") {
                Some(Json::Object(params)) => Some(params),
                Some(
                    Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_),
                )
                | None => None,
            },
        );
    if !should_redact_message_logging(request_kwargs, dynamic, global) {
        return decision;
    }
    decision
        .into_iter()
        .filter(|(field, _value)| !ROUTER_PROMPT_FIELDS.contains(&field.as_str()))
        .collect()
}
