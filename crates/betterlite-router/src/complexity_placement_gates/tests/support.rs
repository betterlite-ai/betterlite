use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::convert::Infallible;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_config::sections::complexity_placement as placement_section;
use betterlite_config::sections::complexity_placement_gates as gate_section;
use betterlite_config::sections::complexity_scoring as scoring_section;
use betterlite_config::sections::context_placement as context_section;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::{ChatMessage, ContentPart, MessageContent, Role};
use betterlite_prompts::message_content::Message;
use indexmap::IndexMap;
use rand::TryRng;
use tokio::runtime::{Builder, Runtime};
use tokio::time::Instant;

use crate::affinity_claims::AffinityClaims;
use crate::affinity_claims::local::LocalPins;
use crate::catalog_updates::catalog::DeploymentCatalog;
use crate::complexity_placement::TierPlacement;
use crate::complexity_placement::error::TierPlacementError;
use crate::complexity_placement_gates::eligibility::{
    EligibilityError, EligibilityProbe, GroupEligibility,
};
use crate::complexity_placement_gates::error::{GateError, PickError};
use crate::complexity_placement_gates::vision::{Verdict, VisionLookup};
use crate::complexity_placement_gates::{
    GateRequest, PickRequest, PlacementGates, PlacementTierPicker, TierPicker,
};
use crate::complexity_scoring::config::Config as ScoringConfig;
use crate::complexity_scoring::decision::RoutingDecision;
use crate::complexity_scoring::tier::Tier;
use crate::complexity_turn_overrides::settings::Settings as TurnSettings;
use crate::context_placement::ContextPlacement;
use crate::context_placement::error::PlacementError;
use crate::context_placement::facts::{ModelLimitKey, RouterModelInfo};
use crate::context_placement::fit::ContextFit;
use crate::context_placement::request::RequestCounter;
use crate::deployment_identity::spec::DeploymentSpec;
use crate::router_predicates::JsonMap;
use crate::routing_value_store::StoreSettings;
use crate::tier_definitions::model::{TierModelEntry, TierPool, TierSet};

pub const PROBE: &str = "probe";
const AFFINITY: &str = "probe-affinity";
const BOOKKEEPING: [&str; 3] = [
    "_target_order",
    "_excluded_deployment_ids",
    "_retry_skipped_deployment_ids",
];

pub fn runtime() -> Runtime {
    Builder::new_current_thread().enable_all().build().unwrap()
}

// the draw sequence is always index zero, so a pool pick is the first allowed model
pub struct FirstRng;

impl TryRng for FirstRng {
    type Error = Infallible;

    fn try_next_u32(&mut self) -> Result<u32, Self::Error> {
        Ok(0)
    }

    fn try_next_u64(&mut self) -> Result<u64, Self::Error> {
        Ok(0)
    }

    fn try_fill_bytes(&mut self, dst: &mut [u8]) -> Result<(), Self::Error> {
        dst.fill(0);
        Ok(())
    }
}

pub struct PickCall {
    pub tier: String,
    pub allowed: Vec<String>,
    pub retained: Option<String>,
    pub resolved: Option<usize>,
}

pub enum Scripted {
    Model(&'static str),
    Refused,
    EmptyPool,
    Draw,
}

pub struct ScriptedPicker {
    calls: Mutex<Vec<PickCall>>,
    outcomes: Mutex<VecDeque<Scripted>>,
}

impl ScriptedPicker {
    pub fn new(outcomes: Vec<Scripted>) -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            outcomes: Mutex::new(VecDeque::from(outcomes)),
        }
    }

    pub fn calls(&self) -> Vec<PickCall> {
        let mut calls = self.calls.lock().unwrap_or_else(PoisonError::into_inner);
        std::mem::take(&mut *calls)
    }
}

#[async_trait]
impl TierPicker for ScriptedPicker {
    async fn pick(&self, request: PickRequest<'_>) -> Result<String, PickError> {
        let tier = request.tier.name().to_owned();
        let mut calls = self.calls.lock().unwrap_or_else(PoisonError::into_inner);
        calls.push(PickCall {
            tier: tier.clone(),
            allowed: request.allowed_models.to_vec(),
            retained: request.retained_pin.map(|pin| pin.model.clone()),
            resolved: request.resolved_messages.map(<[ChatMessage]>::len),
        });
        drop(calls);
        let Some(outcome) = self
            .outcomes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front()
        else {
            return Ok(request.allowed_models[0].clone());
        };
        match outcome {
            Scripted::Model(model) => Ok(model.to_owned()),
            Scripted::Refused => Err(PickError::Refused { tier }),
            Scripted::EmptyPool => {
                Err(PickError::Placement(TierPlacementError::EmptyPool { tier }))
            }
            Scripted::Draw => Err(PickError::Placement(TierPlacementError::Draw)),
        }
    }
}

pub struct MapVision {
    verdicts: BTreeMap<String, Verdict>,
}

impl MapVision {
    pub fn new(entries: &[(&str, Verdict)]) -> Self {
        let mut verdicts = BTreeMap::new();
        for (model, verdict) in entries {
            verdicts.insert((*model).to_owned(), *verdict);
        }
        Self { verdicts }
    }
}

impl VisionLookup for MapVision {
    fn verdict(&self, model: &str) -> Verdict {
        self.verdicts
            .get(model)
            .copied()
            .unwrap_or(Verdict::Unknown)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    Live,
    NoHealthy,
    NoHealthyOnce,
    BadRequest,
    ContextWindowExceeded,
    RateLimited,
    RateLimitedBasic,
    ValueError(&'static str),
    Unknown,
    Pending,
    SlowLive,
}

pub struct AnswerCall {
    pub group: String,
    pub health_check_probe: bool,
    pub messages: Option<Vec<Message>>,
    pub input: Option<Json>,
    pub request_kwargs: JsonMap,
}

pub struct Answers {
    answers: BTreeMap<String, Answer>,
    calls: Mutex<Vec<AnswerCall>>,
    seen: Mutex<BTreeSet<String>>,
    pop_bookkeeping: bool,
    active: AtomicUsize,
    max_active: AtomicUsize,
    dropped: Arc<AtomicBool>,
}

impl Answers {
    fn build(answers: &[(&str, Answer)], pop_bookkeeping: bool) -> Self {
        Self {
            answers: answers
                .iter()
                .map(|(group, answer)| ((*group).to_owned(), *answer))
                .collect(),
            calls: Mutex::new(Vec::new()),
            seen: Mutex::new(BTreeSet::new()),
            pop_bookkeeping,
            active: AtomicUsize::new(0),
            max_active: AtomicUsize::new(0),
            dropped: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn new(answers: &[(&str, Answer)]) -> Self {
        Self::build(answers, false)
    }

    pub fn popping(answers: &[(&str, Answer)]) -> Self {
        Self::build(answers, true)
    }

    pub fn calls(&self) -> Vec<AnswerCall> {
        let mut calls = self.calls.lock().unwrap_or_else(PoisonError::into_inner);
        std::mem::take(&mut *calls)
    }

    pub fn max_active(&self) -> usize {
        self.max_active.load(Ordering::SeqCst)
    }

    pub fn was_dropped(&self) -> bool {
        self.dropped.load(Ordering::SeqCst)
    }
}

// a future that never ends takes its guard down when the caller drops the gate
struct CancelGuard(Arc<AtomicBool>);

impl Drop for CancelGuard {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

fn answer_error(answer: Answer, group: &str) -> Result<bool, EligibilityError> {
    match answer {
        Answer::Live | Answer::Pending | Answer::SlowLive => Ok(true),
        Answer::NoHealthy | Answer::NoHealthyOnce => Err(EligibilityError::NoHealthyDeployments {
            model_group: group.to_owned(),
        }),
        Answer::BadRequest => Err(EligibilityError::BadRequest {
            model_group: group.to_owned(),
        }),
        Answer::ContextWindowExceeded => Err(EligibilityError::ContextWindowExceeded {
            model_group: group.to_owned(),
        }),
        Answer::RateLimited => Err(EligibilityError::RateLimited {
            model_group: group.to_owned(),
        }),
        Answer::RateLimitedBasic => Err(EligibilityError::RateLimitedBasic {
            model_group: group.to_owned(),
        }),
        Answer::ValueError(message) => Err(EligibilityError::ValueError {
            message: message.to_owned(),
        }),
        Answer::Unknown => Err(EligibilityError::Unknown {
            model_group: group.to_owned(),
            message: "boom".to_owned(),
        }),
    }
}

#[async_trait]
impl GroupEligibility for Answers {
    async fn can_serve(&self, mut probe: EligibilityProbe<'_>) -> Result<bool, EligibilityError> {
        if self.pop_bookkeeping {
            for key in BOOKKEEPING {
                probe.request_kwargs.shift_remove(key);
            }
        }
        let group = probe.model_group.to_owned();
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(AnswerCall {
                group: group.clone(),
                health_check_probe: probe.health_check_probe,
                messages: probe.messages.map(<[Message]>::to_vec),
                input: probe.input.cloned(),
                request_kwargs: probe.request_kwargs.clone(),
            });
        match self.answers.get(&group) {
            Some(Answer::Pending) => {
                let _guard = CancelGuard(Arc::clone(&self.dropped));
                std::future::pending::<()>().await;
                Ok(true)
            }
            Some(Answer::SlowLive) => {
                let current = self.active.fetch_add(1, Ordering::SeqCst).saturating_add(1);
                self.max_active.fetch_max(current, Ordering::SeqCst);
                tokio::task::yield_now().await;
                self.active.fetch_sub(1, Ordering::SeqCst);
                Ok(true)
            }
            Some(Answer::NoHealthyOnce) => {
                let first = self
                    .seen
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .insert(group.clone());
                if first {
                    Err(EligibilityError::NoHealthyDeployments { model_group: group })
                } else {
                    Ok(true)
                }
            }
            Some(answer) => answer_error(*answer, &group),
            None => Ok(true),
        }
    }
}

pub struct World {
    pub gates: gate_section::Config,
    pub tiers: TierSet,
    pub default_model: Option<String>,
    pub deployments: DeploymentCatalog,
    pub plugins: bool,
    pub plan_mode_min_tier: Option<String>,
}

impl World {
    pub fn new() -> Self {
        Self {
            gates: gate_section::Config::default(),
            tiers: TierSet {
                definitions: None,
                pools: BTreeMap::new(),
                labels: BTreeMap::new(),
                non_reasoning: false,
                fallback: None,
            },
            default_model: None,
            deployments: DeploymentCatalog::default(),
            plugins: false,
            plan_mode_min_tier: None,
        }
    }

    pub fn tier(&mut self, name: &str, models: &[&str]) -> &mut Self {
        let mut entries: Vec<TierModelEntry> = models
            .iter()
            .map(|model| TierModelEntry {
                model_name: (*model).to_owned(),
                params: IndexMap::new(),
            })
            .collect();
        let pool = match entries.len() {
            1 => TierPool::Single(entries.remove(0)),
            _ => TierPool::Pool(entries),
        };
        self.tiers.pools.insert(name.to_owned(), pool);
        self
    }

    // the deployment's provider model defaults to its group, so a vision map keyed by group answers both
    pub fn deployment(&mut self, group: &str, supports_vision: Option<bool>) -> &mut Self {
        self.deployment_on(group, group, supports_vision)
    }

    pub fn deployment_on(
        &mut self,
        group: &str,
        model: &str,
        supports_vision: Option<bool>,
    ) -> &mut Self {
        let mut params = JsonObject::new();
        params.insert("model".to_owned(), Json::Text(model.to_owned()));
        let mut info = JsonObject::new();
        if let Some(declared) = supports_vision {
            info.insert("supports_vision".to_owned(), Json::Bool(declared));
        }
        self.deployments.push(DeploymentSpec {
            model_name: group.to_owned(),
            litellm_params: params,
            model_info: info,
            extra: JsonObject::new(),
        });
        self
    }

    pub fn default_model(&mut self, model: &str) -> &mut Self {
        self.default_model = Some(model.to_owned());
        self
    }

    pub fn plan_floor(&mut self, tier: &str) -> &mut Self {
        self.plan_mode_min_tier = Some(tier.to_owned());
        self
    }

    pub fn modality(&mut self) -> &mut Self {
        self.gates.modality_routing = true;
        self
    }

    pub fn pin_override(&mut self) -> &mut Self {
        self.modality();
        self.gates.modality_pin_override = true;
        self
    }

    pub fn plugins(&mut self) -> &mut Self {
        self.plugins = true;
        self
    }
}

impl Default for World {
    fn default() -> Self {
        Self::new()
    }
}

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

fn claims() -> AffinityClaims {
    let local = LocalPins::new(
        StoreSettings {
            max_size_in_memory: None,
            default_ttl_seconds: None,
            max_size_per_item: Some(1024_i64),
            loaded_max_size_per_item_kib: 1024_i64,
        },
        Arc::new(|| 0.0_f64),
    )
    .unwrap();
    AffinityClaims {
        local,
        shared: None,
    }
}

pub struct Run<'run> {
    pub world: &'run World,
    pub picker: &'run ScriptedPicker,
    pub answers: &'run Answers,
    pub vision: &'run MapVision,
    pub response: crate::cache_cost_routing::PreRoutingResponse,
    pub kwargs: JsonMap,
    pub fit: ContextFit,
    pub resolved: Vec<ChatMessage>,
    pub messages: Vec<Message>,
    pub input: Option<Json>,
    pub turn: TurnSettings,
    pub retained: Option<crate::complexity_placement::RetainedPin>,
    pub deadline: Option<Instant>,
    placement_config: placement_section::Config,
    context_config: context_section::Config,
    claims: AffinityClaims,
    limits: NoLimits,
    counter: NoCounter,
}

enum GateKind {
    Modality,
    Health,
}

impl<'run> Run<'run> {
    pub fn new(
        world: &'run World,
        picker: &'run ScriptedPicker,
        answers: &'run Answers,
        vision: &'run MapVision,
    ) -> Self {
        Self {
            world,
            picker,
            answers,
            vision,
            response: crate::cache_cost_routing::PreRoutingResponse {
                model: "model".to_owned(),
                messages: None,
                routing_decision: None,
                session_affinity_ttl_seconds: None,
                litellm_params: None,
            },
            kwargs: JsonMap::new(),
            fit: accepting_fit(),
            resolved: vec![user_text("hello")],
            messages: Vec::new(),
            input: None,
            turn: TurnSettings::default(),
            retained: None,
            deadline: None,
            placement_config: placement_section::Config {
                return_raw_model_name: false,
                max_tokens_from_tier_model: false,
            },
            context_config: context_section::Config {
                enabled: false,
                buffer: context_section::DEFAULT_BUFFER,
            },
            claims: claims(),
            limits: NoLimits,
            counter: NoCounter,
        }
    }

    pub fn model(mut self, model: &str) -> Self {
        self.response.model = model.to_owned();
        self
    }

    pub fn decision(mut self, decision: RoutingDecision) -> Self {
        self.response.routing_decision = Some(decision);
        self
    }

    pub fn ttl(mut self, seconds: u32) -> Self {
        self.response.session_affinity_ttl_seconds = Some(seconds);
        self
    }

    pub fn kwargs(mut self, kwargs: JsonMap) -> Self {
        self.kwargs = kwargs;
        self
    }

    pub fn fit(mut self, fit: ContextFit) -> Self {
        self.fit = fit;
        self
    }

    pub fn resolved(mut self, messages: Vec<ChatMessage>) -> Self {
        self.resolved = messages;
        self
    }

    pub fn input(mut self, input: Json) -> Self {
        self.input = Some(input);
        self
    }

    pub fn turn(mut self, turn: TurnSettings) -> Self {
        self.turn = turn;
        self
    }

    pub fn plan_floor(mut self, tier: &str) -> Self {
        self.turn.plan_mode_min_tier = Some(tier.to_owned());
        self
    }

    pub fn deadline(mut self, deadline: Instant) -> Self {
        self.deadline = Some(deadline);
        self
    }

    pub async fn modality(
        &mut self,
    ) -> Result<crate::cache_cost_routing::PreRoutingResponse, GateError> {
        self.run_kind(GateKind::Modality).await
    }

    pub async fn health(
        &mut self,
    ) -> Result<crate::cache_cost_routing::PreRoutingResponse, GateError> {
        self.run_kind(GateKind::Health).await
    }

    async fn run_kind(
        &mut self,
        kind: GateKind,
    ) -> Result<crate::cache_cost_routing::PreRoutingResponse, GateError> {
        let mut kwargs = std::mem::take(&mut self.kwargs);
        let result = self.run_gate(kind, &mut kwargs).await;
        self.kwargs = kwargs;
        result
    }

    fn context(&self) -> ContextPlacement<'_> {
        ContextPlacement {
            config: &self.context_config,
            deployments: &self.world.deployments,
            model_info: &self.limits,
            counter: &self.counter,
        }
    }

    fn placement<'gate>(
        &'gate self,
        context: &'gate ContextPlacement<'gate>,
    ) -> TierPlacement<'gate> {
        TierPlacement {
            config: &self.placement_config,
            tiers: &self.world.tiers,
            default_model: self.world.default_model.as_deref(),
            context,
            claims: &self.claims,
            model_name: PROBE,
            tier_affinity_config: AFFINITY,
            deployment_pin: false,
            session_affinity_ttl_seconds: 3600,
        }
    }

    pub async fn pick(&self, tier: &Tier, allowed: &[String]) -> Result<String, PickError> {
        let context = self.context();
        let placement = self.placement(&context);
        let picker = PlacementTierPicker {
            placement: &placement,
        };
        let mut kwargs = self.kwargs.clone();
        let mut random = FirstRng;
        picker
            .pick(PickRequest {
                tier,
                messages: None,
                resolved_messages: None,
                request_kwargs: &mut kwargs,
                random: &mut random,
                allowed_models: allowed,
                retained_pin: None,
            })
            .await
    }

    async fn run_gate(
        &self,
        kind: GateKind,
        kwargs: &mut JsonMap,
    ) -> Result<crate::cache_cost_routing::PreRoutingResponse, GateError> {
        let context = self.context();
        let placement = self.placement(&context);
        let scoring = ScoringConfig::resolve(&scoring_section::Config::default()).unwrap();
        let gates = PlacementGates {
            config: self.world.gates,
            scoring: &scoring,
            placement: &placement,
            deployments: &self.world.deployments,
            vision: self.vision,
            turn_settings: &self.turn,
            eligibility: self.answers,
            picker: self.picker,
            plugins: self.world.plugins,
            savings_baseline: None,
        };
        let request = GateRequest {
            messages: Some(&self.messages),
            input: self.input.as_ref(),
            resolved_messages: Some(&self.resolved),
            request_kwargs: kwargs,
            context_fit: &self.fit,
            retained_pin: self.retained.as_ref(),
            deadline: self.deadline,
        };
        let mut random = FirstRng;
        match kind {
            GateKind::Modality => {
                gates
                    .gate_modality(self.response.clone(), request, &mut random)
                    .await
            }
            GateKind::Health => {
                gates
                    .gate_health(self.response.clone(), request, &mut random)
                    .await
            }
        }
    }
}

fn message(role: Role, content: MessageContent) -> ChatMessage {
    ChatMessage {
        role,
        content: Some(content),
        name: None,
        tool_calls: None,
        tool_call_id: None,
        passthrough: IndexMap::new(),
    }
}

pub fn user_text(text: &str) -> ChatMessage {
    message(Role::User, MessageContent::Text(text.to_owned()))
}

pub fn user_image() -> ChatMessage {
    let part = ContentPart {
        kind: "image_url".to_owned(),
        fields: IndexMap::new(),
    };
    message(Role::User, MessageContent::Parts(vec![part]))
}

pub fn system_text(text: &str) -> ChatMessage {
    message(Role::System, MessageContent::Text(text.to_owned()))
}

pub fn decision(model: &str, tier: Option<&str>, cause: &str) -> RoutingDecision {
    let mut decision = RoutingDecision::new();
    decision.insert("router_model_name".to_owned(), Json::Text(PROBE.to_owned()));
    decision.insert(
        "router_type".to_owned(),
        Json::Text("complexity".to_owned()),
    );
    decision.insert("routed_model".to_owned(), Json::Text(model.to_owned()));
    decision.insert("cause".to_owned(), Json::Text(cause.to_owned()));
    decision.insert("conversation_continuing".to_owned(), Json::Bool(true));
    if let Some(tier) = tier {
        decision.insert("tier".to_owned(), Json::Text(tier.to_owned()));
    }
    decision
}

pub fn with_signal(mut decision: RoutingDecision, signal: &str) -> RoutingDecision {
    let Some(Json::List(signals)) = decision.get_mut("signals") else {
        decision.insert(
            "signals".to_owned(),
            Json::List(vec![Json::Text(signal.to_owned())]),
        );
        return decision;
    };
    signals.push(Json::Text(signal.to_owned()));
    decision
}

pub fn context_escalated(mut decision: RoutingDecision, original: &str) -> RoutingDecision {
    decision.insert("context_escalated".to_owned(), Json::Bool(true));
    decision.insert(
        "context_escalation_original_tier".to_owned(),
        Json::Text(original.to_owned()),
    );
    decision
}

pub fn accepting_fit() -> ContextFit {
    ContextFit {
        facts: BTreeMap::new(),
        needed: None,
        buffer: context_section::DEFAULT_BUFFER,
    }
}

// one (model, window, has_unknown) fact per group with a counted request
pub fn fit(facts: &[(&str, Option<u64>, bool)], needed: u64) -> ContextFit {
    ContextFit {
        facts: facts
            .iter()
            .map(|(model, window, unknown)| {
                (
                    (*model).to_owned(),
                    crate::context_placement::facts::WindowFacts {
                        window: *window,
                        has_unknown: *unknown,
                    },
                )
            })
            .collect(),
        needed: Some(needed),
        buffer: context_section::DEFAULT_BUFFER,
    }
}

pub fn kwargs(entries: &[(&str, Json)]) -> JsonMap {
    entries
        .iter()
        .map(|(key, value)| ((*key).to_owned(), value.clone()))
        .collect()
}

pub fn metadata_chosen(model: &str) -> JsonMap {
    let mut metadata = JsonObject::new();
    metadata.insert(
        "adaptive_router_chosen_model".to_owned(),
        Json::Text(model.to_owned()),
    );
    kwargs(&[("metadata", Json::Object(metadata))])
}

fn decision_text(
    response: &crate::cache_cost_routing::PreRoutingResponse,
    key: &str,
) -> Option<String> {
    let decision = response.routing_decision.as_ref()?;
    match decision.get(key) {
        Some(Json::Text(found)) => Some(found.clone()),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => None,
    }
}

pub fn decision_field(
    response: &crate::cache_cost_routing::PreRoutingResponse,
    key: &str,
) -> Option<Json> {
    response
        .routing_decision
        .as_ref()
        .and_then(|record| record.get(key))
        .cloned()
}

pub fn decision_tier(response: &crate::cache_cost_routing::PreRoutingResponse) -> Option<String> {
    decision_text(response, "tier")
}

pub fn decision_cause(response: &crate::cache_cost_routing::PreRoutingResponse) -> Option<String> {
    decision_text(response, "cause")
}

pub fn decision_signals(response: &crate::cache_cost_routing::PreRoutingResponse) -> Vec<String> {
    let Some(decision) = response.routing_decision.as_ref() else {
        return Vec::new();
    };
    let Some(Json::List(signals)) = decision.get("signals") else {
        return Vec::new();
    };
    signals
        .iter()
        .filter_map(|signal| match signal {
            Json::Text(text) => Some(text.clone()),
            Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => None,
        })
        .collect()
}

pub fn decision_params(
    response: &crate::cache_cost_routing::PreRoutingResponse,
) -> Option<JsonMap> {
    response.litellm_params.clone()
}
