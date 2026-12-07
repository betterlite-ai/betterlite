use serde::{Deserialize, Serialize};

use super::error::TwoSolverError;

// LLMV2Demands.reasoning: the four literals the strict verdict accepts
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reasoning {
    Routine,
    Multistep,
    OpenEnded,
    Unknown,
}

// LLMV2Demands.scope
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    Localized,
    Coupled,
    Broad,
    Unknown,
}

// LLMV2Demands.specification
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Specification {
    Clear,
    Ambiguous,
    Unknown,
}

// LLMV2Verdict.verification
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verification {
    Relevant,
    Partial,
    Unavailable,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Demands {
    pub reasoning: Reasoning,
    pub scope: Scope,
    pub specification: Specification,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SolverForecast {
    pub likely_failure: String,
    pub p_solve: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SolverForecasts {
    pub efficient: SolverForecast,
    pub capable: SolverForecast,
}

// LLMV2Verdict: extra fields are refused at every level, as extra="forbid" does
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Verdict {
    pub crux: String,
    pub demands: Demands,
    pub verification: Verification,
    pub forecasts: SolverForecasts,
}

impl Verdict {
    pub fn validate(mut self) -> Result<Self, TwoSolverError> {
        self.crux = required_text(self.crux, None)?;
        let efficient = self.forecasts.efficient;
        self.forecasts.efficient = SolverForecast {
            likely_failure: required_text(efficient.likely_failure, Some("efficient"))?,
            p_solve: probability(efficient.p_solve, "efficient")?,
        };
        let capable = self.forecasts.capable;
        self.forecasts.capable = SolverForecast {
            likely_failure: required_text(capable.likely_failure, Some("capable"))?,
            p_solve: probability(capable.p_solve, "capable")?,
        };
        Ok(self)
    }
}

// LLMV2Decision.signals reads each enum's .value; serde names it the same way on the wire
#[must_use]
pub fn label<T>(value: &T) -> String
where
    T: Serialize,
{
    let rendered = serde_json::to_string(value).unwrap_or_default();
    match rendered.strip_prefix('"') {
        Some(rest) => rest.trim_end_matches('"').to_owned(),
        None => rendered,
    }
}

// VerdictText strips whitespace first, so a whitespace-only value fails min_length
fn required_text(text: String, forecast: Option<&'static str>) -> Result<String, TwoSolverError> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return forecast.map_or(Err(TwoSolverError::BlankCrux), |name| {
            Err(TwoSolverError::BlankFailure { forecast: name })
        });
    }
    Ok(trimmed.to_owned())
}

fn probability(value: f64, forecast: &'static str) -> Result<f64, TwoSolverError> {
    if !value.is_finite() || !(0.0_f64..=1.0_f64).contains(&value) {
        return Err(TwoSolverError::SolveProbability { forecast, value });
    }
    Ok(value)
}
