use rust_decimal::Decimal;

use crate::capability_forecast::forecast::Forecast;
use crate::capability_forecast::verdict::{Boundary, Rule};
use crate::complexity_scoring::decision::RoutingDecisionCause;
use crate::complexity_scoring::tier::Tier;

// _capability_classifier_failure_outcome's first signal, before any warning the caller adds
pub const CAPABILITY_FALLBACK_SIGNAL: &str = "capability-classifier-fallback";

// what one capability classification produced: the success verdict carries its forecast, the fallback none
#[derive(Debug, Clone, PartialEq)]
pub struct Classification {
    pub tier: Tier,
    pub signals: Vec<String>,
    pub cause: RoutingDecisionCause,
    pub classifier_cost: Option<Decimal>,
    pub forecast: Option<Forecast>,
}

impl Classification {
    // _classify_with_capability_llm's success outcome: the boundary and the rule it selected
    pub(super) fn capability(
        tier: Tier,
        forecast: Forecast,
        classifier_cost: Option<Decimal>,
    ) -> Self {
        let signals = vec![
            format!(
                "capability-boundary:{}",
                boundary_name(forecast.verdict.capability_boundary)
            ),
            format!(
                "capability-rule:{}",
                rule_name(forecast.verdict.primary_rule)
            ),
        ];
        Self {
            tier,
            signals,
            cause: RoutingDecisionCause::CapabilityClassifier,
            classifier_cost,
            forecast: Some(forecast),
        }
    }

    // _capability_classifier_failure_outcome: fail closed to the capable tier, never to another taxonomy
    pub(super) fn fallback(tier: Tier, signal: Option<&str>) -> Self {
        let mut signals = vec![CAPABILITY_FALLBACK_SIGNAL.to_owned()];
        if let Some(warning) = signal {
            signals.push(warning.to_owned());
        }
        Self {
            tier,
            signals,
            cause: RoutingDecisionCause::CapabilityClassifierFallback,
            classifier_cost: None,
            forecast: None,
        }
    }
}

// the wire spelling of the rule, as the signal and the routing decision carry it
#[must_use]
pub const fn rule_name(rule: Rule) -> &'static str {
    match rule {
        Rule::Sup1 => "SUP-1",
        Rule::Sup2 => "SUP-2",
        Rule::Sup3 => "SUP-3",
        Rule::Sup4 => "SUP-4",
        Rule::Sup5 => "SUP-5",
        Rule::Unc1 => "UNC-1",
        Rule::Unc2 => "UNC-2",
        Rule::Lim1 => "LIM-1",
        Rule::Lim2 => "LIM-2",
        Rule::None => "none",
    }
}

// the wire spelling of each boundary, in Boundary's declaration order
const BOUNDARY_NAMES: [(Boundary, &str); 4] = [
    (Boundary::Supported, "supported"),
    (Boundary::Uncertain, "uncertain"),
    (Boundary::Unsupported, "unsupported"),
    (Boundary::Unmatched, "unmatched"),
];

// the wire spelling of the boundary, as the signal and the routing decision carry it
#[must_use]
pub fn boundary_name(boundary: Boundary) -> &'static str {
    let mut name = "unmatched";
    for (value, label) in BOUNDARY_NAMES {
        if value == boundary {
            name = label;
        }
    }
    name
}
