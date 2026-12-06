use std::collections::BTreeMap;
use std::convert::Infallible;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_config::sections::complexity_placement as placement_section;
use betterlite_config::sections::complexity_sessions as section;
use betterlite_config::sections::context_placement as context_section;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::{ChatMessage, MessageContent, Role};
use indexmap::IndexMap;
use rand::TryRng;
use tokio::runtime::{Builder, Runtime};

use crate::affinity_claims::AffinityClaims;
use crate::affinity_claims::local::LocalPins;
use crate::cache_cost_routing::PreRoutingResponse;
use crate::catalog_updates::catalog::DeploymentCatalog;
use crate::complexity_placement::TierPlacement;
use crate::complexity_scoring::decision::RoutingDecision;
use crate::complexity_turn_overrides::settings::Settings as TurnSettings;
use crate::context_placement::ContextPlacement;
use crate::context_placement::error::PlacementError;
use crate::context_placement::facts::{ModelLimitKey, RouterModelInfo};
use crate::context_placement::request::{OutOfBand, RequestCounter};
use crate::deployment_identity::spec::DeploymentSpec;
use crate::router_predicates::JsonMap;
use crate::routing_value_store::StoreSettings;
use crate::tier_definitions::model::{TierModelEntry, TierPool, TierSet};

use super::super::error::{SessionCacheError, SessionError};

// the first and last 53-bit draw, for a pool's two ends
pub(super) const ZERO: u64 = 0;
pub(super) const LAST_SAMPLE: u64 = 0x001F_FFFF_FFFF_FFFF;
use super::super::SessionRouting;
use super::super::ports::{
    CacheAdjust, CacheAdjustRequest, ClassifyRequest, ClassifyRoute, GateRequest, ResponseGates,
    SessionPinCache, SessionRequest,
};

pub(super) fn runtime() -> Runtime {
    Builder::new_current_thread().enable_all().build().unwrap()
}

// a 53-bit draw sequence, as the oracle's injected samples give it
pub(super) struct ScriptedRng {
    samples: Vec<u64>,
    draws: usize,
}

impl ScriptedRng {
    pub(super) fn new(samples: &[u64]) -> Self {
        Self {
            samples: samples.to_vec(),
            draws: 0,
        }
    }

    pub(super) fn draws(&self) -> usize {
        self.draws
    }

    fn sample(&mut self) -> u64 {
        let sample = self.samples.get(self.draws).copied().unwrap_or(0);
        self.draws = self.draws.saturating_add(1);
        sample
    }
}

impl TryRng for ScriptedRng {
    type Error = Infallible;

    fn try_next_u32(&mut self) -> Result<u32, Infallible> {
        Ok(u32::try_from(self.sample().wrapping_shr(21)).unwrap_or(u32::MAX))
    }

    fn try_next_u64(&mut self) -> Result<u64, Infallible> {
        Ok(self.sample().wrapping_shl(11) | 0x07FF)
    }

    fn try_fill_bytes(&mut self, _dst: &mut [u8]) -> Result<(), Infallible> {
        Ok(())
    }
}

pub(super) struct Limits;

impl RouterModelInfo for Limits {
    fn limit(&self, _group: &str, deployment: &DeploymentSpec, key: ModelLimitKey) -> Option<u64> {
        match deployment.model_info.get(key.field()) {
            Some(Json::Number(number)) => number.as_u64(),
            Some(Json::Null | Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_))
            | None => None,
        }
    }
}

pub(super) struct Counter;

#[async_trait]
impl RequestCounter for Counter {
    async fn count(&self, _messages: &[ChatMessage], _text: &str) -> Result<u64, PlacementError> {
        Ok(0)
    }
}

pub(super) struct World {
    pub placement_config: placement_section::Config,
    pub session: section::Config,
    pub turn: TurnSettings,
    pub tiers: TierSet,
    pub default_model: Option<String>,
    pub context_config: context_section::Config,
    pub catalog: DeploymentCatalog,
    pub model_info: Limits,
    pub counter: Counter,
    pub claims: AffinityClaims,
    pub model_name: String,
    pub affinity_config: String,
}

impl World {
    pub(super) fn new() -> Self {
        let local = LocalPins::new(
            StoreSettings {
                max_size_in_memory: None,
                default_ttl_seconds: None,
                max_size_per_item: Some(1024),
                loaded_max_size_per_item_kib: 1024,
            },
            Arc::new(|| 0.0_f64),
        )
        .unwrap();
        let mut tiers = TierSet {
            definitions: None,
            pools: BTreeMap::new(),
            labels: BTreeMap::new(),
            non_reasoning: false,
            fallback: None,
        };
        tiers.pools.insert("SIMPLE".to_owned(), single("cheap-a"));
        tiers.pools.insert("MEDIUM".to_owned(), single("mid"));
        tiers.pools.insert("COMPLEX".to_owned(), single("smart"));
        tiers.pools.insert("REASONING".to_owned(), single("brain"));
        Self {
            placement_config: placement_section::Config::default(),
            session: section::Config::default(),
            turn: TurnSettings::default(),
            tiers,
            default_model: None,
            context_config: context_section::Config {
                enabled: false,
                buffer: 0.95_f64,
            },
            catalog: DeploymentCatalog::default(),
            model_info: Limits,
            counter: Counter,
            claims: AffinityClaims {
                local,
                shared: None,
            },
            model_name: "router".to_owned(),
            affinity_config: "affinity".to_owned(),
        }
    }

    pub(super) fn context(&self) -> ContextPlacement<'_> {
        ContextPlacement {
            config: &self.context_config,
            deployments: &self.catalog,
            model_info: &self.model_info,
            counter: &self.counter,
        }
    }

    pub(super) fn placement<'world>(
        &'world self,
        context: &'world ContextPlacement<'world>,
    ) -> TierPlacement<'world> {
        TierPlacement {
            config: &self.placement_config,
            tiers: &self.tiers,
            default_model: self.default_model.as_deref(),
            context,
            claims: &self.claims,
            model_name: &self.model_name,
            tier_affinity_config: &self.affinity_config,
            deployment_pin: self.session.uses_deployment_pin(),
            session_affinity_ttl_seconds: self.session.session_affinity_ttl_seconds,
        }
    }
}

pub(super) fn single(model: &str) -> TierPool {
    TierPool::Single(TierModelEntry {
        model_name: model.to_owned(),
        params: IndexMap::new(),
    })
}

pub(super) fn pool(models: &[&str]) -> TierPool {
    TierPool::Pool(
        models
            .iter()
            .map(|model| TierModelEntry {
                model_name: (*model).to_owned(),
                params: IndexMap::new(),
            })
            .collect(),
    )
}

pub(super) fn text(value: &str) -> Json {
    Json::Text(value.to_owned())
}

// a cache value of a deliberately wrong shape, as JSON text
pub(super) fn json(raw: &str) -> Json {
    serde_json::from_str(raw).unwrap()
}

pub(super) fn user(content: &str) -> ChatMessage {
    chat_message(Role::User, content)
}

pub(super) fn assistant(content: &str) -> ChatMessage {
    chat_message(Role::Assistant, content)
}

fn chat_message(role: Role, content: &str) -> ChatMessage {
    ChatMessage {
        role,
        content: Some(MessageContent::Text(content.to_owned())),
        name: None,
        tool_calls: None,
        tool_call_id: None,
        passthrough: IndexMap::new(),
    }
}

pub(super) fn metadata(fields: &[(&str, Json)]) -> JsonMap {
    fields
        .iter()
        .map(|(key, value)| ((*key).to_owned(), value.clone()))
        .collect()
}

// a request whose metadata carries the given fields
pub(super) fn request(fields: &[(&str, Json)]) -> JsonMap {
    let mut kwargs = JsonMap::new();
    kwargs.insert("metadata".to_owned(), Json::Object(metadata(fields)));
    kwargs
}

// a request whose metadata carries the given fields under litellm_metadata
pub(super) fn litellm_request(fields: &[(&str, Json)]) -> JsonMap {
    let mut kwargs = JsonMap::new();
    kwargs.insert(
        "litellm_metadata".to_owned(),
        Json::Object(metadata(fields)),
    );
    kwargs
}

pub(super) fn pin(model: &str, tier: Option<&str>) -> Json {
    let mut fields = JsonMap::with_capacity(2);
    fields.insert("model".to_owned(), text(model));
    fields.insert(
        "tier".to_owned(),
        tier.map_or(Json::Null, |name| text(name)),
    );
    Json::Object(fields)
}

// a classified route with the provenance facts the pin gate reads
pub(super) fn classified(
    model: &str,
    tier: Option<&str>,
    cause: &str,
    signals: &[&str],
    context_escalated: bool,
) -> PreRoutingResponse {
    let mut decision = RoutingDecision::new();
    decision.insert("cause".to_owned(), text(cause));
    if let Some(name) = tier {
        decision.insert("tier".to_owned(), text(name));
    }
    if !signals.is_empty() {
        decision.insert(
            "signals".to_owned(),
            Json::List(signals.iter().map(|signal| text(signal)).collect()),
        );
    }
    if context_escalated {
        decision.insert("context_escalated".to_owned(), Json::Bool(true));
    }
    PreRoutingResponse {
        model: model.to_owned(),
        messages: None,
        routing_decision: Some(decision),
        session_affinity_ttl_seconds: None,
        litellm_params: None,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Fault {
    None,
    ReadCancelled,
    WriteCancelled,
    Backend,
}

pub(super) struct MemoryCache {
    entries: Mutex<BTreeMap<String, Json>>,
    writes: Mutex<Vec<(String, Json, u32)>>,
    reads: Mutex<Vec<String>>,
    fault: Mutex<Fault>,
}

impl MemoryCache {
    pub(super) fn new() -> Self {
        Self {
            entries: Mutex::new(BTreeMap::new()),
            writes: Mutex::new(Vec::new()),
            reads: Mutex::new(Vec::new()),
            fault: Mutex::new(Fault::None),
        }
    }

    pub(super) fn seed(&self, key: &str, value: Json) {
        self.entries.lock().unwrap().insert(key.to_owned(), value);
    }

    pub(super) fn fail(&self, fault: Fault) {
        *self.fault.lock().unwrap() = fault;
    }

    fn fault(&self) -> Fault {
        *self.fault.lock().unwrap()
    }

    pub(super) fn stored(&self, key: &str) -> Option<Json> {
        self.entries.lock().unwrap().get(key).cloned()
    }

    pub(super) fn last_write(&self) -> Option<(String, Json, u32)> {
        self.writes.lock().unwrap().last().cloned()
    }

    pub(super) fn writes(&self) -> usize {
        self.writes.lock().unwrap().len()
    }

    pub(super) fn reads(&self) -> Vec<String> {
        self.reads.lock().unwrap().clone()
    }
}

#[async_trait]
impl SessionPinCache for MemoryCache {
    async fn get(&self, key: &str) -> Result<Option<Json>, SessionCacheError> {
        self.reads.lock().unwrap().push(key.to_owned());
        match self.fault() {
            Fault::ReadCancelled => Err(SessionCacheError::ReadCancelled),
            Fault::Backend => Err(SessionCacheError::Backend {
                message: "down".to_owned(),
            }),
            Fault::None | Fault::WriteCancelled => Ok(self.stored(key)),
        }
    }

    async fn set(&self, key: &str, value: Json, ttl_seconds: u32) -> Result<(), SessionCacheError> {
        let fault = self.fault();
        if fault == Fault::Backend {
            return Err(SessionCacheError::Backend {
                message: "down".to_owned(),
            });
        }
        if fault == Fault::WriteCancelled {
            return Err(SessionCacheError::WriteCancelled);
        }
        self.seed(key, value.clone());
        self.writes
            .lock()
            .unwrap()
            .push((key.to_owned(), value, ttl_seconds));
        Ok(())
    }
}

pub(super) struct CannedClassify {
    response: Option<PreRoutingResponse>,
    pub calls: AtomicUsize,
}

impl CannedClassify {
    pub(super) fn new(response: Option<PreRoutingResponse>) -> Self {
        Self {
            response,
            calls: AtomicUsize::new(0),
        }
    }

    pub(super) fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl ClassifyRoute for CannedClassify {
    async fn classify_route(&self, _request: ClassifyRequest<'_>) -> Option<PreRoutingResponse> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.response.clone()
    }
}

pub(super) struct NoAdjust;

#[async_trait]
impl CacheAdjust for NoAdjust {
    async fn adjust(&self, request: CacheAdjustRequest<'_>) -> Option<PreRoutingResponse> {
        request.response
    }
}

pub(super) struct NoGates;

#[async_trait]
impl ResponseGates for NoGates {
    async fn gate(
        &self,
        response: PreRoutingResponse,
        _request: GateRequest<'_>,
    ) -> PreRoutingResponse {
        response
    }
}

static NO_ADJUST: NoAdjust = NoAdjust;
static NO_GATES: NoGates = NoGates;

pub(super) fn session_request<'request>(
    request_kwargs: &'request mut JsonMap,
    messages: Option<&'request [ChatMessage]>,
) -> SessionRequest<'request> {
    SessionRequest {
        model: "complexity",
        request_kwargs,
        messages: None,
        resolved: messages,
        input: None,
        specific_deployment: false,
        out_of_band: OutOfBand::default(),
        compaction_pending: false,
    }
}

pub(super) fn routing<'deps>(
    placement: &'deps TierPlacement<'deps>,
    world: &'deps World,
    cache: &'deps MemoryCache,
    classifier: &'deps CannedClassify,
) -> SessionRouting<'deps> {
    SessionRouting {
        placement,
        session: &world.session,
        turn_settings: &world.turn,
        cache,
        classifier,
        cache_adjust: &NO_ADJUST,
        gates: &NO_GATES,
        adaptive: false,
    }
}

pub(super) fn cache_key(session_id: &str, request_kwargs: &JsonMap) -> String {
    super::super::pins::session_affinity_cache_key("router", session_id, request_kwargs).unwrap()
}

pub(super) fn decision(response: &PreRoutingResponse) -> &RoutingDecision {
    response.routing_decision.as_ref().unwrap()
}

pub(super) fn error_text(error: &SessionError) -> String {
    error.to_string()
}
