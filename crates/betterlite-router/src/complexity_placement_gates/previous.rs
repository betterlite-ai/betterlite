use std::str::FromStr;

use betterlite_models::decisions::Json;
use rust_decimal::Decimal;

use crate::complexity_scoring::decision::{
    DecisionInput, RoutingDecision, RoutingDecisionCause, build_routing_decision,
};
use crate::complexity_scoring::tier::{ComplexityTier, Tier};
use crate::router_predicates::JsonMap;
use crate::tier_definitions::model::{TierSet, label_for};

use super::PlacementGates;
use super::error::GateError;

// the decision a gate rewrites: every rewritten fact is read back off the record it replaces
#[derive(Clone, Copy)]
pub(crate) struct Previous<'decision>(pub(crate) Option<&'decision RoutingDecision>);

impl<'decision> Previous<'decision> {
    // the cause the gate branches on; a name betterlite cannot type is a corrupt record, not a routing fact
    pub(crate) fn cause(&self) -> Result<Option<RoutingDecisionCause>, GateError> {
        let Some(found) = self.text("cause").filter(|keyword| !keyword.is_empty()) else {
            return Ok(None);
        };
        let value = serde_json::to_value(Json::Text(found.to_owned()))?;
        let cause = serde_json::from_value(value).map_err(|_error| GateError::UnknownCause {
            cause: found.to_owned(),
        })?;
        Ok(Some(cause))
    }

    pub(crate) fn text(&self, key: &str) -> Option<&'decision str> {
        let Json::Text(found) = self.0?.get(key)? else {
            return None;
        };
        Some(found)
    }

    fn score(&self) -> Option<f64> {
        let Json::Number(number) = self.0?.get("score")? else {
            return None;
        };
        number.as_f64()
    }

    fn signals(&self) -> Vec<String> {
        let Some(Json::List(items)) = self.0.and_then(|decision| decision.get("signals")) else {
            return Vec::new();
        };
        items.iter().filter_map(text).map(str::to_owned).collect()
    }

    fn conversation_continuing(&self) -> bool {
        let Some(value) = self
            .0
            .and_then(|decision| decision.get("conversation_continuing"))
        else {
            return true;
        };
        matches!(value, Json::Bool(true))
    }

    fn escalated(&self) -> bool {
        matches!(
            self.0.and_then(|decision| decision.get("escalated")),
            Some(Json::Bool(true))
        )
    }

    fn context_original_tier(&self) -> Option<Tier> {
        let Json::Text(tier) = self.0?.get("context_escalation_original_tier")? else {
            return None;
        };
        Some(Tier::Named(tier.clone()))
    }

    fn classifier_cost(&self) -> Option<Decimal> {
        let Json::Number(number) = self.0?.get("classifier_cost")? else {
            return None;
        };
        Decimal::from_str(&number.to_string()).ok()
    }
}

fn text(value: &Json) -> Option<&str> {
    match value {
        Json::Text(found) => Some(found),
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => None,
    }
}

// what a gate changes on the record it replaces; every other fact is read back from Previous
#[derive(Clone, Copy)]
pub(crate) struct Rewrite<'reference, 'decision> {
    pub(crate) previous: &'reference Previous<'decision>,
    pub(crate) routed_model: &'reference str,
    pub(crate) cause: RoutingDecisionCause,
    pub(crate) tier: Option<&'reference Tier>,
    pub(crate) markers: &'reference [String],
    pub(crate) params: &'reference JsonMap,
}

// _build_routing_decision with the replaced record's score, keywords, classifier facts and forecast
pub(crate) fn rebuild(
    gates: &PlacementGates<'_>,
    rewrite: Rewrite<'_, '_>,
) -> Result<RoutingDecision, GateError> {
    let previous = rewrite.previous;
    let mut signals = previous.signals();
    signals.extend(rewrite.markers.iter().cloned());
    let escalation = previous.text("escalation_keyword");
    let original = previous.context_original_tier();
    let decision = build_routing_decision(&DecisionInput {
        router_model_name: gates.placement.model_name,
        routed_model: rewrite.routed_model,
        cause: rewrite.cause,
        conversation_continuing: previous.conversation_continuing(),
        tier: rewrite.tier,
        tier_label: rewrite
            .tier
            .and_then(|tier| label(gates.placement.tiers, tier)),
        score: previous.score(),
        boundaries: gates.scoring.tier_boundaries,
        reasoning_override_min_score: gates.scoring.reasoning_override_min_score,
        signals: &signals,
        matched_keyword: previous.text("matched_keyword"),
        escalation_keyword: escalation,
        escalated: previous.escalated(),
        classifier_model: previous.text("classifier_model"),
        classifier_cost: previous.classifier_cost(),
        context_original_tier: original.as_ref(),
        tier_litellm_params: Some(rewrite.params),
        savings_baseline: gates.savings_baseline,
        previous_decision: previous.0,
    })?;
    Ok(decision)
}

// tier_label rides only on the built-in ladder, where ComplexityTier can name the tier
fn label<'set>(set: &'set TierSet, tier: &Tier) -> Option<&'set str> {
    if set.definitions.is_some() {
        return None;
    }
    let built_in = ComplexityTier::built_in(tier.name())?;
    Some(label_for(&set.labels, built_in))
}
