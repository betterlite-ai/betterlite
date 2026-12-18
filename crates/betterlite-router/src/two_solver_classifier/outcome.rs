use rust_decimal::Decimal;

use crate::capability_classifier::decision::LlmV2Forecast;
use crate::complexity_scoring::decision::RoutingDecisionCause;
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

impl SolverOutcome {
    pub(super) fn fallback(
        settings: &SolverSettings,
        reason: &str,
        classifier_cost: Option<Decimal>,
    ) -> Self {
        tracing::warn!("ComplexityRouter: {reason}, routing to llm_v2 capable tier");
        Self {
            tier: settings.capable_tier.clone(),
            signals: vec![FALLBACK_SIGNAL.to_owned()],
            cause: RoutingDecisionCause::LlmV2Fallback,
            classifier_cost,
            forecast: None,
        }
    }

    pub(super) fn classified(
        settings: &SolverSettings,
        decision: Decision,
        classifier_cost: Option<Decimal>,
    ) -> Self {
        let tier = if decision.use_efficient {
            &settings.efficient_tier
        } else {
            &settings.capable_tier
        };
        Self {
            tier: tier.clone(),
            signals: decision.signals(),
            cause: RoutingDecisionCause::LlmV2Classifier,
            classifier_cost,
            forecast: Some(LlmV2Forecast {
                efficient_p_solve: decision.verdict.forecasts.efficient.p_solve,
                capable_p_solve: decision.verdict.forecasts.capable.p_solve,
                max_quality_gap: decision.max_quality_gap,
                efficient: decision.efficient,
                capable: decision.capable,
                calibration_version: decision.calibration_version,
            }),
        }
    }
}
