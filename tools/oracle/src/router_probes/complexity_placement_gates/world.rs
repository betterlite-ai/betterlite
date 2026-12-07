use async_trait::async_trait;
use betterlite_config::sections::complexity_placement as placement_section;
use betterlite_config::sections::complexity_placement_gates as gate_section;
use betterlite_config::sections::complexity_scoring as scoring_section;
use betterlite_config::sections::context_placement as context_section;
use betterlite_openai::chat::ChatMessage;
use betterlite_prompts::message_content::Message;
use betterlite_router::affinity_claims::AffinityClaims;
use betterlite_router::cache_cost_routing::PreRoutingResponse;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::complexity_placement::TierPlacement;
use betterlite_router::complexity_placement_gates::eligibility::GroupEligibility;
use betterlite_router::complexity_placement_gates::error::GateError;
use betterlite_router::complexity_placement_gates::vision::VisionLookup;
use betterlite_router::complexity_placement_gates::{
    GateRequest, PlacementGates, PlacementTierPicker,
};
use betterlite_router::complexity_scoring::config::Config as ScoringConfig;
use betterlite_router::complexity_turn_overrides::settings::Settings as TurnSettings;
use betterlite_router::context_placement::ContextPlacement;
use betterlite_router::context_placement::error::PlacementError;
use betterlite_router::context_placement::facts::{ModelLimitKey, RouterModelInfo};
use betterlite_router::context_placement::fit::ContextFit;
use betterlite_router::context_placement::request::RequestCounter;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::router_predicates::JsonMap;
use betterlite_router::tier_definitions::model::TierSet;

use super::fixtures::{claims, context_fit, deployments, invalid, tier_set};
use super::wire::{ErrorOutput, Input, Output, ProbeRecord};
use crate::router_probes::error::OperationError;

const MODEL_NAME: &str = "probe";
const AFFINITY: &str = "probe-affinity";
const SESSION_TTL: u32 = 3600;

struct NoLimits;

impl RouterModelInfo for NoLimits {
    fn limit(
        &self,
        _group: &str,
        _deployment: &DeploymentSpec,
        _key: ModelLimitKey,
    ) -> Option<u64> {
        None
    }
}

struct NoCounter;

#[async_trait]
impl RequestCounter for NoCounter {
    async fn count(&self, _messages: &[ChatMessage], _text: &str) -> Result<u64, PlacementError> {
        Ok(0)
    }
}

// everything the gate's collaborators own, so the borrowed view below can be built in one scope
pub(super) struct World {
    tiers: TierSet,
    deployments: DeploymentCatalog,
    claims: AffinityClaims,
    limits: NoLimits,
    counter: NoCounter,
    placement_config: placement_section::Config,
    context_config: context_section::Config,
    scoring: ScoringConfig,
    turn: TurnSettings,
    fit: ContextFit,
}

pub(super) fn world(input: &Input) -> Result<World, OperationError> {
    let mut turn = TurnSettings::default();
    turn.plan_mode_min_tier = input.plan_mode_min_tier.clone();
    Ok(World {
        tiers: tier_set(&input.tiers),
        deployments: deployments(&input.deployments),
        claims: claims()?,
        limits: NoLimits,
        counter: NoCounter,
        placement_config: placement_section::Config {
            return_raw_model_name: false,
            max_tokens_from_tier_model: false,
        },
        context_config: context_section::Config {
            enabled: false,
            buffer: context_section::DEFAULT_BUFFER,
        },
        scoring: ScoringConfig::resolve(&scoring_section::Config::default()).map_err(invalid)?,
        turn,
        fit: context_fit(&input.fit),
    })
}

pub(super) fn world_context(world: &World) -> ContextPlacement<'_> {
    ContextPlacement {
        config: &world.context_config,
        deployments: &world.deployments,
        model_info: &world.limits,
        counter: &world.counter,
    }
}

pub(super) fn world_placement<'w>(
    world: &'w World,
    context: &'w ContextPlacement<'w>,
    default_model: Option<&'w str>,
) -> TierPlacement<'w> {
    TierPlacement {
        config: &world.placement_config,
        tiers: &world.tiers,
        default_model,
        context,
        claims: &world.claims,
        model_name: MODEL_NAME,
        tier_affinity_config: AFFINITY,
        deployment_pin: false,
        session_affinity_ttl_seconds: SESSION_TTL,
    }
}

pub(super) fn world_gates<'g>(
    vision: &'g dyn VisionLookup,
    eligibility: &'g dyn GroupEligibility,
    world: &'g World,
    placement: &'g TierPlacement<'g>,
    picker: &'g PlacementTierPicker<'g>,
    config: gate_section::Config,
    plugins: bool,
) -> PlacementGates<'g> {
    PlacementGates {
        config,
        scoring: &world.scoring,
        placement,
        deployments: &world.deployments,
        vision,
        turn_settings: &world.turn,
        eligibility,
        picker,
        plugins,
        savings_baseline: None,
    }
}

pub(super) fn world_request<'r>(
    input: &'r Input,
    world: &'r World,
    kwargs: &'r mut JsonMap,
) -> GateRequest<'r> {
    const NO_MESSAGES: &[Message] = &[];
    GateRequest {
        messages: Some(NO_MESSAGES),
        input: input.native_input.as_ref(),
        resolved_messages: Some(&input.resolved),
        request_kwargs: kwargs,
        context_fit: &world.fit,
        retained_pin: None,
        deadline: None,
    }
}

pub(super) fn world_response(input: &Input) -> PreRoutingResponse {
    PreRoutingResponse {
        model: input.response.model.clone(),
        messages: None,
        routing_decision: input.response.routing_decision.clone(),
        session_affinity_ttl_seconds: input.response.session_affinity_ttl_seconds,
        litellm_params: None,
    }
}

pub(super) fn report(
    result: Result<PreRoutingResponse, GateError>,
    model: &str,
    request_kwargs: JsonMap,
    probes: Vec<ProbeRecord>,
) -> Output {
    match result {
        Ok(updated) => Output {
            model: updated.model,
            routing_decision: updated.routing_decision,
            session_affinity_ttl_seconds: updated.session_affinity_ttl_seconds,
            litellm_params: updated.litellm_params,
            request_kwargs,
            probes,
            error: None,
        },
        Err(error) => Output {
            error: Some(ErrorOutput {
                status_code: error.status_code(),
                error_type: error.error_type().to_owned(),
                code: None,
                message: error.to_string(),
            }),
            model: model.to_owned(),
            routing_decision: None,
            session_affinity_ttl_seconds: None,
            litellm_params: None,
            request_kwargs,
            probes,
        },
    }
}
