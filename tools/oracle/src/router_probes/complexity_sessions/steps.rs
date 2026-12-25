use std::fmt::Display;
use std::mem;
use std::sync::PoisonError;
use std::sync::atomic::Ordering;

use betterlite_config::sections::complexity_placement as placement_section;
use betterlite_config::sections::complexity_sessions as section;
use betterlite_config::sections::complexity_turn_overrides as turn_section;
use betterlite_config::sections::context_placement as context_section;
use betterlite_openai::chat::{ChatMessage, MessageContent, Role};
use betterlite_router::affinity_claims::AffinityClaims;
use betterlite_router::cache_cost_routing::PreRoutingResponse;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::complexity_placement::TierPlacement;
use betterlite_router::complexity_sessions::SessionRouting;
use betterlite_router::complexity_sessions::error::{SessionCacheError, SessionError};
use betterlite_router::complexity_sessions::ports::SessionRequest;
use betterlite_router::complexity_turn_overrides::settings::Settings as TurnSettings;
use betterlite_router::context_placement::ContextPlacement;
use betterlite_router::context_placement::request::OutOfBand;
use betterlite_router::router_predicates::JsonMap;
use betterlite_router::tier_definitions::checks::ClassifierKind;
use betterlite_router::tier_definitions::model::TierSet;
use indexmap::IndexMap;

use self::world::{IDENTITY, NoCounter, NoLimits, ProbeCache, ProbeClassifier, claims, tier_set};
use super::wire::{ClassifiedInput, Input, MessageInput, Output, StepInput, StepOutput};
use crate::router_probes::error::OperationError;
use crate::router_probes::random::InjectedRandom;

mod world;

const MODEL_NAME: &str = "probe";
const AFFINITY_CONFIG: &str = "probe-affinity";
const WRITE_CANCELLED: &str = "write_cancelled";

pub(super) struct Probe<'input> {
    input: &'input Input,
    session: section::Config,
    turn: TurnSettings,
    tiers: TierSet,
    claims: AffinityClaims,
}

pub(super) fn probe(input: &Input) -> Result<Probe<'_>, OperationError> {
    let classification_mode = match input.classification_mode.as_deref() {
        None | Some("every_request") => section::ClassificationMode::EveryRequest,
        Some("user_turn") => section::ClassificationMode::UserTurn,
        Some(other) => return Err(invalid(format!("unknown classification_mode {other}"))),
    };
    let session = section::Config {
        classification_mode,
        session_affinity: input
            .session_affinity
            .unwrap_or(section::DEFAULT_SESSION_AFFINITY),
        deployment_affinity: section::DEFAULT_DEPLOYMENT_AFFINITY,
        session_affinity_ttl_seconds: section::DEFAULT_SESSION_AFFINITY_TTL,
        plugins_configured: section::PluginsFlag(input.plugins),
    };
    let turn = TurnSettings {
        keyword_tier_rules: Vec::new(),
        keyword_matching: turn_section::KeywordMatching::default(),
        embedding_model: None,
        match_threshold: turn_section::DEFAULT_MATCH_THRESHOLD,
        stall_escalation_enabled: turn_section::DEFAULT_STALL_ENABLED,
        stall_escalation_window: turn_section::DEFAULT_STALL_WINDOW,
        stall_repeat_threshold: turn_section::DEFAULT_STALL_REPEAT,
        housekeeping_cheapest: turn_section::DEFAULT_HOUSEKEEPING,
        escalation_keywords: None,
        plan_mode_min_tier: input.plan_mode_min_tier.clone(),
        plan_mode_patterns: Vec::new(),
        housekeeping_patterns: Vec::new(),
        reminder_markers: None,
        classifier_type: ClassifierKind::Heuristic,
    };
    Ok(Probe {
        input,
        session,
        turn,
        tiers: tier_set(&input.tiers),
        claims: claims()?,
    })
}

impl Probe<'_> {
    // one request per step over one pin store, as the hook sees a session's turns
    pub(super) async fn output(
        &self,
        random: &mut InjectedRandom<'_>,
    ) -> Result<Output, OperationError> {
        let cache = ProbeCache::new(&self.input.pins, &self.input.expired_pins);
        let classifier = ProbeClassifier::new();
        let context_config = context_section::Config {
            enabled: false,
            buffer: context_section::DEFAULT_BUFFER,
        };
        let deployments = DeploymentCatalog::default();
        let context = ContextPlacement {
            config: &context_config,
            deployments: &deployments,
            model_info: &NoLimits,
            counter: &NoCounter,
        };
        let placement_config = placement_section::Config::default();
        let placement = TierPlacement {
            config: &placement_config,
            tiers: &self.tiers,
            default_model: None,
            context: &context,
            claims: &self.claims,
            model_name: MODEL_NAME,
            tier_affinity_config: AFFINITY_CONFIG,
            deployment_pin: self.session.uses_deployment_pin(),
            session_affinity_ttl_seconds: self.session.session_affinity_ttl_seconds,
        };
        let fixtures = (&placement, &cache, &classifier);
        let mut steps = Vec::with_capacity(self.input.steps.len());
        for step in &self.input.steps {
            steps.push(self.step(fixtures, step, random).await?);
        }
        Ok(Output {
            steps,
            cache: cache.snapshot(),
            classifier_calls: classifier.calls.load(Ordering::SeqCst),
        })
    }

    async fn step(
        &self,
        (placement, cache, classifier): (&TierPlacement<'_>, &ProbeCache, &ProbeClassifier),
        step: &StepInput,
        random: &mut InjectedRandom<'_>,
    ) -> Result<StepOutput, OperationError> {
        cache.cancelled.store(step.cancel_writes, Ordering::SeqCst);
        *classifier
            .response
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = step.classified.as_ref().map(canned);
        let service = SessionRouting {
            placement,
            session: &self.session,
            turn_settings: &self.turn,
            cache,
            classifier,
            cache_adjust: &IDENTITY,
            gates: &IDENTITY,
            adaptive: false,
        };
        let mut request_kwargs = step.request_kwargs.clone();
        let resolved = resolved_messages(step)?;
        let outcome = service
            .pre_route(session_request(&mut request_kwargs, &resolved), random)
            .await;
        step_output(cache, outcome)
    }
}

fn canned(found: &ClassifiedInput) -> PreRoutingResponse {
    PreRoutingResponse {
        model: found.model.clone(),
        messages: None,
        routing_decision: Some(found.decision.clone()),
        session_affinity_ttl_seconds: None,
        litellm_params: None,
    }
}

fn resolved_messages(step: &StepInput) -> Result<Vec<ChatMessage>, OperationError> {
    step.messages
        .iter()
        .map(chat_message)
        .collect::<Result<Vec<ChatMessage>, OperationError>>()
}

fn session_request<'request>(
    request_kwargs: &'request mut JsonMap,
    resolved: &'request [ChatMessage],
) -> SessionRequest<'request> {
    SessionRequest {
        model: MODEL_NAME,
        request_kwargs,
        messages: None,
        resolved: Some(resolved),
        input: None,
        specific_deployment: false,
        out_of_band: OutOfBand::default(),
        compaction_pending: false,
    }
}

fn step_output(
    cache: &ProbeCache,
    outcome: Result<Option<PreRoutingResponse>, SessionError>,
) -> Result<StepOutput, OperationError> {
    let (response, error) = match outcome {
        Ok(response) => (response, None),
        Err(SessionError::Cache(SessionCacheError::WriteCancelled)) => {
            (None, Some(WRITE_CANCELLED.to_owned()))
        }
        Err(other) => return Err(invalid(other)),
    };
    Ok(StepOutput {
        model: response.as_ref().map(|found| found.model.clone()),
        decision: response
            .as_ref()
            .and_then(|found| found.routing_decision.clone()),
        session_affinity_ttl_seconds: response
            .as_ref()
            .and_then(|found| found.session_affinity_ttl_seconds),
        litellm_params: response
            .as_ref()
            .and_then(|found| found.litellm_params.clone()),
        writes: mem::take(&mut *cache.writes.lock().unwrap_or_else(PoisonError::into_inner)),
        error,
    })
}

fn chat_message(message: &MessageInput) -> Result<ChatMessage, OperationError> {
    let role = match message.role.as_str() {
        "system" => Role::System,
        "user" => Role::User,
        "assistant" => Role::Assistant,
        "tool" => Role::Tool,
        other => return Err(invalid(format!("unknown role {other}"))),
    };
    Ok(ChatMessage {
        role,
        content: Some(MessageContent::Text(message.content.clone())),
        name: None,
        tool_calls: None,
        tool_call_id: None,
        passthrough: IndexMap::new(),
    })
}

fn invalid<E>(error: E) -> OperationError
where
    E: Display,
{
    OperationError::InvalidRequest {
        message: error.to_string(),
    }
}
