use betterlite_models::decisions::Json;
use rand::Rng;
use serde::Serialize;
use std::mem::take;

use crate::cache_cost_routing::PreRoutingResponse;
use crate::complexity_placement::TierChoice;
use crate::complexity_sessions::ports::ClassifyRequest;
use crate::context_placement::placement::{Placement, PlacementRequest, apply_context_placement};
use crate::context_placement::request::{OutOfBand, RequestFacts};
use crate::routing_plugins::tier_pick::{TierRequest, pick_with_plugins};

use super::adaptive::AdaptiveRequest;
use super::decision::Evidence;
use super::turn::Turn;
use super::{Cause, JsonMap, Observations, Outcome, Pipeline, PipelineError, PluginMessages, Tier};

pub(super) fn plugin_messages<Structured>(
    request: &ClassifyRequest<'_>,
    messages: &[Structured],
) -> Result<PluginMessages, PipelineError>
where
    Structured: Serialize,
{
    let raw = serde_json::to_value(request.messages.unwrap_or_default())?;
    let structured = serde_json::to_value(messages)?;
    Ok(PluginMessages {
        raw_messages: serde_json::from_value(raw)?,
        structured_messages: serde_json::from_value(structured)?,
    })
}

pub(super) fn metadata(request: &ClassifyRequest<'_>) -> JsonMap {
    let kwargs = &request.request_kwargs;
    if let Some(Json::Object(fields)) = kwargs
        .get("litellm_metadata")
        .or_else(|| kwargs.get("metadata"))
    {
        return fields.clone();
    }
    JsonMap::new()
}

pub(super) async fn route(
    pipeline: &Pipeline<'_>,
    request: &mut ClassifyRequest<'_>,
    observations: &Observations<'_>,
    random: &mut (dyn Rng + Send),
) -> Result<PreRoutingResponse, PipelineError> {
    let mut turn = Turn::default();
    let mut outcome = turn.classify(pipeline, request, observations).await?;
    let answer = &mut outcome.classification;
    let cause = answer.cause;
    let direct = matches!(cause, Cause::DefaultFallback | Cause::DefaultModelFallback)
        && turn.sentinel.is_none()
        && !pipeline.gates.plugins;
    if let Some(default) = pipeline.gates.placement.default_model.filter(|_| direct) {
        let evidence = Evidence {
            matched_keyword: None,
            escalation_keyword: turn.escalation.as_deref(),
            escalated: false,
            original_tier: None,
            cause,
            pool: None,
            plan_sentinel: None,
        };
        return outcome.response(pipeline.gates, request, &evidence, default.to_owned());
    }
    turn.adjust(pipeline, answer, request)?;
    place(pipeline, request, &turn, outcome, random).await
}

async fn place(
    pipeline: &Pipeline<'_>,
    request: &mut ClassifyRequest<'_>,
    turn: &Turn,
    mut outcome: Outcome,
    random: &mut (dyn Rng + Send),
) -> Result<PreRoutingResponse, PipelineError> {
    let answer = &mut outcome.classification;
    let cause = answer.cause;
    let fixed = matches!(
        cause,
        Cause::DefaultFallback
            | Cause::PlanMode
            | Cause::LiteralKeywordMatch
            | Cause::SemanticKeywordMatch
    );
    let context = fit(pipeline, request, &answer.tier, fixed).await?;
    let placed = apply_context_placement(
        answer.tier.clone(),
        take(&mut answer.signals),
        context.as_ref(),
    );
    answer.signals = placed.signals;
    let query = AdaptiveRequest {
        tier: &placed.tier,
        prompt: &turn.prompt,
        cause,
        plan_floor: turn.floor.as_ref(),
        original_tier: placed.original_tier.as_ref(),
        context: context.as_ref(),
    };
    let model = pick(pipeline, request, &query, random, fixed).await?;
    let evidence = Evidence {
        matched_keyword: turn.matched.as_deref(),
        escalation_keyword: turn.escalation.as_deref(),
        escalated: turn.escalated,
        original_tier: query.original_tier,
        cause: if turn.floored { Cause::PlanMode } else { cause },
        pool: Some(&placed.tier),
        plan_sentinel: turn.sentinel.as_deref(),
    };
    outcome.response(pipeline.gates, request, &evidence, model)
}

async fn fit(
    pipeline: &Pipeline<'_>,
    request: &ClassifyRequest<'_>,
    tier: &Tier,
    fixed: bool,
) -> Result<Option<Placement>, PipelineError> {
    if fixed {
        return Ok(None);
    }
    let placement = pipeline.gates.placement;
    let input = PlacementRequest {
        tier,
        set: placement.tiers,
        default_model: placement.default_model,
        pool_override: None,
        request: RequestFacts {
            messages: request.resolved_messages,
            out_of_band: OutOfBand::default(),
            compaction_pending: false,
        },
    };
    Ok(placement
        .context
        .context_window_placement(&input, Some(request.context_fit))
        .await?)
}

async fn pick(
    pipeline: &Pipeline<'_>,
    request: &mut ClassifyRequest<'_>,
    query: &AdaptiveRequest<'_>,
    mut random: &mut (dyn Rng + Send),
    fixed: bool,
) -> Result<String, PipelineError> {
    if let Some(adaptive) = pipeline.adaptive
        && !fixed
    {
        return Ok(query
            .pick(
                adaptive,
                pipeline.gates.placement,
                request.request_kwargs,
                random,
            )
            .await?);
    }
    let placement = pipeline.gates.placement;
    let allowed_models = query.context.map(|fit| fit.allowed_models.as_slice());
    if pipeline.gates.plugins {
        let policy = TierRequest {
            tiers: placement.tiers,
            tier_key: query.tier.name(),
            allowed_models,
            messages: plugin_messages(request, request.resolved_messages.unwrap_or_default())?,
            metadata: metadata(request),
        };
        return Ok(pick_with_plugins(pipeline.plugins, policy, &mut random).await?);
    }
    let choice = TierChoice {
        tier: query.tier,
        allowed_models,
        retained_pin: None,
    };
    Ok(placement
        .place_tier(&choice, request.request_kwargs, random)
        .await?
        .model)
}
