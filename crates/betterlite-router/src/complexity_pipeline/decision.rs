use betterlite_prompts::message_content::Message;

use crate::cache_cost_routing::PreRoutingResponse;
use crate::capability_classifier::decision::with_classifier_forecast;
use crate::complexity_placement::params::params_for_model;
use crate::complexity_placement_gates::PlacementGates;
use crate::complexity_scoring::decision::{DecisionInput, build_routing_decision};
use crate::complexity_scoring::tier::Tier;
use crate::complexity_sessions::ports::ClassifyRequest;
use crate::tier_definitions::model::tier_label;

use super::{Cause, Outcome, PipelineError};

pub struct Evidence<'turn> {
    pub matched_keyword: Option<&'turn str>,
    pub escalation_keyword: Option<&'turn str>,
    pub escalated: bool,
    pub original_tier: Option<&'turn Tier>,
    pub cause: Cause,
    pub pool: Option<&'turn Tier>,
    pub plan_sentinel: Option<&'turn str>,
}

impl Outcome {
    // A placeholder selects a pool for policy checks without attributing a classification.
    pub(super) fn report_tier<'turn>(
        &mut self,
        pool: &'turn Tier,
        plan: Option<&str>,
        plugins: bool,
    ) -> Option<&'turn Tier> {
        let answer = &mut self.classification;
        if answer.cause == Cause::DefaultModelFallback {
            if plugins {
                answer
                    .signals
                    .push(format!("plugin-filtered-pool:{}", pool.name()));
            }
            if plan.is_none() {
                return None;
            }
        }
        Some(pool)
    }

    pub fn response(
        mut self,
        gates: &PlacementGates<'_>,
        request: &ClassifyRequest<'_>,
        evidence: &Evidence<'_>,
        model: String,
    ) -> Result<PreRoutingResponse, PipelineError> {
        let params = params_for_model(gates.placement, evidence.pool, &model);
        let reported = evidence
            .pool
            .and_then(|pool| self.report_tier(pool, evidence.plan_sentinel, gates.plugins));
        let record = build_routing_decision(&DecisionInput {
            router_model_name: gates.placement.model_name,
            routed_model: &model,
            cause: evidence.cause,
            conversation_continuing: request.conversation_continuing,
            tier: reported,
            tier_label: tier_label(gates.placement.tiers, reported),
            score: self.classification.score,
            boundaries: gates.scoring.tier_boundaries,
            reasoning_override_min_score: gates.scoring.reasoning_override_min_score,
            signals: &self.classification.signals,
            matched_keyword: evidence.matched_keyword,
            escalation_keyword: evidence.escalation_keyword,
            escalated: evidence.escalated,
            classifier_model: self.model.as_deref(),
            classifier_cost: self.classification.classifier_cost,
            context_original_tier: evidence.original_tier,
            tier_litellm_params: Some(&params),
            savings_baseline: gates.savings_baseline,
            previous_decision: None,
        })?;
        let decision = with_classifier_forecast(record, &self.forecasts)?;
        Ok(PreRoutingResponse {
            model,
            messages: request
                .messages
                .filter(|messages| !messages.is_empty())
                .map(<[Message]>::to_vec),
            routing_decision: Some(decision),
            session_affinity_ttl_seconds: None,
            litellm_params: Some(params),
        })
    }
}
