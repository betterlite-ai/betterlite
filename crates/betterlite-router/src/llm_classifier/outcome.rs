use rust_decimal::Decimal;

use crate::complexity_scoring::classify::ClassificationOutcome;
use crate::complexity_scoring::decision::RoutingDecisionCause;
use crate::complexity_scoring::tier::Tier;

// _CLASSIFIER_CIRCUIT_OPEN_SIGNAL: the signal a denied permit adds to the fallback outcome
pub const CIRCUIT_OPEN_SIGNAL: &str = "classifier-circuit-open";

// ComplexityRouter's ClassificationOutcome: score and cost are absent when the LLM decided the tier
#[derive(Debug, Clone, PartialEq)]
pub struct Classification {
    pub tier: Tier,
    pub score: Option<f64>,
    pub signals: Vec<String>,
    pub cause: RoutingDecisionCause,
    pub classifier_cost: Option<Decimal>,
}

impl Classification {
    // the LLM classifier's success outcome: one signal naming the tier it chose
    #[must_use]
    pub fn llm(tier: Tier, classifier_cost: Option<Decimal>) -> Self {
        let signal = format!("llm-classifier:{}", tier.name());
        Self {
            tier,
            score: None,
            signals: vec![signal],
            cause: RoutingDecisionCause::LlmClassifier,
            classifier_cost,
        }
    }

    // the local scorer's outcome, which carries the score it decided the tier on
    #[must_use]
    pub fn scored(outcome: &ClassificationOutcome) -> Self {
        Self {
            tier: outcome.tier.clone(),
            score: Some(outcome.score),
            signals: outcome.signals.clone(),
            cause: outcome.cause,
            classifier_cost: None,
        }
    }

    // _with_signal: append the optional warning so the fallback path stays visible
    #[must_use]
    pub fn with_signal(mut self, signal: Option<&str>) -> Self {
        if let Some(warning) = signal {
            self.signals.push(warning.to_owned());
        }
        self
    }
}

// what one classification produced; the default-model arm is B363's outcome to build
#[derive(Debug, Clone, PartialEq)]
pub enum ClassifierOutcome {
    Classified(Classification),
    DefaultModelFallback { signal: Option<String> },
}

impl ClassifierOutcome {
    #[must_use]
    pub const fn classifier_cost(&self) -> Option<Decimal> {
        match self {
            Self::Classified(classification) => classification.classifier_cost,
            Self::DefaultModelFallback { .. } => None,
        }
    }
}
