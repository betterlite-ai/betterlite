use crate::complexity_scoring::decision::RoutingDecisionCause;
use crate::solver_math;

use super::config::{Config, PROMPT_VERSION};
use super::reply::parse_solver_reply;
use super::verdict::Verdict;

// _classifier_failure_outcome's llm_v2 arm: the one signal a failed forecast adds
pub const FALLBACK_SIGNAL: &str = "llm-v2:fallback-capable";

// LLMV2Decision: both forecasts, the gap, and the calibration the decision came from
#[derive(Debug, Clone, PartialEq)]
pub struct Decision {
    pub verdict: Verdict,
    pub efficient: f64,
    pub capable: f64,
    pub max_quality_gap: f64,
    pub calibration_version: Option<String>,
}

impl Decision {
    // LLMV2Decision.use_efficient: capable - efficient <= max_quality_gap + float_info.epsilon
    #[must_use]
    pub fn use_efficient(&self) -> bool {
        solver_math::within_quality_gap(self.efficient, self.capable, self.max_quality_gap)
    }

    // LLMV2Decision.signals: the verdict labels, then every probability at six decimals
    #[must_use]
    pub fn signals(&self) -> Vec<String> {
        let forecasts = &self.verdict.forecasts;
        vec![
            format!("llm-v2:prompt={PROMPT_VERSION}"),
            format!("llm-v2:reasoning={}", self.verdict.demands.reasoning.name()),
            format!("llm-v2:scope={}", self.verdict.demands.scope.name()),
            format!(
                "llm-v2:specification={}",
                self.verdict.demands.specification.name()
            ),
            format!("llm-v2:verification={}", self.verdict.verification.name()),
            format!(
                "llm-v2:raw-efficient={}",
                solver_math::six_decimals(forecasts.efficient.p_solve)
            ),
            format!(
                "llm-v2:raw-capable={}",
                solver_math::six_decimals(forecasts.capable.p_solve)
            ),
            format!(
                "llm-v2:efficient={}",
                solver_math::six_decimals(self.efficient)
            ),
            format!("llm-v2:capable={}", solver_math::six_decimals(self.capable)),
            format!(
                "llm-v2:max-quality-gap={}",
                solver_math::six_decimals(self.max_quality_gap)
            ),
            format!(
                "llm-v2:calibration={}",
                self.calibration_version.as_deref().unwrap_or("none")
            ),
        ]
    }
}

// LLMV2Config.classify: the efficient and capable calibrations apply independently
#[must_use]
pub fn classify(config: &Config, verdict: Verdict) -> Decision {
    let (efficient, capable, calibration_version) = match config.calibration.as_ref() {
        Some(calibration) => (
            solver_math::calibrate(
                calibration.efficient.slope,
                calibration.efficient.intercept,
                verdict.forecasts.efficient.p_solve,
            ),
            solver_math::calibrate(
                calibration.capable.slope,
                calibration.capable.intercept,
                verdict.forecasts.capable.p_solve,
            ),
            Some(calibration.version.clone()),
        ),
        None => (
            verdict.forecasts.efficient.p_solve,
            verdict.forecasts.capable.p_solve,
            None,
        ),
    };
    Decision {
        verdict,
        efficient,
        capable,
        max_quality_gap: config.max_quality_gap,
        calibration_version,
    }
}

// one classification's llm_v2 fields, ready for B331's ClassificationOutcome
#[derive(Debug, Clone, PartialEq)]
pub struct Outcome {
    pub tier: String,
    pub signals: Vec<String>,
    pub cause: RoutingDecisionCause,
    pub decision: Option<Decision>,
}

// _classify_with_llm_v2's tier decision; an unusable reply keeps the pinned fallback to capable_tier
#[must_use]
pub fn classify_reply(config: &Config, reply: &[u8]) -> Outcome {
    let Ok(verdict) = parse_solver_reply(reply) else {
        return fallback(config);
    };
    let decision = classify(config, verdict);
    let tier = if decision.use_efficient() {
        config.efficient_tier.clone()
    } else {
        config.capable_tier.clone()
    };
    Outcome {
        tier,
        signals: decision.signals(),
        cause: RoutingDecisionCause::LlmV2Classifier,
        decision: Some(decision),
    }
}

fn fallback(config: &Config) -> Outcome {
    Outcome {
        tier: config.capable_tier.clone(),
        signals: vec![FALLBACK_SIGNAL.to_owned()],
        cause: RoutingDecisionCause::LlmV2Fallback,
        decision: None,
    }
}
