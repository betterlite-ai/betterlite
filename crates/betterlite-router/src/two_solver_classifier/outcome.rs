use rust_decimal::Decimal;

use crate::capability_classifier::decision::LlmV2Forecast;
use crate::complexity_scoring::decision::RoutingDecisionCause::{
    self, LlmV2Classifier, LlmV2Fallback,
};
use crate::complexity_scoring::tier::Tier;

use super::decision::{Decision, FALLBACK_SIGNAL};
use super::settings::SolverSettings;

#[derive(Debug, Clone, PartialEq)]
pub struct SolverOutcome {
    pub tier: Tier,
    pub signals: Vec<String>,
    pub cause: RoutingDecisionCause,
    pub classifier_cost: Option<Decimal>,
    pub forecast: Option<LlmV2Forecast>,
}

pub(super) enum OutcomeSource {
    Fallback(&'static str),
    Classified(Box<Decision>),
}

impl SolverOutcome {
    pub(super) fn from_verdict(
        settings: &SolverSettings,
        source: OutcomeSource,
        classifier_cost: Option<Decimal>,
    ) -> Self {
        let mut tier = &settings.capable_tier;
        let mut signals = vec![FALLBACK_SIGNAL.to_owned()];
        let mut cause = LlmV2Fallback;
        let mut forecast = None;
        match source {
            OutcomeSource::Fallback(reason) => {
                tracing::warn!("ComplexityRouter: {reason}, routing to llm_v2 capable tier");
            }
            OutcomeSource::Classified(decision) => {
                tier = if decision.use_efficient {
                    &settings.efficient_tier
                } else {
                    &settings.capable_tier
                };
                signals = decision.signals();
                cause = LlmV2Classifier;
                forecast = Some(LlmV2Forecast {
                    efficient_p_solve: decision.verdict.forecasts.efficient.p_solve,
                    capable_p_solve: decision.verdict.forecasts.capable.p_solve,
                    max_quality_gap: decision.max_quality_gap,
                    efficient: decision.efficient,
                    capable: decision.capable,
                    calibration_version: decision.calibration_version,
                });
            }
        }
        Self {
            tier: tier.clone(),
            signals,
            cause,
            classifier_cost,
            forecast,
        }
    }
}
